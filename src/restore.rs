//! Restore retry: when a failed restore is tried again, and when it is given up.
//!
//! The engine restores every control together, then reports whether any original
//! is still owed. This policy schedules the next attempt on the engine's wall clock
//! and decides when to stop polling for a device that never recovers.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    time::{Duration, SystemTime},
};

use anyhow::{Result, anyhow};

pub(crate) const RESTORE_RETRY: Duration = Duration::from_secs(5);
/// About two minutes of retries, enough for displays and audio to return after wake.
pub(crate) const RESTORE_ATTEMPTS: u32 = 24;

/// Runs one device's `restore`, turning a panic into a failure to retry. Otherwise it
/// would cost the other device its restore too.
pub(crate) fn panic_to_error(restore: impl FnOnce() -> Result<()>) -> Result<()> {
    catch_unwind(AssertUnwindSafe(restore)).unwrap_or_else(|_| Err(anyhow!("internal error")))
}

#[derive(Debug, Default)]
pub(crate) struct RestoreRetry {
    due: Option<SystemTime>,
    failures: u32,
}

impl RestoreRetry {
    /// Whether a retry is waiting, so the engine must keep watching the clock.
    pub(crate) fn scheduled(&self) -> bool {
        self.due.is_some()
    }

    pub(crate) fn is_due(&self, now: SystemTime) -> bool {
        self.due.is_some_and(|due| now >= due)
    }

    /// Records a restore attempt that left some original `pending`, and schedules
    /// the next one. Returns true once the attempts run out: the caller then
    /// abandons every pending restore, so later fades capture the devices again.
    #[must_use]
    pub(crate) fn record(&mut self, pending: bool, now: SystemTime) -> bool {
        if !pending {
            self.clear();
            return false;
        }
        self.failures += 1;
        if self.failures >= RESTORE_ATTEMPTS {
            log::warn!("giving up restoring levels after {RESTORE_ATTEMPTS} attempts");
            self.clear();
            return true;
        }
        self.due = Some(now + RESTORE_RETRY);
        false
    }

    /// Resets the retry deadline and attempt count. When to call it is the engine's decision.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    #[test]
    fn a_pending_restore_is_due_after_the_retry_interval() {
        let mut retry = RestoreRetry::default();
        assert!(!retry.scheduled());
        assert!(!retry.record(true, epoch()));
        assert!(retry.scheduled());
        assert!(!retry.is_due(epoch() + RESTORE_RETRY - Duration::from_millis(1)));
        assert!(retry.is_due(epoch() + RESTORE_RETRY));
    }

    #[test]
    fn a_finished_restore_stops_retrying_and_resets_the_count() {
        let mut retry = RestoreRetry::default();
        for _ in 1..RESTORE_ATTEMPTS {
            assert!(!retry.record(true, epoch()));
        }
        assert!(!retry.record(false, epoch()));
        assert!(!retry.scheduled());
        // A fresh count: a single failure does not give up.
        assert!(!retry.record(true, epoch()));
        assert!(retry.scheduled());
    }

    #[test]
    fn gives_up_after_bounded_attempts_and_stops_polling() {
        let mut retry = RestoreRetry::default();
        let mut now = epoch();
        for _ in 1..RESTORE_ATTEMPTS {
            assert!(!retry.record(true, now));
            now += RESTORE_RETRY;
            assert!(retry.is_due(now));
        }
        assert!(retry.record(true, now));
        assert!(!retry.scheduled());
        assert!(!retry.is_due(now + RESTORE_RETRY));
        // The count starts over for the next restore.
        assert!(!retry.record(true, now));
    }

    #[test]
    fn clearing_forgets_the_scheduled_retry_and_the_count() {
        let mut retry = RestoreRetry::default();
        for _ in 1..RESTORE_ATTEMPTS {
            assert!(!retry.record(true, epoch()));
        }
        retry.clear();
        assert!(!retry.scheduled());
        assert!(!retry.record(true, epoch()));
    }
}
