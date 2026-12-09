//! Event-stream payload mappings for `GET /v1/events`.
//!
//! Uses an exhaustive `match` over core and domain events with no wildcard arm
//! so adding a new event variant requires explicitly deciding its wire
//! representation. Events identify accounts only by numeric ID and never carry
//! account names, email addresses, tokens, links, file paths, or message text.

use tug_core::{Event as CoreEvent, SignInEnd, Stamped};
use tug_domain::{
    Bucket, CursorKey, Event as Pool, MoveWhy, RestEndedHow, RestartSetting,
    RuleEndReason as DomainEndReason,
};
use tug_protocol::{
    BucketName, Event, EventKind, Family, MoveReason, RestEnd, RuleEndReason, SignInEnd as WireEnd,
    Text, Tokens,
};

use super::account::error_code;
use super::{family, provider, timestamp};

/// Maps a stamped core event into the JSON payload carried on an SSE `data:`
/// line.
pub(crate) fn map_event(stamped: &Stamped) -> Event {
    Event {
        id: Text::new(&stamped.id.to_string()),
        at: timestamp(stamped.at),
        kind: kind(&stamped.event),
    }
}

/// Maps one core event variant to its wire [`EventKind`].
fn kind(event: &CoreEvent) -> EventKind {
    let id = |account: &tug_domain::AccountId| u64::from(*account);
    match event {
        CoreEvent::Pool(Pool::WindowReset { account, bucket }) => EventKind::WindowReset {
            account: id(account),
            bucket: bucket_name(*bucket),
        },
        CoreEvent::Pool(Pool::ReadingStale { account, bucket }) => EventKind::ReadingStale {
            account: id(account),
            bucket: bucket_name(*bucket),
        },
        CoreEvent::Pool(Pool::VerdictStale { account }) => EventKind::VerdictStale {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Resting { account, until }) => EventKind::Resting {
            account: id(account),
            until: timestamp(*until),
        },
        CoreEvent::Pool(Pool::Paused { account, until }) => EventKind::Paused {
            account: id(account),
            until: timestamp(*until),
        },
        CoreEvent::Pool(Pool::RestEnded { account, how }) => EventKind::RestEnded {
            account: id(account),
            how: match how {
                RestEndedHow::Expired => RestEnd::Expired,
                RestEndedHow::Replied => RestEnd::Replied,
            },
        },
        CoreEvent::Pool(Pool::EntitlementDenied {
            account,
            until,
            count,
        }) => EventKind::EntitlementDenied {
            account: id(account),
            until: timestamp(*until),
            count: *count,
        },
        CoreEvent::Pool(Pool::EntitlementCleared { account }) => EventKind::EntitlementCleared {
            account: id(account),
        },
        CoreEvent::Pool(Pool::BillingRefused { account, until }) => EventKind::BillingRefused {
            account: id(account),
            until: timestamp(*until),
        },
        CoreEvent::Pool(Pool::RoutingFailed { account, until }) => EventKind::RoutingFailed {
            account: id(account),
            until: timestamp(*until),
        },
        CoreEvent::Pool(Pool::CredentialRejected {
            account,
            until,
            count,
        }) => EventKind::CredentialRejected {
            account: id(account),
            until: timestamp(*until),
            count: *count,
        },
        CoreEvent::Pool(Pool::CreditsHeld {
            account,
            key,
            until,
        }) => EventKind::CreditsHeld {
            account: id(account),
            family: family(key.family()),
            until: timestamp(*until),
        },
        CoreEvent::Pool(Pool::CreditsHoldEnded {
            account,
            key,
            removed,
        }) => EventKind::CreditsHoldEnded {
            account: id(account),
            family: family(key.family()),
            removed: *removed,
        },
        CoreEvent::Pool(Pool::Errored { account, code }) => EventKind::Errored {
            account: id(account),
            code: error_code(*code),
        },
        CoreEvent::Pool(Pool::Recovered { account }) => EventKind::Recovered {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Added { account }) => EventKind::Added {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Removed { account }) => EventKind::Removed {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Renamed { account }) => EventKind::Renamed {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Enabled { account }) => EventKind::Enabled {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Disabled { account }) => EventKind::Disabled {
            account: id(account),
        },
        CoreEvent::Pool(Pool::PriorityChanged { account }) => EventKind::PriorityChanged {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Switched { account }) => EventKind::Switched {
            account: id(account),
        },
        CoreEvent::Pool(Pool::ChoiceReleased { account }) => EventKind::ChoiceReleased {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Moved {
            provider: moved,
            from,
            to,
            why,
        }) => EventKind::Moved {
            provider: provider(*moved),
            from: from.as_ref().map(id),
            to: id(to),
            why: move_reason(*why),
        },
        CoreEvent::Pool(Pool::Diverted { key, to, around }) => EventKind::Diverted {
            family: served_family(*key),
            to: id(to),
            around: id(around),
        },
        CoreEvent::Pool(Pool::RecheckSent { account, resting }) => EventKind::RecheckSent {
            account: id(account),
            resting: *resting,
        },
        CoreEvent::Pool(Pool::RoutedWithoutAdvisor { model, served }) => {
            EventKind::RoutedWithoutAdvisor {
                model: Text::new(model.as_str()),
                served: *served,
            }
        }
        CoreEvent::Pool(Pool::NarrowingChanged { provider: changed }) => {
            EventKind::NarrowingChanged {
                provider: provider(*changed),
            }
        }
        CoreEvent::Pool(Pool::Cordoned { account }) => EventKind::Cordoned {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Uncordoned { account }) => EventKind::Uncordoned {
            account: id(account),
        },
        CoreEvent::Pool(Pool::Released {
            account,
            conversations,
        }) => EventKind::Released {
            account: id(account),
            released: *conversations,
        },
        CoreEvent::Pool(Pool::RuleAdded { id: rule }) => EventKind::RuleAdded {
            rule: Text::new(rule.as_str()),
        },
        CoreEvent::Pool(Pool::RuleUpdated { id: rule }) => EventKind::RuleUpdated {
            rule: Text::new(rule.as_str()),
        },
        CoreEvent::Pool(Pool::RuleEnded { id: rule, reason }) => EventKind::RuleEnded {
            rule: Text::new(rule.as_str()),
            why: rule_end_reason(*reason),
        },
        CoreEvent::Pool(Pool::ReservationReleased {
            id: rule,
            account,
            reason,
        }) => EventKind::ReservationReleased {
            rule: Text::new(rule.as_str()),
            account: id(account),
            why: rule_end_reason(*reason),
        },
        CoreEvent::UsageRecorded {
            provider: prov,
            account,
            session,
            model,
            effort,
            status,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cost_micro,
        } => EventKind::UsageRecorded {
            provider: Some(provider(*prov)),
            account: account.as_ref().map(id),
            session: session.as_ref().map(|s| Text::new(s.as_str())),
            model: Text::new(model.as_ref().map_or("(unknown)", |m| m.as_str())),
            effort: effort.as_ref().map(|e| Text::new(e.as_str())),
            status: *status,
            tokens: Tokens {
                input: *input_tokens,
                output: *output_tokens,
                cache_read: *cache_read_tokens,
                cache_creation: *cache_write_tokens,
            },
            cost_micro: *cost_micro,
        },
        CoreEvent::Pool(Pool::RestartNeeded { setting }) => EventKind::RestartNeeded {
            key: Text::new(match setting {
                RestartSetting::Hold => "pool.hold_seconds",
                RestartSetting::Ramp => "pool.storm_ramp",
                RestartSetting::Adaptive => "pool.adaptive_distribution",
            }),
        },
        CoreEvent::RestartNeeded { key } => EventKind::RestartNeeded {
            key: Text::new(key),
        },
        CoreEvent::Reloaded => EventKind::Reloaded,
        CoreEvent::ReloadRefused => EventKind::ReloadRefused,
        CoreEvent::SessionSeen { session, launch } => EventKind::SessionSeen {
            session: Text::new(session.as_str()),
            launch: launch.map(u64::from),
        },
        CoreEvent::SessionTitled { session } => EventKind::SessionTitled {
            session: Text::new(session.as_str()),
        },
        CoreEvent::LaunchRegistered { launch } => EventKind::LaunchRegistered {
            launch: u64::from(*launch),
        },
        CoreEvent::LaunchEnded { launch, exit } => EventKind::LaunchEnded {
            launch: u64::from(*launch),
            exit_code: exit.code,
            signal: exit.signal,
        },
        CoreEvent::UnknownLaunchToken => EventKind::UnknownLaunchToken,
        CoreEvent::LoginRenewed { account } => EventKind::LoginRenewed {
            account: id(account),
        },
        CoreEvent::CredentialNotSaved { account } => EventKind::CredentialNotSaved {
            account: id(account),
        },
        CoreEvent::LoginReplaced { account } => EventKind::LoginReplaced {
            account: id(account),
        },
        CoreEvent::RenewalHeld { account, until } => EventKind::RenewalHeld {
            account: id(account),
            until: timestamp(*until),
        },
        CoreEvent::LoginLapsing { account, lapses_at } => EventKind::LoginLapsing {
            account: id(account),
            lapses_at: timestamp(*lapses_at),
        },
        CoreEvent::SignInStarted { sign_in } => EventKind::SignInStarted {
            sign_in: u64::from(*sign_in),
        },
        CoreEvent::SignInEnded { sign_in, outcome } => EventKind::SignInEnded {
            sign_in: u64::from(*sign_in),
            outcome: match outcome {
                SignInEnd::SignedIn => WireEnd::SignedIn,
                SignInEnd::Failed => WireEnd::Failed,
                SignInEnd::Cancelled => WireEnd::Cancelled,
            },
        },
        CoreEvent::Pool(Pool::ModelDenied {
            account,
            model,
            until,
            count,
        }) => EventKind::ModelDenied {
            account: id(account),
            model: Text::new(model.as_str()),
            until: timestamp(*until),
            count: *count,
        },
        CoreEvent::Pool(Pool::ModelDenialCleared { account, model }) => {
            EventKind::ModelDenialCleared {
                account: id(account),
                model: Text::new(model.as_str()),
            }
        }
        CoreEvent::Pool(Pool::ModelDenialsCleared { account }) => EventKind::ModelDenialsCleared {
            account: id(account),
        },
        CoreEvent::Pool(Pool::SubscriptionLost { account, plan }) => EventKind::SubscriptionLost {
            account: id(account),
            plan: Text::new(plan.as_str()),
        },
        CoreEvent::Pool(Pool::SubscriptionRestored { account, plan }) => {
            EventKind::SubscriptionRestored {
                account: id(account),
                plan: Text::new(plan.as_str()),
            }
        }
        CoreEvent::Pool(Pool::SpendEnabled { account }) => EventKind::SpendEnabled {
            account: id(account),
        },
        CoreEvent::Pool(Pool::SpendStarted { account }) => EventKind::SpendStarted {
            account: id(account),
        },
        CoreEvent::Pool(Pool::FamilyQuotaConfirmed { account, bucket }) => {
            EventKind::FamilyQuotaConfirmed {
                account: id(account),
                bucket: bucket_name(*bucket),
            }
        }
        CoreEvent::Pool(Pool::ExtraUsageEntered {
            account,
            tier,
            hop,
            model,
        }) => EventKind::ExtraUsageEntered {
            account: id(account),
            tier: super::account::fallback_tier(*tier),
            hop: *hop,
            model: model.as_ref().map(|m| Text::new(m.as_str())),
        },
        CoreEvent::Pool(Pool::ExtraUsageLeft {
            account,
            tier,
            model,
        }) => EventKind::ExtraUsageLeft {
            account: id(account),
            tier: super::account::fallback_tier(*tier),
            model: model.as_ref().map(|m| Text::new(m.as_str())),
        },
        CoreEvent::ProbeFinished { ok, failed } => EventKind::ProbeFinished {
            ok: *ok,
            failed: *failed,
        },
        CoreEvent::WarmupFinished {
            warmed,
            failed,
            skipped,
        } => EventKind::WarmupFinished {
            warmed: *warmed,
            failed: *failed,
            skipped: *skipped,
        },
        CoreEvent::ResetRedeemed {
            account,
            provider: prov,
            manual,
        } => EventKind::ResetRedeemed {
            account: id(account),
            provider: provider(*prov),
            manual: *manual,
        },
        CoreEvent::RequestStarted {
            flight_id,
            provider: prov,
            account,
            session,
            model,
            effort,
            method,
            path,
            pinned,
        } => EventKind::RequestStarted {
            flight_id: *flight_id,
            provider: provider(*prov),
            account: id(account),
            session: session.as_ref().map(|s| Text::new(s.as_str())),
            model: model.as_ref().map(|m| Text::new(m.as_str())),
            effort: effort.as_ref().map(|e| Text::new(e.as_str())),
            method: method.as_ref().map(|m| Text::new(m.as_str())),
            path: path.as_ref().map(|p| Text::new(p.as_str())),
            pinned: *pinned,
        },
        CoreEvent::RequestFinished {
            flight_id,
            provider: prov,
            account,
            session,
            model,
            effort,
            method,
            path,
            pinned,
            status,
            error_type,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            duration_ms,
        } => EventKind::RequestFinished {
            flight_id: *flight_id,
            provider: provider(*prov),
            account: account.as_ref().map(id),
            session: session.as_ref().map(|s| Text::new(s.as_str())),
            model: model.as_ref().map(|m| Text::new(m.as_str())),
            effort: effort.as_ref().map(|e| Text::new(e.as_str())),
            method: method.as_ref().map(|m| Text::new(m.as_str())),
            path: path.as_ref().map(|p| Text::new(p.as_str())),
            pinned: *pinned,
            status: *status,
            error_type: error_type.as_ref().map(|e| Text::new(e.as_str())),
            tokens: Tokens {
                input: *input_tokens,
                output: *output_tokens,
                cache_read: *cache_read_tokens,
                cache_creation: *cache_write_tokens,
            },
            duration_ms: *duration_ms,
        },
        CoreEvent::ServerDraining { in_flight } => EventKind::ServerDraining {
            in_flight: *in_flight,
        },
        CoreEvent::ServerDrainLifted => EventKind::ServerDrainLifted,
    }
}

/// A bucket as an event names it.
fn rule_end_reason(why: DomainEndReason) -> RuleEndReason {
    match why {
        DomainEndReason::Removed => RuleEndReason::Cleared,
        DomainEndReason::Expired => RuleEndReason::Expired,
        DomainEndReason::Idle => RuleEndReason::Idle,
        DomainEndReason::SessionEnded => RuleEndReason::SessionEnded,
        DomainEndReason::PreemptedByConfig => RuleEndReason::Preempted,
        DomainEndReason::AccountRemoved => RuleEndReason::AccountRemoved,
    }
}

fn bucket_name(bucket: Bucket) -> BucketName {
    match bucket {
        Bucket::FiveHour => BucketName::FiveHour,
        Bucket::Weekly => BucketName::Weekly,
        Bucket::Fable => BucketName::Fable,
        Bucket::Sonnet => BucketName::Sonnet,
        Bucket::Tokens => BucketName::Tokens,
        Bucket::Requests => BucketName::Requests,
    }
}

/// Why a provider's current account changed.
fn move_reason(why: MoveWhy) -> MoveReason {
    match why {
        MoveWhy::Start => MoveReason::Start,
        MoveWhy::Rotation => MoveReason::Rotation,
        MoveWhy::Priority => MoveReason::Priority,
        MoveWhy::SoonerReset => MoveReason::SoonerReset,
        MoveWhy::FiveHourReset => MoveReason::FiveHourReset,
        MoveWhy::Recheck => MoveReason::Recheck,
        MoveWhy::Revived => MoveReason::Revived,
        MoveWhy::Switch => MoveReason::Switch,
    }
}

/// The family of the requests a diversion sends around the current
/// account, as the domain names the family of a key: Opus stands for every
/// model the shared weekly bucket governs, and a key of a request that
/// named no model is `other`.
fn served_family(key: CursorKey) -> Family {
    key.family().map_or(Family::Other, family)
}

#[cfg(test)]
mod tests {
    use tug_domain::{Family as DomainFamily, Model, ModelId};

    use super::*;

    fn model(family: DomainFamily) -> Model {
        Model::new(ModelId::new("claude-x").unwrap(), family)
    }

    /// `pool.diverted` names the family whose requests went around the
    /// current account, whatever their advisor, and the shared weekly
    /// bucket's families read as Opus.
    #[test]
    fn a_diversion_names_the_family_of_its_requests() {
        let families = [
            DomainFamily::Opus,
            DomainFamily::Haiku,
            DomainFamily::Other,
            DomainFamily::Fable,
            DomainFamily::Sonnet,
        ];
        let advisors = [None, Some(DomainFamily::Fable), Some(DomainFamily::Opus)];
        let mut named = Vec::new();
        for own in families {
            for advisor in advisors {
                let key = CursorKey::of(Some(&model(own)), advisor.map(model).as_ref());
                named.push(served_family(key));
            }
        }
        let expected = [Family::Opus; 9]
            .into_iter()
            .chain([Family::Fable; 3])
            .chain([Family::Sonnet; 3]);
        assert_eq!(named, expected.collect::<Vec<_>>());
        assert_eq!(served_family(CursorKey::of(None, None)), Family::Other);
    }
}
