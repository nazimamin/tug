//! Synthetic Anthropic accounts and quota models used by [`FakeAnthropic`](crate::FakeAnthropic).

use std::fmt;

/// Logical account identifier assigned by a test.
///
/// [`FakeAnthropic`](crate::FakeAnthropic) attaches this ID to each
/// [`RecordedRequest`](crate::RecordedRequest) so tests can assert account
/// selection without comparing raw tokens.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(String);

impl AccountId {
    /// Creates an account ID from `name`.
    pub fn new(name: impl Into<String>) -> AccountId {
        AccountId(name.into())
    }

    /// Returns the account ID as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for AccountId {
    fn from(name: &str) -> AccountId {
        AccountId::new(name)
    }
}

/// An Anthropic account registered with [`FakeAnthropic`](crate::FakeAnthropic).
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// Logical account name used in test assertions.
    pub id: AccountId,
    /// Access token matched against `authorization: Bearer <token>` or `x-api-key`.
    pub access_token: String,
    /// Refresh token accepted by the token endpoint for rotation.
    pub refresh_token: String,
    /// Initial quota headers reported on replies for this account.
    pub quota: Quota,
}

impl Account {
    /// Creates an account named `id` with deterministic synthetic tokens and no quota windows.
    pub fn new(id: &str) -> Account {
        Account {
            id: AccountId::new(id),
            access_token: access_token(id, 0),
            refresh_token: refresh_token(id, 0),
            quota: Quota::default(),
        }
    }
}

/// The access token the fake hands out for an account at its `generation`-th
/// refresh. Generation 0 is the one [`Account::new`] starts with.
pub(crate) fn access_token(id: &str, generation: u64) -> String {
    format!("fake-access-{id}-{generation}")
}

/// The refresh token that goes with [`access_token`].
pub(crate) fn refresh_token(id: &str, generation: u64) -> String {
    format!("fake-refresh-{id}-{generation}")
}

/// Current access and refresh tokens held by an account.
///
/// Both tokens rotate when the fake grants a refresh or completes an OAuth
/// code exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    /// The access token the fake accepts for the account.
    pub access: String,
    /// The refresh token the token endpoint accepts for the account.
    pub refresh: String,
}

/// One of the quota windows a Claude subscription reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Window {
    /// The 5-hour session window, `anthropic-ratelimit-unified-5h-*`.
    FiveHour,
    /// The weekly window shared by every model, `anthropic-ratelimit-unified-7d-*`.
    Weekly,
    /// The weekly window of the Fable models, `anthropic-ratelimit-unified-7d_oi-*`.
    FableWeekly,
}

/// Utilization and reset timestamp for a single quota window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    /// Fraction of the window used, where `1.0` means full and values may exceed `1.0`.
    pub utilization: f64,
    /// Window reset timestamp in seconds since the Unix epoch.
    ///
    /// Always emitted verbatim in quota headers. When the fake runs with a
    /// [`Clock`](crate::Clock), passing this timestamp resets the window.
    pub resets_at: u64,
}

/// Quota readings reported for an account.
///
/// Leaving a window as `None` omits its headers from replies, matching an
/// account that does not expose that window.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Quota {
    /// The 5-hour session window.
    pub five_hour: Option<Usage>,
    /// The weekly window shared by all models.
    pub weekly: Option<Usage>,
    /// The Fable weekly window.
    ///
    /// Emitted only on replies to Fable model requests or on refusals that
    /// name this window.
    pub fable_weekly: Option<Usage>,
}

impl Quota {
    /// Returns the usage recorded for `window`, if any.
    pub fn get(&self, window: Window) -> Option<Usage> {
        match window {
            Window::FiveHour => self.five_hour,
            Window::Weekly => self.weekly,
            Window::FableWeekly => self.fable_weekly,
        }
    }

    fn slot(&mut self, window: Window) -> &mut Option<Usage> {
        match window {
            Window::FiveHour => &mut self.five_hour,
            Window::Weekly => &mut self.weekly,
            Window::FableWeekly => &mut self.fable_weekly,
        }
    }

    /// Records `window` as spent, resetting at `resets_at`.
    pub(crate) fn spend(&mut self, window: Window, resets_at: u64) {
        *self.slot(window) = Some(Usage {
            utilization: spent_utilization(window),
            resets_at,
        });
    }

    /// Starts afresh every window whose reset is at or before `now`, in
    /// seconds since the Unix epoch: utilization 0, and the reset moved on by
    /// whole periods until it is after `now`. Returns the windows it started.
    pub(crate) fn reset_passed(&mut self, now: u64) -> Vec<Window> {
        Window::ALL
            .into_iter()
            .filter(|&window| {
                let slot = self.slot(window);
                let Some(usage) = slot.filter(|usage| usage.resets_at <= now) else {
                    return false;
                };
                let period = window.period();
                let periods = (now - usage.resets_at) / period + 1;
                *slot = Some(Usage {
                    utilization: 0.0,
                    resets_at: usage
                        .resets_at
                        .saturating_add(periods.saturating_mul(period)),
                });
                true
            })
            .collect()
    }

    /// The first window this quota states at 1.0 or more.
    pub(crate) fn spent_window(&self) -> Option<Window> {
        Window::ALL.into_iter().find(|&window| {
            self.get(window)
                .is_some_and(|usage| usage.utilization >= 1.0)
        })
    }
}

impl Window {
    /// Every window, in the order the quota headers state them.
    pub(crate) const ALL: [Window; 3] = [Window::FiveHour, Window::Weekly, Window::FableWeekly];

    /// Returns whether `self` applies to a request.
    ///
    /// A spent Fable weekly window (`7d_oi`) restricts only Fable model
    /// requests and leaves other models unaffected.
    pub(crate) fn covers(self, fable_request: bool) -> bool {
        self != Window::FableWeekly || fable_request
    }

    /// Returns the length of this quota window in seconds (5 hours or 7 days).
    pub(crate) fn period(self) -> u64 {
        match self {
            Window::FiveHour => 5 * 3600,
            Window::Weekly | Window::FableWeekly => 7 * 24 * 3600,
        }
    }
}

/// Returns the synthetic utilization emitted when `window` is spent (`1.0` for
/// 5-hour and weekly windows, `1.01` for Fable weekly).
fn spent_utilization(window: Window) -> f64 {
    match window {
        Window::FiveHour | Window::Weekly => 1.0,
        Window::FableWeekly => 1.01,
    }
}
