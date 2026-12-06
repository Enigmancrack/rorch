//! Deadline arithmetic that survives absurd timeouts from config or environment.
//!
//! `Instant + Duration` panics on overflow, and timeouts come from user config
//! (`workers.timeout`, `ORCH_*` variables, mcpfs wait). Every deadline therefore
//! goes through these helpers: the duration is clamped into a sane horizon and
//! the addition is checked.

use std::time::Duration;

/// Longest deadline we schedule. Anything larger is clamped, which keeps the
/// run alive instead of aborting it with an arithmetic panic.
pub const MAX_HORIZON: Duration = Duration::from_secs(365 * 24 * 60 * 60);

fn clamp(timeout: Duration) -> Duration {
    timeout.min(MAX_HORIZON)
}

/// `std::time::Instant` deadline `timeout` from now, clamped and overflow-safe.
pub fn std_at(timeout: Duration) -> std::time::Instant {
    let now = std::time::Instant::now();
    now.checked_add(clamp(timeout)).unwrap_or(now + MAX_HORIZON)
}

/// `tokio::time::Instant` deadline `timeout` from now, clamped and overflow-safe.
pub fn tokio_at(timeout: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(clamp(timeout)).unwrap_or(now + MAX_HORIZON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absurd_timeouts_do_not_panic() {
        let huge = Duration::from_secs(u64::MAX / 2);
        let std_deadline = std_at(huge);
        assert!(std_deadline > std::time::Instant::now());
        let tokio_deadline = tokio_at(huge);
        assert!(tokio_deadline > tokio::time::Instant::now());
    }

    #[test]
    fn zero_timeout_is_now() {
        assert!(std_at(Duration::ZERO) <= std::time::Instant::now());
        assert!(tokio_at(Duration::ZERO) <= tokio::time::Instant::now());
    }
}
