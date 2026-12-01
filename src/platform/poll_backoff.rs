//! Adaptive sleep for peek-before-read polling of synchronous Windows pipes.
//!
//! Windows named pipes opened for synchronous I/O have no read timeout, so the
//! readers peek, and sleep between empty peeks. A fixed 1-2 ms sleep costs
//! hundreds of wakeups per second per idle pipe. `PollBackoff` keeps the short
//! interval while traffic is recent and stretches it toward `MAX_POLL_INTERVAL`
//! after a run of empty polls. Any data resets it, so a keystroke after a busy
//! period is still picked up at the fast interval.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Longest sleep between empty polls of an idle pipe.
pub(crate) const MAX_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// Empty polls at the base interval before the sleep starts to grow. At a 2 ms
/// base this is about 100 ms of quiet.
pub(crate) const FAST_EMPTY_POLLS: u32 = 50;

/// Sleep before the next peek after `empty_polls` consecutive empty peeks:
/// `base` for the first `FAST_EMPTY_POLLS`, then doubling up to
/// `MAX_POLL_INTERVAL` (never below `base`).
#[cfg(test)]
pub(crate) fn poll_backoff_delay(base: Duration, empty_polls: u32) -> Duration {
    poll_backoff_delay_capped(base, MAX_POLL_INTERVAL, empty_polls)
}

/// As `poll_backoff_delay`, growing only up to `max` (never below `base`).
pub(crate) fn poll_backoff_delay_capped(
    base: Duration,
    max: Duration,
    empty_polls: u32,
) -> Duration {
    let max = max.max(base);
    if empty_polls < FAST_EMPTY_POLLS {
        return base;
    }
    let doublings = (empty_polls - FAST_EMPTY_POLLS + 1).min(16);
    base.saturating_mul(1u32 << doublings).min(max)
}

/// Per-reader backoff state. Shared by reference, so the counter is atomic.
#[derive(Debug)]
pub(crate) struct PollBackoff {
    base: Duration,
    max: Duration,
    empty_polls: AtomicU32,
}

impl PollBackoff {
    pub(crate) const fn new(base: Duration) -> Self {
        Self::with_max(base, MAX_POLL_INTERVAL)
    }

    /// A backoff that grows only to `max`, for readers whose first byte after
    /// an idle stretch is latency sensitive.
    pub(crate) const fn with_max(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max,
            empty_polls: AtomicU32::new(0),
        }
    }

    /// Records one empty poll and returns how long to sleep before the next.
    pub(crate) fn next_delay(&self) -> Duration {
        let empty_polls = self
            .empty_polls
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .unwrap_or(u32::MAX);
        poll_backoff_delay_capped(self.base, self.max, empty_polls)
    }

    /// Data moved: return to the base interval.
    pub(crate) fn reset(&self) {
        self.empty_polls.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: Duration = Duration::from_millis(2);

    #[test]
    fn stays_at_base_interval_after_recent_activity() {
        for empty_polls in 0..FAST_EMPTY_POLLS {
            assert_eq!(poll_backoff_delay(BASE, empty_polls), BASE);
        }
    }

    #[test]
    fn grows_by_doubling_to_the_cap() {
        let schedule: Vec<_> = (FAST_EMPTY_POLLS..FAST_EMPTY_POLLS + 5)
            .map(|empty_polls| poll_backoff_delay(BASE, empty_polls))
            .collect();
        assert_eq!(
            schedule,
            [4, 8, 16, 16, 16].map(Duration::from_millis).to_vec()
        );
        assert_eq!(poll_backoff_delay(BASE, u32::MAX), MAX_POLL_INTERVAL);
        assert_eq!(
            poll_backoff_delay(Duration::from_millis(1), FAST_EMPTY_POLLS + 3),
            Duration::from_millis(16)
        );
    }

    #[test]
    fn base_above_the_cap_is_kept() {
        let base = Duration::from_millis(100);
        assert_eq!(poll_backoff_delay(base, FAST_EMPTY_POLLS + 10), base);
    }

    #[test]
    fn capped_backoff_stops_at_its_own_maximum() {
        let backoff = PollBackoff::with_max(BASE, Duration::from_millis(4));
        for _ in 0..FAST_EMPTY_POLLS {
            backoff.next_delay();
        }
        assert_eq!(backoff.next_delay(), Duration::from_millis(4));
        assert_eq!(backoff.next_delay(), Duration::from_millis(4));
    }

    #[test]
    fn reset_returns_to_the_base_interval() {
        let backoff = PollBackoff::new(BASE);
        for _ in 0..FAST_EMPTY_POLLS {
            assert_eq!(backoff.next_delay(), BASE);
        }
        assert_eq!(backoff.next_delay(), Duration::from_millis(4));
        assert_eq!(backoff.next_delay(), Duration::from_millis(8));
        backoff.reset();
        assert_eq!(backoff.next_delay(), BASE);
    }
}
