//! Online and offline config editing shared by settings commands (`tug
//! threshold`, `tug accounts priority`, `tug probe`, `tug warmup`, `tug
//! distribute`, and profile reservations).
//!
//! When `tug serve` is running, edits go through `PATCH /v1/settings`, retrying
//! for up to 5 seconds if another process holds the config lock. When the
//! server is stopped, edits are applied directly to `config.toml` through
//! `tug-config` with atomic lock-file coordination.

use std::path::Path;
use std::time::Duration;

use tokio::time::{Instant, sleep};
use tug_client::{Client, Error as ClientError};
use tug_config::{ConfigFile, Edit, LOCK_WAIT};
use tug_domain::{
    AdaptiveConfig, AdaptiveScoring as DomainScoring, AdvisorEligibility as Advisor, Bucket,
    DistributionMode as DomainDistribution, ExpiryRoutingSettings as DomainExpiry,
};
use tug_protocol::{
    AdaptiveScoring, AdaptiveSettings, AdvisorEligibility, DistributionMode, ErrorCode,
    ExpiryRoutingSettings, PoolSettings, Settings, SettingsChanged, SettingsEdit, SettingsFile,
    SettingsPatch, Text, ThresholdKey, Thresholds,
};

use crate::execute::Context;
use crate::exit::Error;
use crate::server;

/// How long a lock the server reports is asked again for, since the first
/// try.
const LOCK_FOR: Duration = Duration::from_secs(5);
/// How often it is asked again.
const ASK_EVERY: Duration = Duration::from_millis(250);
/// How many times an edit with the server down is made, on a file that
/// keeps changing under it.
const TRIES: usize = 3;

/// The entries of a threshold table: the key in the config file and on the
/// wire, and the bucket it names, `None` for `default`.
pub(crate) const KEYS: [(&str, ThresholdKey, Option<Bucket>); 7] = [
    ("default", ThresholdKey::Default, None),
    ("unified5h", ThresholdKey::Unified5h, Some(Bucket::FiveHour)),
    ("unified7d", ThresholdKey::Unified7d, Some(Bucket::Weekly)),
    (
        "unified7d_sonnet",
        ThresholdKey::Unified7dSonnet,
        Some(Bucket::Sonnet),
    ),
    (
        "unified7d_fable",
        ThresholdKey::Unified7dFable,
        Some(Bucket::Fable),
    ),
    ("tokens", ThresholdKey::Tokens, Some(Bucket::Tokens)),
    ("requests", ThresholdKey::Requests, Some(Bucket::Requests)),
];

/// Sends `edits` in one `PATCH /v1/settings`. A 423 `config_locked` is
/// asked again every 250 ms until 5 seconds have passed since the first
/// try. The server tries the lock for a quarter of a second and never
/// longer, so no launch and no other change waits behind it.
///
/// # Errors
///
/// [`Error::LockHeld`] with the lock file the server named, when the lock
/// stayed held, and [`Error::Call`] for every other failure, `NotRunning`
/// among them.
pub(crate) async fn on_server(
    client: &Client,
    edits: &[SettingsEdit],
) -> Result<SettingsChanged, Error> {
    let patch = SettingsPatch {
        edits: edits.to_vec(),
    };
    asking_again(client, || client.edit_settings(&patch)).await
}

/// Makes `call`, a call of `client` that edits the config file, and makes it
/// again every 250 ms while the server answers 423 `config_locked`, until 5
/// seconds have passed since the first try. `tug threshold`, `tug accounts
/// priority` and `tug accounts rename` each wait so. The server tries the lock
/// for a quarter of a second and never longer, so no launch and no other change
/// waits behind it.
///
/// # Errors
///
/// [`Error::LockHeld`] with the lock file the server named, when the lock
/// stayed held, and the error [`server::explained`] gives for every other
/// failure, `NotRunning` among them.
pub(crate) async fn asking_again<T, F>(
    client: &Client,
    mut call: impl FnMut() -> F,
) -> Result<T, Error>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let started = Instant::now();
    loop {
        match call().await {
            Err(ClientError::Refused(problem)) if problem.code == ErrorCode::ConfigLocked => {
                let waited = started.elapsed();
                if waited >= LOCK_FOR {
                    return Err(Error::LockHeld(problem.detail));
                }
                sleep(ASK_EVERY.min(LOCK_FOR - waited)).await;
            }
            Err(error) => return Err(server::explained(client, error).await),
            Ok(answer) => return Ok(answer),
        }
    }
}

/// Makes `edits` in the config file itself, in one write, for a server that
/// is not running, and gives the file as it was read and as it was written.
/// A file that changed under the edit is read again and the edit made
/// again, three times at most, as the server makes it.
///
/// # Errors
///
/// [`Error::LockHeld`] when another program held the lock for 5 seconds
/// ([`LOCK_WAIT`]), and [`Error::Config`] when the file cannot be found,
/// read or written, fails its check, or kept changing.
pub(crate) async fn on_file(
    context: &Context,
    edits: Vec<Edit>,
) -> Result<(ConfigFile, ConfigFile), Error> {
    let path = server::config_path(context)?;
    tokio::task::spawn_blocking(move || edit_file(&path, &edits, ConfigFile::read))
        .await
        .map_err(|_| Error::Stopped)?
}

/// The edit of [`on_file`], with the file read by `read`, which a test
/// makes race a save of the file.
fn edit_file(
    path: &Path,
    edits: &[Edit],
    mut read: impl FnMut(&Path) -> Result<ConfigFile, tug_config::Error>,
) -> Result<(ConfigFile, ConfigFile), Error> {
    let failed = |error| Error::Config {
        path: Some(server::shown_path(path)),
        error: Box::new(error),
    };
    let mut tries = 1;
    loop {
        let file = read(path).map_err(failed)?;
        match file.edit_within(edits, LOCK_WAIT) {
            Ok(edited) => return Ok((file, edited)),
            Err(tug_config::Error::Changed { .. }) if tries < TRIES => tries += 1,
            Err(tug_config::Error::LockHeld { path, .. }) => {
                return Err(Error::LockHeld(Some(server::shown_path(&path))));
            }
            Err(error) => return Err(failed(error)),
        }
    }
}

/// The config file at the path `context` names, read and checked, for a
/// server that is not running.
///
/// # Errors
///
/// [`Error::Config`] when it cannot be found or read, or fails its check.
pub(crate) async fn read_file(context: &Context) -> Result<ConfigFile, Error> {
    let path = server::config_path(context)?;
    tokio::task::spawn_blocking(move || {
        ConfigFile::read(&path).map_err(|error| Error::Config {
            path: Some(server::shown_path(&path)),
            error: Box::new(error),
        })
    })
    .await
    .map_err(|_| Error::Stopped)?
}

/// The settings `file` holds, in the shape of `GET /v1/settings`, for a
/// command's `--json` with the server down: nothing waits for a restart,
/// since nothing is running, and no event is known.
pub(crate) fn settings_of(file: &ConfigFile) -> Settings {
    let config = file.config();
    let pool = config.pool();
    let thresholds = pool.thresholds();
    let switch_threshold = KEYS
        .iter()
        .filter_map(|(_, key, bucket)| {
            let ratio = match bucket {
                None => Some(thresholds.default_ratio()),
                Some(bucket) => thresholds.own(*bucket),
            };
            ratio.map(|ratio| (*key, ratio.value()))
        })
        .collect();
    Settings {
        file: SettingsFile {
            path: Text::new(&file.path().display().to_string()),
            exists: file.exists(),
            fault: None,
            restart_needed: Vec::new(),
        },
        pool: PoolSettings {
            switch_threshold,
            hold_seconds: pool.hold().as_secs(),
            prefer_soonest_weekly_reset: pool.prefer_soonest_weekly_reset(),
            switch_on_session_reset: pool.switch_on_session_reset(),
            advisor_eligibility: match pool.advisor() {
                Advisor::Strict => AdvisorEligibility::Strict,
                Advisor::Prefer => AdvisorEligibility::Prefer,
            },
            quota_probe_seconds: config.quota_probe_seconds(),
            probe_disabled_accounts: config.probe_disabled_accounts(),
            max_held: config.max_held().get(),
            compact_before_switch: Some({
                let compact = pool.compact_before_switch();
                tug_protocol::CompactSettings {
                    enabled: compact.enabled(),
                    margin: compact.margin(),
                    min_body_bytes: u64::try_from(compact.min_body_bytes()).unwrap_or(u64::MAX),
                    cooldown_seconds: compact.cooldown_seconds(),
                }
            }),
            distribute_sessions: distribution_mode_of(pool.distribute()),
            persist_session_affinity: pool.persist_session_affinity(),
            adaptive_distribution: Some(adaptive_settings_of(pool.adaptive())),
            expiry_routing: Some(expiry_routing_of(pool.expiry())),
            warmup_seconds: config.warmup_seconds(),
            warmup_schedule: config
                .warmup_schedule()
                .map(|s| tug_protocol::WarmupSchedule {
                    mode: match s.mode {
                        tug_config::WarmupScheduleMode::Reset => {
                            tug_protocol::WarmupScheduleMode::Reset
                        }
                        tug_config::WarmupScheduleMode::Rolling => {
                            tug_protocol::WarmupScheduleMode::Rolling
                        }
                    },
                    reset_time: Text::new(&s.reset_time),
                    timezone: Text::new(&s.timezone),
                    anchor_reset_at: s.anchor_reset_at.as_deref().map(Text::new),
                }),
            auto_redeem_resets: pool.auto_redeem_resets(),
            codex_redeem_policy: Some({
                let p = pool.codex_redeem_policy();
                tug_protocol::CodexRedeemPolicy {
                    min_days_to_reset: p.min_days_to_reset,
                    max_share: p.max_share,
                    max_per_day: p.max_per_day,
                }
            }),
            session_advice: Some({
                let a = pool.session_advice();
                tug_protocol::SessionAdviceSettings {
                    enabled: a.enabled,
                    max_context_tokens: a.max_context_tokens,
                    cooldown_minutes: a.cooldown_minutes,
                    ask: a.ask,
                }
            }),
        },
        proxy: None,
        sx: None,
        control: None,
        display: None,
        sources: std::collections::BTreeMap::new(),
        last_event: Text::default(),
    }
}

/// Maps a domain [`DomainDistribution`] to its wire [`DistributionMode`].
pub(crate) fn distribution_mode_of(mode: DomainDistribution) -> DistributionMode {
    match mode {
        DomainDistribution::Off => DistributionMode::Off,
        DomainDistribution::Even => DistributionMode::Even,
        DomainDistribution::Adaptive => DistributionMode::Adaptive,
        DomainDistribution::Load => DistributionMode::Load,
    }
}

/// Maps a domain [`DomainExpiry`] to its wire [`ExpiryRoutingSettings`].
pub(crate) fn expiry_routing_of(cfg: DomainExpiry) -> ExpiryRoutingSettings {
    ExpiryRoutingSettings {
        enabled: cfg.enabled,
        tolerance: cfg.tolerance,
        preempt: cfg.preempt,
        reclaim_hours: cfg.reclaim_hours,
        reclaim_across_organizations: cfg.reclaim_across_organizations,
    }
}

fn adaptive_settings_of(cfg: &AdaptiveConfig) -> AdaptiveSettings {
    AdaptiveSettings {
        max_sample_age_ms: u64::try_from(cfg.max_sample_age_ms).unwrap_or(0),
        lookahead_ms: u64::try_from(cfg.lookahead_ms).unwrap_or(0),
        burn_window_ms: u64::try_from(cfg.burn_window_ms).unwrap_or(0),
        burn_alpha: cfg.burn_alpha,
        min_reserve: cfg.min_reserve,
        max_reserve: cfg.max_reserve,
        initial_burn_rate: cfg.initial_burn_rate,
        initial_conc_cap: cfg.initial_conc_cap,
        min_conc_cap: cfg.min_conc_cap,
        max_conc_cap: cfg.max_conc_cap,
        conc_backoff: cfg.conc_backoff,
        conc_backoff_to: cfg.conc_backoff_to,
        conc_growth: cfg.conc_growth,
        max_burn_boost: cfg.max_burn_boost,
        scoring: match cfg.scoring {
            DomainScoring::Burndown => AdaptiveScoring::Burndown,
            DomainScoring::Pressure => AdaptiveScoring::Pressure,
        },
        pressure_five_hour: cfg.pressure_five_hour,
        five_hour_soft_margin: cfg.five_hour_soft_margin,
    }
}

/// A change made with the server down, in the shape of `PATCH
/// /v1/settings`: `dropped` as given, and no account, since the pool was
/// not asked.
pub(crate) fn changed_on_file(edited: &ConfigFile, dropped: Vec<ThresholdKey>) -> SettingsChanged {
    SettingsChanged {
        settings: settings_of(edited),
        dropped,
        accounts: Vec::new(),
    }
}

/// Each entry of a pool's threshold table but its default, with its key in
/// the config file, in the table's fixed order.
pub(crate) fn entries(thresholds: &Thresholds) -> Vec<(&'static str, f64)> {
    thresholds
        .iter()
        .filter(|(key, _)| *key != ThresholdKey::Default)
        .map(|(key, ratio)| {
            let word = key_word(key).unwrap_or("an entry this tug does not know");
            (word, ratio)
        })
        .collect()
}

/// The key of `key` in the config file.
pub(crate) fn key_word(key: ThresholdKey) -> Option<&'static str> {
    KEYS.iter()
        .find(|(_, wire, _)| *wire == key)
        .map(|(word, _, _)| *word)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const TEXT: &str = "# Mine.\n[pool]\nhold_seconds = 0 # none\n";

    #[test]
    fn an_edit_with_the_server_down_is_made_again_on_a_file_that_changed_three_times_at_most() {
        // Offline edits re-read `config.toml` on concurrent modification,
        // matching the server's optimistic retry loop.
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        // Another writer saves the file after each of the first two reads.
        let mut reads = 0;
        let racing = |path: &Path| {
            let read = ConfigFile::read(path);
            reads += 1;
            if reads <= 2 {
                fs::write(path, format!("# Saved {reads}.\n{TEXT}")).unwrap();
            }
            read
        };
        let (before, after) = edit_file(&path, &[Edit::HoldSeconds(60)], racing).unwrap();
        assert_eq!(before.text(), format!("# Saved 2.\n{TEXT}"));
        let written = "# Saved 2.\n# Mine.\n[pool]\nhold_seconds = 60 # none\n";
        assert_eq!(after.text(), written);
        assert_eq!(fs::read_to_string(&path).unwrap(), written);

        // A file that changes under every try is given up after the third,
        // and keeps the last save.
        let mut reads = 0;
        let always = |path: &Path| {
            let read = ConfigFile::read(path);
            reads += 1;
            fs::write(path, format!("# Saved {reads}.\n{TEXT}")).unwrap();
            read
        };
        let refused = edit_file(&path, &[Edit::HoldSeconds(120)], always);
        assert!(
            matches!(
                &refused,
                Err(Error::Config { error, .. })
                    if matches!(**error, tug_config::Error::Changed { .. })
            ),
            "{refused:?}"
        );
        assert_eq!(reads, 3);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("# Saved 3.\n{TEXT}")
        );
    }
}
