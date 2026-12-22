//! Time source and Chicago-local formatting.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use chrono_tz::America::Chicago;

/// A source of the current instant. Hosts pass one in so tests can fix time.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// The wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock that always returns the same instant.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// The calendar date in Chicago at `now`.
pub fn today_central(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Chicago).date_naive()
}

/// `now` as RFC 3339 with the Chicago offset, seconds precision.
pub fn rfc3339_central(now: DateTime<Utc>) -> String {
    now.with_timezone(&Chicago)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}
