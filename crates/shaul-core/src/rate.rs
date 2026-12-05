//! Token-bucket style bandwidth limiting shared by transfer backends.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

enum RateSource {
    Fixed(u64),
    /// The rate is read on every reservation; zero disables the limit.
    Shared(Arc<AtomicU64>),
    /// The slower of a fixed limit and a shared per-task limit; a shared
    /// value of zero leaves only the fixed limit.
    MinWithShared(u64, Arc<AtomicU64>),
}

/// Serializes bandwidth reservations across all transfers sharing it.
pub struct RateLimiter {
    source: RateSource,
    next: Mutex<Instant>,
}

impl RateLimiter {
    /// Creates a limiter that allows `bytes_per_second`; zero is treated as 1.
    pub fn new(bytes_per_second: u64) -> Self {
        Self {
            source: RateSource::Fixed(bytes_per_second.max(1)),
            next: Mutex::new(Instant::now()),
        }
    }

    /// Creates a limiter whose rate is read from `rate` on every reservation.
    /// A value of zero disables the limit until the atomic changes again.
    pub fn shared(rate: Arc<AtomicU64>) -> Self {
        Self {
            source: RateSource::Shared(rate),
            next: Mutex::new(Instant::now()),
        }
    }

    /// Combines a fixed limit with a shared per-task limit, keeping the slower
    /// one. A shared value of zero leaves only the fixed limit.
    pub fn min_with_shared(fixed: u64, shared: Arc<AtomicU64>) -> Self {
        Self {
            source: RateSource::MinWithShared(fixed.max(1), shared),
            next: Mutex::new(Instant::now()),
        }
    }

    fn rate(&self) -> u64 {
        match &self.source {
            RateSource::Fixed(rate) => *rate,
            RateSource::Shared(rate) => rate.load(Ordering::SeqCst),
            RateSource::MinWithShared(fixed, shared) => {
                let shared = shared.load(Ordering::SeqCst);
                if shared == 0 {
                    *fixed
                } else {
                    (*fixed).min(shared)
                }
            }
        }
    }

    /// Reserves `bytes` and returns how long the caller should wait before
    /// consuming them. Reservations are serialized, so concurrent callers share
    /// one aggregate rate.
    pub fn reserve(&self, bytes: u64) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let rate = self.rate();
        if rate == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let mut next = self
            .next
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = (*next).max(now);
        let seconds = bytes as f64 / rate as f64;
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

    #[test]
    fn shared_limiter_reads_the_current_rate() {
        let rate = Arc::new(AtomicU64::new(0));
        let limiter = RateLimiter::shared(Arc::clone(&rate));
        assert_eq!(limiter.reserve(1_000_000), Duration::ZERO);
        rate.store(1_000_000, Ordering::SeqCst);
        assert_eq!(limiter.reserve(100_000), Duration::ZERO);
        assert!(limiter.reserve(100_000) >= Duration::from_millis(95));
        rate.store(0, Ordering::SeqCst);
        assert_eq!(limiter.reserve(1_000_000), Duration::ZERO);
    }

    #[test]
    fn combined_limiter_uses_the_slower_rate() {
        let task = Arc::new(AtomicU64::new(250_000));
        let limiter = RateLimiter::min_with_shared(1_000_000, task);
        assert_eq!(limiter.reserve(100_000), Duration::ZERO);
        let wait = limiter.reserve(100_000);
        assert!(
            wait >= Duration::from_millis(380) && wait <= Duration::from_millis(500),
            "unexpected wait: {wait:?}"
        );

        let unlimited = Arc::new(AtomicU64::new(0));
        let limiter = RateLimiter::min_with_shared(1_000_000, unlimited);
        assert_eq!(limiter.reserve(100_000), Duration::ZERO);
        let wait = limiter.reserve(100_000);
        assert!(
            wait >= Duration::from_millis(80) && wait <= Duration::from_millis(200),
            "unexpected wait: {wait:?}"
        );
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
