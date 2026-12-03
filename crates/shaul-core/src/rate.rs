//! Token-bucket style bandwidth limiting shared by transfer backends.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

/// Serializes bandwidth reservations across all transfers sharing it.
pub struct RateLimiter {
    bytes_per_second: u64,
    next: Mutex<Instant>,
}

impl RateLimiter {
    /// Creates a limiter that allows `bytes_per_second`; zero is treated as 1.
    pub fn new(bytes_per_second: u64) -> Self {
        Self {
            bytes_per_second: bytes_per_second.max(1),
            next: Mutex::new(Instant::now()),
        }
    }

    /// Reserves `bytes` and returns how long the caller should wait before
    /// consuming them. Reservations are serialized, so concurrent callers share
    /// one aggregate rate.
    pub fn reserve(&self, bytes: u64) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let mut next = self
            .next
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = (*next).max(now);
        let seconds = bytes as f64 / self.bytes_per_second as f64;
        let nanos = (seconds * 1_000_000_000.0).min(u64::MAX as f64) as u64;
        let duration = Duration::from_nanos(nanos);
        *next = start.checked_add(duration).unwrap_or(start);
        start.saturating_duration_since(now)
    }

    /// Reserves `bytes` and sleeps as needed, aborting on cancellation.
    pub async fn throttle(&self, bytes: u64, cancel: &CancellationToken) -> Result<()> {
        let wait = self.reserve(bytes);
        if wait.is_zero() {
            return Ok(());
        }
        tokio::select! {
            _ = cancel.cancelled() => Err(Error::Cancelled),
            _ = tokio::time::sleep(wait) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_share_one_virtual_schedule() {
        let limiter = RateLimiter::new(1_000_000);
        assert_eq!(limiter.reserve(100_000), Duration::ZERO);

        let wait = limiter.reserve(100_000);
        assert!(
            wait >= Duration::from_millis(95) && wait <= Duration::from_millis(105),
            "unexpected wait: {wait:?}"
        );
    }

    #[test]
    fn zero_byte_reservations_do_not_consume_budget() {
        let limiter = RateLimiter::new(1);
        assert_eq!(limiter.reserve(0), Duration::ZERO);
        assert_eq!(limiter.reserve(0), Duration::ZERO);
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_reservation() {
        let limiter = RateLimiter::new(1);
        let cancel = CancellationToken::new();
        assert!(limiter.throttle(1, &cancel).await.is_ok());

        cancel.cancel();
        assert!(matches!(
            limiter.throttle(1, &cancel).await,
            Err(Error::Cancelled)
        ));
    }
}
