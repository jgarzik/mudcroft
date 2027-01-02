//! Noticing that the other end of a connection is gone.
//!
//! A machine that loses power or its network closes nothing: its connection
//! just falls silent, and its player would stand in the world for good. So
//! each end that holds players pings, and counts what stays unanswered.

use std::time::Duration;

use tokio::time::{Interval, MissedTickBehavior};

/// How often to ping, unless told otherwise
pub const PING_EVERY: Duration = Duration::from_secs(30);

/// Unanswered pings after which the other end counts as gone
const ENOUGH: u32 = 2;

/// Counts the pings that the other end leaves unanswered
pub(super) struct Liveness {
    /// (ticks that a long command held up are not made up for: the answers
    /// that wait behind it are read first)
    ticks: Interval,
    unanswered: u32,
}

impl Liveness {
    pub fn new(every: Duration) -> Self {
        let start = tokio::time::Instant::now() + every;
        let mut ticks = tokio::time::interval_at(start, every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            ticks,
            unanswered: 0,
        }
    }

    /// Anything at all came from the other end
    pub fn heard(&mut self) {
        self.unanswered = 0;
    }

    /// When the next ping is due: whether to send it, or else the other end
    /// is gone. Cancel-safe.
    pub async fn ping_due(&mut self) -> bool {
        self.ticks.tick().await;
        if self.unanswered >= ENOUGH {
            return false;
        }
        self.unanswered += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn test_gone_when_it_answers_nothing() {
        let mut there = Liveness::new(PING_EVERY);
        for _ in 0..10 {
            assert!(there.ping_due().await);
            there.heard();
        }
        assert!(there.ping_due().await);
        assert!(there.ping_due().await, "one answer may be late");
        assert!(!there.ping_due().await);
    }
}
