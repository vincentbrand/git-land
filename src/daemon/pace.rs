//! How often the runner asks GitHub about its pull requests.
//!
//! A look at one PR costs about three API requests, and GitHub gives a
//! user a limited number per hour for everything they do. So the handoff
//! step runs as often as the runner likes, but it looks at each open PR
//! only when this module says so:
//!
//! - while GitHub is checking it, every [`FOLLOW_SECONDS`] (or
//!   `GIT_LAND_FOLLOW_SECONDS`);
//! - [`SLOW_FACTOR`] times as long when nothing but a person moves it any
//!   more: it failed, or it is green and waits to be merged.
//!
//! When GitHub says that the limit is reached the runner stops handing
//! off altogether for [`QUIET_FIRST`], doubling up to [`QUIET_MAX`] while
//! it keeps saying so.
//!
//! Only the runner is paced. `git land go` and the others look at once.
//! Nothing is stored: a runner that starts looks at every PR.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::handoff::HandoffStatus;

/// Seconds between two looks at a PR that GitHub is checking.
pub const FOLLOW_SECONDS: u64 = 60;

/// Overrides [`FOLLOW_SECONDS`]; 0 looks on every step.
pub const ENV_FOLLOW_SECONDS: &str = "GIT_LAND_FOLLOW_SECONDS";

pub const SLOW_FACTOR: u32 = 5;

pub const QUIET_FIRST: Duration = Duration::from_secs(15 * 60);
pub const QUIET_MAX: Duration = Duration::from_secs(60 * 60);

pub struct Pace {
    interval: Duration,
    /// PR number → when it is looked at again.
    next: HashMap<u64, Instant>,
    quiet_until: Option<Instant>,
    /// How long the last quiet period was; zero when GitHub answers.
    quiet: Duration,
}

impl Pace {
    pub fn new(interval: Duration) -> Pace {
        Pace {
            interval,
            next: HashMap::new(),
            quiet_until: None,
            quiet: Duration::ZERO,
        }
    }

    pub fn from_env() -> Pace {
        let seconds = std::env::var(ENV_FOLLOW_SECONDS)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(FOLLOW_SECONDS);
        Pace::new(Duration::from_secs(seconds))
    }

    /// Is it time to look at this PR? A yes counts as the look.
    pub fn look(&mut self, pr: u64, status: HandoffStatus, now: Instant) -> bool {
        if self.next.get(&pr).is_some_and(|next| now < *next) {
            return false;
        }
        let wait = if status == HandoffStatus::Failed {
            self.interval * SLOW_FACTOR
        } else {
            self.interval
        };
        self.next.insert(pr, now + wait);
        true
    }

    /// What the look found: `outcome` as in the step's report.
    pub fn found(&mut self, pr: u64, outcome: &str, now: Instant) {
        match outcome {
            "waiting" => {}
            "merged" | "closed" => {
                self.next.remove(&pr);
            }
            _ => {
                self.next.insert(pr, now + self.interval * SLOW_FACTOR);
            }
        }
    }

    /// True while GitHub is left alone after it refused.
    pub fn quiet(&self, now: Instant) -> bool {
        self.quiet_until.is_some_and(|until| now < until)
    }

    /// GitHub said the limit is reached. Returns how long it is left alone.
    pub fn refused(&mut self, now: Instant) -> Duration {
        self.quiet = (self.quiet * 2).clamp(QUIET_FIRST, QUIET_MAX);
        self.quiet_until = Some(now + self.quiet);
        self.quiet
    }

    /// GitHub answered.
    pub fn answered(&mut self) {
        self.quiet = Duration::ZERO;
        self.quiet_until = None;
    }
}

/// Is this the message of a request that GitHub refused because the user
/// made too many?
pub fn is_rate_limit(message: &str) -> bool {
    message.to_lowercase().contains("rate limit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pr_is_looked_at_on_an_interval_of_its_own_and_slower_when_it_waits_for_a_person() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut pace = Pace::new(Duration::from_secs(60));
        let open = HandoffStatus::PrOpen;
        assert!(pace.look(1, open, at(0)));
        assert!(!pace.look(1, open, at(10)));
        assert!(pace.look(2, open, at(10)), "each PR has its own");
        assert!(!pace.look(1, open, at(59)));
        assert!(pace.look(1, open, at(60)));
        pace.found(1, "green", at(60));
        assert!(!pace.look(1, open, at(200)));
        assert!(pace.look(1, open, at(360)));
        assert!(pace.look(3, HandoffStatus::Failed, at(0)));
        assert!(!pace.look(3, HandoffStatus::Failed, at(299)));
        assert!(pace.look(3, HandoffStatus::Failed, at(300)));
        let mut always = Pace::new(Duration::ZERO);
        assert!(always.look(1, open, at(0)) && always.look(1, open, at(0)));
    }

    #[test]
    fn a_refusal_is_answered_with_a_growing_silence() {
        let start = Instant::now();
        let mut pace = Pace::new(Duration::ZERO);
        assert!(!pace.quiet(start));
        assert_eq!(pace.refused(start), QUIET_FIRST);
        assert!(pace.quiet(start + Duration::from_secs(60)));
        assert!(!pace.quiet(start + QUIET_FIRST));
        assert_eq!(pace.refused(start), QUIET_FIRST * 2);
        assert_eq!(pace.refused(start), QUIET_MAX);
        assert_eq!(pace.refused(start), QUIET_MAX);
        pace.answered();
        assert!(!pace.quiet(start));
        assert_eq!(pace.refused(start), QUIET_FIRST);
        assert!(is_rate_limit(
            "`gh pr view` failed: GraphQL: API rate limit already exceeded for user ID 1"
        ));
        assert!(!is_rate_limit("connection reset"));
    }
}
