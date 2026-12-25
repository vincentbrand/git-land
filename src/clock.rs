//! Time source for everything in the tool.
//!
//! Real time by default. Setting the environment variable `GIT_LAND_NOW`
//! (unix seconds or RFC 3339) pins the clock, so integration tests that go
//! through the binary can control time. Nothing in the crate may call
//! `SystemTime::now()` directly; take the clock from the [`crate::Context`].

use std::time::{SystemTime, UNIX_EPOCH};

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::{Error, Result};

/// Environment variable that pins the clock.
pub const ENV_NOW: &str = "GIT_LAND_NOW";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clock {
    /// Unix seconds when pinned, `None` for real time.
    fixed: Option<i64>,
}

impl Clock {
    /// The real system clock.
    pub fn system() -> Self {
        Clock { fixed: None }
    }

    /// A clock that always answers `unix_seconds`.
    pub fn fixed(unix_seconds: i64) -> Self {
        Clock {
            fixed: Some(unix_seconds),
        }
    }

    /// The system clock, or a pinned one when `GIT_LAND_NOW` is set.
    pub fn from_env() -> Result<Self> {
        match std::env::var(ENV_NOW) {
            Ok(value) => Self::from_env_value(Some(&value)),
            Err(std::env::VarError::NotPresent) => Ok(Self::system()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(Error::Clock(format!("{ENV_NOW} is not valid UTF-8")))
            }
        }
    }

    /// Like [`Clock::from_env`], with the variable's value passed in.
    /// `None` and the empty string mean real time.
    pub fn from_env_value(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim) {
            None | Some("") => Ok(Self::system()),
            Some(text) => parse_timestamp(text).map(Self::fixed).map_err(|_| {
                Error::Clock(format!(
                    "invalid {ENV_NOW} value {text:?}: expected unix seconds or an RFC 3339 time"
                ))
            }),
        }
    }

    /// True when the clock is pinned.
    pub fn is_fixed(&self) -> bool {
        self.fixed.is_some()
    }

    /// Now, as unix seconds.
    pub fn now(&self) -> i64 {
        match self.fixed {
            Some(seconds) => seconds,
            None => system_millis() / 1000,
        }
    }

    /// Now, as unix milliseconds. A pinned clock answers whole seconds.
    pub fn now_millis(&self) -> i64 {
        match self.fixed {
            Some(seconds) => seconds.saturating_mul(1000),
            None => system_millis(),
        }
    }

    /// Now, as an RFC 3339 string in UTC, e.g. `2026-01-01T00:00:00Z`.
    pub fn now_rfc3339(&self) -> String {
        format_rfc3339(self.now())
    }
}

fn system_millis() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Parse a point in time into unix seconds. Accepts unix seconds
/// (`1767225600`), RFC 3339 (`2026-01-01T00:00:00Z`) and a plain date
/// (`2026-01-01`, meaning midnight UTC). Used for `GIT_LAND_NOW` and for
/// user input such as `report --since`.
pub fn parse_timestamp(text: &str) -> Result<i64> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<i64>() {
        return Ok(seconds);
    }
    if let Ok(moment) = OffsetDateTime::parse(text, &Rfc3339) {
        return Ok(moment.unix_timestamp());
    }
    if let Some(seconds) = parse_date(text) {
        return Ok(seconds);
    }
    Err(Error::Clock(format!(
        "invalid time {text:?}: expected unix seconds, an RFC 3339 time or YYYY-MM-DD"
    )))
}

fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    let month = time::Month::try_from(month.parse::<u8>().ok()?).ok()?;
    let date = time::Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp())
}

/// Unix seconds as an RFC 3339 string in UTC. Out-of-range values fall back
/// to the plain number, so this never fails.
pub fn format_rfc3339(unix_seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(unix_seconds)
        .ok()
        .and_then(|moment| moment.format(&Rfc3339).ok())
        .unwrap_or_else(|| unix_seconds.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_empty_means_system_time() {
        assert!(!Clock::from_env_value(None).unwrap().is_fixed());
        assert!(!Clock::from_env_value(Some("  ")).unwrap().is_fixed());
        let now = Clock::system().now();
        assert!(now > 1_700_000_000, "system clock looks wrong: {now}");
    }

    #[test]
    fn override_with_unix_seconds() {
        let clock = Clock::from_env_value(Some("1767225600")).unwrap();
        assert!(clock.is_fixed());
        assert_eq!(clock.now(), 1_767_225_600);
        assert_eq!(clock.now_millis(), 1_767_225_600_000);
        assert_eq!(clock.now_rfc3339(), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn override_with_rfc3339() {
        let clock = Clock::from_env_value(Some("2026-01-01T02:00:00+02:00")).unwrap();
        assert_eq!(clock.now(), 1_767_225_600);
    }

    #[test]
    fn invalid_override_is_a_one_line_error() {
        let err = Clock::from_env_value(Some("yesterday"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("GIT_LAND_NOW"), "{err}");
        assert!(err.contains("yesterday"), "{err}");
        assert_eq!(err.lines().count(), 1);
    }

    #[test]
    fn parse_timestamp_accepts_dates() {
        assert_eq!(parse_timestamp("2026-01-01").unwrap(), 1_767_225_600);
        assert!(parse_timestamp("2026-13-01").is_err());
        assert!(parse_timestamp("01/01/2026").is_err());
    }

    #[test]
    fn fixed_clock_does_not_move() {
        let clock = Clock::fixed(42);
        assert_eq!(clock.now(), 42);
        assert_eq!(clock.now(), 42);
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
    }
}
