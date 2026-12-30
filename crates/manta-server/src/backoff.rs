//! Reconnect backoff policy shared by every reconnect loop in manta. One
//! policy, one place (MAN-770), used by five loops in two orderings:
//!
//! - sleep the current rung, then climb ([`sleep_then_climb`]): the outbound
//!   RBN uplink (`uplink.rs`, MAN-32), the `[rbn_compare]` feed
//!   (`rbn_compare/feed.rs`) and the skimmer relay (`relay/skimmer.rs`);
//! - climb, then sleep ([`next_backoff`]): `manta-cli`'s live input
//!   `ReconnectingSource` (MAN-73) and its HPSDR receiver group.
//!
//! In both, only a session that stayed up for [`STABLE_UPTIME`] restarts the
//! ladder. A shorter session climbs it exactly like a failed connect, so a
//! server that accepts the login and hangs up is not retried once a second
//! forever (MAN-770).

use std::time::Duration;

pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How long a session must stay productive before its loss restarts the
/// ladder at [`INITIAL_BACKOFF`] (MAN-770). Compared with `>=`: a feed that
/// sends one spot and idles out is lost exactly 60 s later, and that session
/// held for a minute.
pub const STABLE_UPTIME: Duration = Duration::from_secs(60);

/// How a connection attempt ended, for backoff.
///
/// A connection that became productive (the uplink or skimmer completed
/// login, the feed parsed a spot line, a source returned real data) and then
/// stayed up for [`STABLE_UPTIME`] was healthy: its loss retries quickly
/// rather than inherit backoff state from an unrelated earlier outage
/// (MAN-44 CR-2). A connection that was productive for less than that has
/// not shown it, so the ladder keeps growing exactly as for
/// [`AttemptOutcome::NeverConnected`] (MAN-770): a server that drops every
/// session right after login would otherwise be retried once a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Failed before the session became productive.
    NeverConnected,
    /// Was productive for `up_for`, then dropped.
    Disconnected { up_for: Duration },
}

impl AttemptOutcome {
    /// `None` (never productive) is [`AttemptOutcome::NeverConnected`];
    /// `Some(up_for)` is [`AttemptOutcome::Disconnected`].
    pub fn from_uptime(up_for: Option<Duration>) -> Self {
        match up_for {
            None => Self::NeverConnected,
            Some(up_for) => Self::Disconnected { up_for },
        }
    }

    /// Held at least [`STABLE_UPTIME`]: the only outcome that restarts the
    /// ladder.
    pub fn was_stable(&self) -> bool {
        matches!(self, Self::Disconnected { up_for } if *up_for >= STABLE_UPTIME)
    }
}

/// Pure backoff-transition function for climb-then-sleep loops
/// (`ReconnectingSource`, the HPSDR group), split out so this policy is
/// unit-testable without any real sleeping/timing. `current` is the rung the
/// session waited on; `Duration::ZERO` for a first connection, so its short
/// loss waits [`INITIAL_BACKOFF`].
pub fn next_backoff(current: Duration, outcome: &AttemptOutcome) -> Duration {
    if outcome.was_stable() {
        INITIAL_BACKOFF
    } else {
        (current * 2).clamp(INITIAL_BACKOFF, MAX_BACKOFF)
    }
}

/// Sleep-then-climb loops (uplink, `[rbn_compare]` feed, skimmer relay):
/// returns the wait before the next attempt and advances `rung`. A stable
/// loss sleeps the reset [`INITIAL_BACKOFF`] at once rather than a stale
/// grown rung (MAN-44 CR-2) and leaves the rung at 1 s; any other loss sleeps
/// the current rung and climbs.
pub fn sleep_then_climb(rung: &mut Duration, outcome: &AttemptOutcome) -> Duration {
    let wait = if outcome.was_stable() {
        INITIAL_BACKOFF
    } else {
        *rung
    };
    *rung = next_backoff(wait, outcome);
    wait
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short(ms: u64) -> AttemptOutcome {
        AttemptOutcome::Disconnected {
            up_for: Duration::from_millis(ms),
        }
    }

    #[test]
    fn a_short_session_climbs_like_a_failed_connect() {
        let grown = Duration::from_secs(16);
        assert_eq!(next_backoff(grown, &short(50)), Duration::from_secs(32));
        assert_eq!(
            next_backoff(grown, &short(50)),
            next_backoff(grown, &AttemptOutcome::NeverConnected)
        );
        assert!(!short(50).was_stable());
        assert!(!AttemptOutcome::NeverConnected.was_stable());
    }

    #[test]
    fn a_session_up_for_exactly_the_threshold_restarts_the_ladder() {
        let grown = Duration::from_secs(16);
        let exactly = AttemptOutcome::Disconnected {
            up_for: STABLE_UPTIME,
        };
        assert!(exactly.was_stable());
        assert_eq!(next_backoff(grown, &exactly), INITIAL_BACKOFF);
        let just_short = AttemptOutcome::Disconnected {
            up_for: STABLE_UPTIME - Duration::from_millis(1),
        };
        assert!(!just_short.was_stable());
        assert_eq!(next_backoff(grown, &just_short), Duration::from_secs(32));
    }

    #[test]
    fn a_zero_rung_climbs_to_the_initial_backoff() {
        assert_eq!(next_backoff(Duration::ZERO, &short(0)), INITIAL_BACKOFF);
        assert_eq!(
            next_backoff(Duration::ZERO, &AttemptOutcome::NeverConnected),
            INITIAL_BACKOFF
        );
    }

    #[test]
    fn from_uptime_maps_none_to_never_connected() {
        assert_eq!(
            AttemptOutcome::from_uptime(None),
            AttemptOutcome::NeverConnected
        );
        assert_eq!(
            AttemptOutcome::from_uptime(Some(Duration::from_millis(7))),
            short(7)
        );
    }

    /// Ticket scenario 1: a feed (or uplink, or skimmer) that accepts the
    /// login, delivers a line and closes, ten times in a row. The wait
    /// before each reconnect grows, and the tenth connection starts at
    /// least 30 s after the ninth.
    #[test]
    fn ten_short_sessions_wait_1_2_4_8_16_32_60_60_60() {
        let mut rung = INITIAL_BACKOFF;
        let waits: Vec<u64> = (0..9)
            .map(|_| sleep_then_climb(&mut rung, &short(200)).as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert!(Duration::from_secs(waits[8]) >= Duration::from_secs(30));
    }

    /// Ticket scenario 3: a stable loss sleeps 1 s at once, whatever rung an
    /// earlier outage left, and the ladder starts again from the bottom.
    #[test]
    fn a_stable_loss_waits_1_s_and_restarts_the_ladder() {
        let mut rung = Duration::from_secs(32);
        let stable = AttemptOutcome::Disconnected {
            up_for: Duration::from_secs(600),
        };
        let waits: Vec<u64> = [stable, short(100), short(100), short(100)]
            .iter()
            .map(|outcome| sleep_then_climb(&mut rung, outcome).as_secs())
            .collect();
        assert_eq!(waits, [1, 1, 2, 4]);
    }

    /// Ticket scenario 2: an uplink target that completes the login and
    /// closes within 2 s, every time, for 10 minutes.
    ///
    /// A realistic trigger: a cluster server that drops an existing session
    /// when the same callsign logs in again, so two programs on one callsign
    /// evict each other. That behaviour of RBN's server is not verified
    /// here; the manta-side loop is.
    #[test]
    fn login_then_hangup_in_2_s_makes_fewer_than_20_attempts_in_10_minutes() {
        let session = Duration::from_secs(2);
        let outcome = AttemptOutcome::Disconnected { up_for: session };
        let mut rung = INITIAL_BACKOFF;
        let mut now = Duration::ZERO;
        let mut starts = vec![];
        while now < Duration::from_secs(600) {
            starts.push(now);
            now += session;
            now += sleep_then_climb(&mut rung, &outcome);
        }
        assert!(starts.len() < 20, "{} attempts: {starts:?}", starts.len());
        assert!(
            starts[9] - starts[8] >= Duration::from_secs(30),
            "{starts:?}"
        );
    }

    #[test]
    fn backoff_doubles_and_caps_when_never_connected() {
        assert_eq!(
            next_backoff(Duration::from_secs(1), &AttemptOutcome::NeverConnected),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(45), &AttemptOutcome::NeverConnected),
            MAX_BACKOFF
        );
    }

    #[test]
    fn never_connected_ladder_from_initial_is_2_4_8_16_32_60_60() {
        let mut b = INITIAL_BACKOFF;
        let mut seen = vec![];
        for _ in 0..7 {
            b = next_backoff(b, &AttemptOutcome::NeverConnected);
            seen.push(b.as_secs());
        }
        assert_eq!(seen, [2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn policy_constants_are_uplinks_1s_and_60s() {
        assert_eq!(INITIAL_BACKOFF, Duration::from_secs(1));
        assert_eq!(MAX_BACKOFF, Duration::from_secs(60));
    }
}
