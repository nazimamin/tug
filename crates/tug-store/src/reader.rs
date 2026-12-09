//! Read-only SQLite handle ([`StoreReader`]) for history and usage queries.
//!
//! Opens `state.db` with `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`,
//! enables `PRAGMA query_only = ON`, and configures a 2-second busy timeout so
//! control-API reads never mutate disk state or stall request routing.
//!
//! Callers must drop every `StoreReader` before dropping [`Store`](crate::Store)
//! so the closing `PRAGMA wal_checkpoint(TRUNCATE)` can reclaim the WAL file.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use tug_domain::{AccountId, LaunchId, RuleId, SessionId, Text, Time};

use crate::error::Error;
use crate::history::{
    AccountUsageRow, DecisionEntry, DecisionRow, ModelUsageRow, PassedOverRow, SessionEntry,
    TimelinePage, UsageBucketRow, UsageGroupBy, UsagePage, UsageQuery, UsageTotals,
};
use crate::rule_codec;

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TIMELINE_LIMIT: usize = 500;
const MAX_USAGE_LIMIT: usize = 500;

const DECISION_COLS: &str = "id, ts, request_id, session_id, launch_id, provider, model, \
    advisor_model, role, account_id, outcome_kind, how, reason, moved, from_account_id, \
    passed_over_json, rule_ids_json";

const USAGE_TOTALS_COLS: &str = "count(*) AS reqs, \
    coalesce(sum(tokens), 0) AS toks, \
    coalesce(sum(input_tokens), 0), \
    coalesce(sum(output_tokens), 0), \
    coalesce(sum(cache_read_tokens), 0), \
    coalesce(sum(cache_write_tokens), 0), \
    coalesce(sum(cost_micro), 0), \
    coalesce(sum(CASE WHEN cost_micro IS NULL THEN 1 ELSE 0 END), 0)";

/// Thread-safe read-only handle to `state.db` for querying history and usage tables.
///
/// Queries run under `PRAGMA query_only = ON` against the WAL database opened
/// by [`Store`](crate::Store) and serialize access to the underlying SQLite
/// connection with an internal mutex.
pub struct StoreReader {
    connection: Mutex<Connection>,
    path: PathBuf,
}

impl fmt::Debug for StoreReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreReader")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl StoreReader {
    pub(crate) fn open(path: &Path) -> Result<StoreReader, Error> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|source| Error::Database {
            path: path.to_owned(),
            source,
        })?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .and_then(|()| conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -128;"))
            .map_err(|source| Error::Database {
                path: path.to_owned(),
                source,
            })?;
        Ok(StoreReader {
            connection: Mutex::new(conn),
            path: path.to_owned(),
        })
    }

    fn lock_connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn db_err(&self, source: rusqlite::Error) -> Error {
        Error::Database {
            path: self.path.clone(),
            source,
        }
    }

    /// Returns the most recent routing decision recorded for `session`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn last_decision(&self, session: &SessionId) -> Result<Option<DecisionRow>, Error> {
        let sql = format!(
            "SELECT {DECISION_COLS} FROM decisions WHERE session_id = ?1 ORDER BY id DESC LIMIT 1"
        );
        let conn = self.lock_connection();
        conn.query_row(&sql, params![session.as_str()], parse_decision_row)
            .optional()
            .map_err(|e| self.db_err(e))
    }

    /// Returns a cursor-paged, newest-first timeline of routing decisions for `session`.
    ///
    /// `limit` is clamped to `1..=500`. Pass [`TimelinePage::next_cursor`] as
    /// `before_id` to fetch the next older page.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn session_timeline(
        &self,
        session: &SessionId,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<TimelinePage, Error> {
        let clamped = limit.clamp(1, MAX_TIMELINE_LIMIT);
        let fetch = i64::try_from(clamped.saturating_add(1)).unwrap_or(i64::MAX);
        let conn = self.lock_connection();
        let mut rows = match before_id {
            Some(cursor) => {
                let sql = format!(
                    "SELECT {DECISION_COLS} FROM decisions \
                     WHERE session_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
                );
                query_decisions(&conn, &sql, params![session.as_str(), cursor, fetch])
            }
            None => {
                let sql = format!(
                    "SELECT {DECISION_COLS} FROM decisions \
                     WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2"
                );
                query_decisions(&conn, &sql, params![session.as_str(), fetch])
            }
        }
        .map_err(|e| self.db_err(e))?;

        let has_more = rows.len() > clamped;
        if has_more {
            rows.truncate(clamped);
        }
        let next_cursor = if has_more {
            rows.last().map(|row| row.id)
        } else {
            None
        };
        Ok(TimelinePage { rows, next_cursor })
    }

    /// Returns the persisted `sessions` metadata row for `session`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn session_record(&self, session: &SessionId) -> Result<Option<SessionEntry>, Error> {
        const SQL: &str = "
            SELECT id, client, launch_id, folder, pid, pid_started_at, title,
                   first_seen_at, last_seen_at
            FROM sessions
            WHERE id = ?1";
        let conn = self.lock_connection();
        conn.query_row(SQL, params![session.as_str()], parse_session_row)
            .optional()
            .map_err(|e| self.db_err(e))
    }

    /// Returns aggregated usage totals and a cursor-paged breakdown sorted by
    /// `tokens DESC, requests DESC, key ASC`.
    ///
    /// [`UsageQuery::limit`] is clamped to `1..=500`. Both overall totals and
    /// grouped rows are read within a single deferred read transaction so they
    /// reflect a consistent snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn usage_summary(&self, query: &UsageQuery) -> Result<UsagePage, Error> {
        let since = query.since.map_or(i64::MIN, Time::as_millis);
        let until = query.until.map_or(i64::MAX, Time::as_millis);
        let clamped = query.limit.clamp(1, MAX_USAGE_LIMIT);
        let offset = query.cursor.unwrap_or(0);
        let mut conn = self.lock_connection();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .map_err(|e| self.db_err(e))?;

        let totals_sql =
            format!("SELECT {USAGE_TOTALS_COLS} FROM usage_ledger WHERE ts >= ?1 AND ts <= ?2");
        let totals = tx
            .query_row(&totals_sql, params![since, until], parse_totals_at_zero)
            .map_err(|e| self.db_err(e))?;

        let key_expr = match query.group_by {
            UsageGroupBy::Session => "coalesce(session_id, '(none)')",
            UsageGroupBy::Account => "coalesce(account_id, '(unserved)')",
            UsageGroupBy::Model => "model",
            UsageGroupBy::Client => "client",
        };
        let group_sql = format!(
            "SELECT {key_expr} AS k, {USAGE_TOTALS_COLS} \
             FROM usage_ledger \
             WHERE ts >= ?1 AND ts <= ?2 \
             GROUP BY k \
             ORDER BY toks DESC, reqs DESC, k ASC \
             LIMIT ?3 OFFSET ?4"
        );

        let fetch = i64::try_from(clamped.saturating_add(1)).unwrap_or(i64::MAX);
        let skip = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut rows = Vec::new();
        {
            let mut stmt = tx.prepare(&group_sql).map_err(|e| self.db_err(e))?;
            let mut iter = stmt
                .query(params![since, until, fetch, skip])
                .map_err(|e| self.db_err(e))?;
            while let Some(row) = iter.next().map_err(|e| self.db_err(e))? {
                let key: String = row.get(0).map_err(|e| self.db_err(e))?;
                let row_totals = parse_totals_at(row, 1).map_err(|e| self.db_err(e))?;
                rows.push(UsageBucketRow {
                    key,
                    totals: row_totals,
                });
            }
        }
        let _ = tx.finish();
        let has_more = rows.len() > clamped;
        if has_more {
            rows.truncate(clamped);
        }
        let next_cursor = has_more.then_some(offset.saturating_add(rows.len()));
        Ok(UsagePage {
            totals,
            rows,
            next_cursor,
        })
    }

    /// Returns per-account usage totals recorded at or after `since`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn account_usage_totals(&self, since: Option<Time>) -> Result<Vec<AccountUsageRow>, Error> {
        let sql = format!(
            "SELECT account_id, {USAGE_TOTALS_COLS} \
             FROM usage_ledger \
             WHERE account_id IS NOT NULL AND ts >= ?1 \
             GROUP BY account_id \
             ORDER BY toks DESC, reqs DESC"
        );
        let min_ts = since.map_or(i64::MIN, Time::as_millis);
        let conn = self.lock_connection();
        let mut stmt = conn.prepare(&sql).map_err(|e| self.db_err(e))?;
        let mut iter = stmt.query(params![min_ts]).map_err(|e| self.db_err(e))?;
        let mut out = Vec::new();
        while let Some(row) = iter.next().map_err(|e| self.db_err(e))? {
            let raw_id: String = row.get(0).map_err(|e| self.db_err(e))?;
            let Ok(num) = raw_id.parse::<u64>() else {
                continue;
            };
            let totals = parse_totals_at(row, 1).map_err(|e| self.db_err(e))?;
            out.push(AccountUsageRow {
                account_id: AccountId::from(num),
                totals,
            });
        }
        Ok(out)
    }

    /// Returns per-model usage totals recorded for `session`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn session_usage_totals(&self, session: &SessionId) -> Result<Vec<ModelUsageRow>, Error> {
        let sql = format!(
            "SELECT model, {USAGE_TOTALS_COLS} \
             FROM usage_ledger \
             WHERE session_id = ?1 \
             GROUP BY model \
             ORDER BY toks DESC, reqs DESC, model ASC"
        );
        let conn = self.lock_connection();
        let mut stmt = conn.prepare(&sql).map_err(|e| self.db_err(e))?;
        let mut iter = stmt
            .query(params![session.as_str()])
            .map_err(|e| self.db_err(e))?;
        let mut out = Vec::new();
        while let Some(row) = iter.next().map_err(|e| self.db_err(e))? {
            let model: String = row.get(0).map_err(|e| self.db_err(e))?;
            let totals = parse_totals_at(row, 1).map_err(|e| self.db_err(e))?;
            out.push(ModelUsageRow { model, totals });
        }
        Ok(out)
    }

    /// Returns per-client-key priced spend in microdollars (`1e-6` USD) for
    /// non-capped requests inside `[start_ms, end_ms)`.
    ///
    /// Used at startup to restore weekly client spending caps across restarts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if SQLite rejects the query.
    pub fn weekly_client_spend(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<(String, u64)>, Error> {
        const SQL: &str = "
            SELECT client_key, coalesce(sum(cost_micro), 0)
            FROM usage_ledger
            WHERE client_key IS NOT NULL
              AND capped = 0
              AND ts >= ?1
              AND ts < ?2
              AND cost_micro IS NOT NULL
            GROUP BY client_key
            ORDER BY client_key ASC";
        let conn = self.lock_connection();
        let mut stmt = conn.prepare(SQL).map_err(|e| self.db_err(e))?;
        let mut iter = stmt
            .query(params![start_ms, end_ms])
            .map_err(|e| self.db_err(e))?;
        let mut out = Vec::new();
        while let Some(row) = iter.next().map_err(|e| self.db_err(e))? {
            let client: String = row.get(0).map_err(|e| self.db_err(e))?;
            let micro = row_u64(row, 1).map_err(|e| self.db_err(e))?;
            out.push((client, micro));
        }
        Ok(out)
    }

    /// Test-only helper verifying `PRAGMA query_only = ON` rejects writes.
    #[cfg(test)]
    pub(crate) fn try_write_for_test(&self) -> rusqlite::Result<usize> {
        self.lock_connection().execute("DELETE FROM sessions", [])
    }
}

fn query_decisions<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<DecisionRow>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(parse_decision_row(row)?);
    }
    Ok(out)
}

fn parse_decision_row(row: &Row<'_>) -> rusqlite::Result<DecisionRow> {
    let id: i64 = row.get(0)?;
    let ts = Time::from_millis(row.get::<_, i64>(1)?);
    let request_id: Option<String> = row.get(2)?;
    let session_id = row
        .get::<_, Option<String>>(3)?
        .and_then(|s| SessionId::try_from(s.as_str()).ok());
    let launch_id = row
        .get::<_, Option<String>>(4)?
        .and_then(|s| s.parse::<u64>().ok())
        .map(LaunchId::from);
    let provider_str: String = row.get(5)?;
    let provider =
        rule_codec::provider_from_str(&provider_str).unwrap_or(tug_domain::Provider::Anthropic);
    let model: Option<String> = row.get(6)?;
    let advisor_model: Option<String> = row.get(7)?;
    let role_str: String = row.get(8)?;
    let role = rule_codec::role_from(&role_str).unwrap_or(tug_domain::Role::Main);
    let account_id = row
        .get::<_, Option<String>>(9)?
        .and_then(|s| s.parse::<u64>().ok())
        .map(AccountId::from);
    let outcome_kind: String = row.get(10)?;
    let how: Option<String> = row.get(11)?;
    let reason: Option<String> = row.get(12)?;
    let moved = row.get::<_, i64>(13)? != 0;
    let from_account_id = row
        .get::<_, Option<String>>(14)?
        .and_then(|s| s.parse::<u64>().ok())
        .map(AccountId::from);
    let passed_over_json: String = row.get(15)?;
    let passed_over: Vec<PassedOverRow> =
        serde_json::from_str(&passed_over_json).unwrap_or_default();
    let rule_ids_json: String = row.get(16)?;
    let rule_ids: Vec<RuleId> = serde_json::from_str::<Vec<String>>(&rule_ids_json)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| RuleId::try_from(s.as_str()).ok())
        .collect();

    Ok(DecisionRow {
        id,
        entry: DecisionEntry {
            ts,
            request_id,
            session_id,
            launch_id,
            provider,
            model,
            advisor_model,
            role,
            account_id,
            outcome_kind,
            how,
            reason,
            moved,
            from_account_id,
            passed_over,
            rule_ids,
        },
    })
}

fn parse_session_row(row: &Row<'_>) -> rusqlite::Result<SessionEntry> {
    let raw_id: String = row.get(0)?;
    let id = SessionId::try_from(raw_id.as_str()).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            "invalid session_id".into(),
        )
    })?;
    let client: String = row.get(1)?;
    let launch_id = row
        .get::<_, Option<String>>(2)?
        .and_then(|s| s.parse::<u64>().ok())
        .map(LaunchId::from);
    let folder = row.get::<_, Option<String>>(3)?.and_then(|s| Text::new(&s));
    let pid = row
        .get::<_, Option<i64>>(4)?
        .and_then(|n| u32::try_from(n).ok());
    let pid_started_at = row.get::<_, Option<i64>>(5)?.map(Time::from_millis);
    let title = row.get::<_, Option<String>>(6)?.and_then(|s| Text::new(&s));
    let first_seen_at = Time::from_millis(row.get::<_, i64>(7)?);
    let last_seen_at = Time::from_millis(row.get::<_, i64>(8)?);
    Ok(SessionEntry {
        id,
        client,
        launch_id,
        folder,
        pid,
        pid_started_at,
        title,
        first_seen_at,
        last_seen_at,
    })
}

fn row_u64(row: &Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Integer(v) => Ok(u64::try_from(v).unwrap_or(0)),
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "SQLite promotes sum() to REAL only on i64 overflow; clamp cleanly to u64"
        )]
        rusqlite::types::ValueRef::Real(f) if f.is_finite() && f >= 0.0 => {
            Ok(if f >= u64::MAX as f64 {
                u64::MAX
            } else {
                f as u64
            })
        }
        rusqlite::types::ValueRef::Null => Ok(0),
        other @ (rusqlite::types::ValueRef::Real(_)
        | rusqlite::types::ValueRef::Text(_)
        | rusqlite::types::ValueRef::Blob(_)) => Err(rusqlite::Error::InvalidColumnType(
            idx,
            idx.to_string(),
            other.data_type(),
        )),
    }
}

fn parse_totals_at_zero(row: &Row<'_>) -> rusqlite::Result<UsageTotals> {
    parse_totals_at(row, 0)
}

fn parse_totals_at(row: &Row<'_>, base: usize) -> rusqlite::Result<UsageTotals> {
    Ok(UsageTotals {
        requests: row_u64(row, base)?,
        tokens: row_u64(row, base + 1)?,
        input_tokens: row_u64(row, base + 2)?,
        output_tokens: row_u64(row, base + 3)?,
        cache_read_tokens: row_u64(row, base + 4)?,
        cache_write_tokens: row_u64(row, base + 5)?,
        cost_micro: row_u64(row, base + 6)?,
        unpriced_requests: row_u64(row, base + 7)?,
    })
}

#[cfg(test)]
mod tests {
    use crate::Store;

    #[test]
    fn store_reader_is_strictly_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let (_, store) = Store::open(dir.path()).unwrap();
        let reader = store.reader().unwrap();
        assert!(reader.try_write_for_test().is_err());
        drop(reader);
        drop(store);
    }
}
