//! GCRA-style bandwidth limiting shared by transfer backends.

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
///
/// Every reservation advances one theoretical arrival time (GCRA's TAT).
/// Transfers that arrive early wait until their scheduled slot; the shared
/// schedule therefore enforces the aggregate rate across concurrent callers.
/// Constructors without a burst tolerate no early bytes, so each reservation
/// waits for the previous one to finish. [`RateLimiter::with_burst`] allows an
/// initial burst of `burst_bytes` before the sustained rate takes over.
pub struct RateLimiter {
    source: RateSource,
    burst: u64,
    next: Mutex<Instant>,
}

impl RateLimiter {
    /// Creates a limiter that allows `bytes_per_second`; zero is treated as 1.
    pub fn new(bytes_per_second: u64) -> Self {
        Self::fixed(bytes_per_second, 0)
    }

    /// Creates a limiter that also tolerates an initial burst of `burst_bytes`
    /// before pacing at `bytes_per_second`. A zero burst keeps the strict
    /// schedule of [`RateLimiter::new`].
    pub fn with_burst(bytes_per_second: u64, burst_bytes: u64) -> Self {
        Self::fixed(bytes_per_second, burst_bytes)
    }

    fn fixed(rate: u64, burst: u64) -> Self {
        Self {
            source: RateSource::Fixed(rate.max(1)),
            burst,
            next: Mutex::new(Instant::now()),
        }
    }

    /// Creates a limiter whose rate is read from `rate` on every reservation.
    /// A value of zero disables the limit until the atomic changes again.
    pub fn shared(rate: Arc<AtomicU64>) -> Self {
        Self {
            source: RateSource::Shared(rate),
            burst: 0,
            next: Mutex::new(Instant::now()),
        }
    }

    /// Combines a fixed limit with a shared per-task limit, keeping the slower
    /// one. A shared value of zero leaves only the fixed limit.
    pub fn min_with_shared(fixed: u64, shared: Arc<AtomicU64>) -> Self {
        Self {
            source: RateSource::MinWithShared(fixed.max(1), shared),
            burst: 0,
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
        *next = start.checked_add(interval(bytes, rate)).unwrap_or(start);
        let earliest = start.checked_sub(interval(self.burst, rate)).unwrap_or(now);
        earliest.saturating_duration_since(now)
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

/// Time needed to transmit `bytes` at `rate`.
fn interval(bytes: u64, rate: u64) -> Duration {
    let nanos = (u128::from(bytes) * 1_000_000_000 / u128::from(rate)).min(u128::from(u64::MAX));
    Duration::from_nanos(nanos as u64)
}

/// Global, per-host and per-task limiter layers applied to one transfer.
///
/// Reserving on every layer keeps each layer's aggregate accurate: two
/// transfers with independent task limiters still share the global and host
/// schedules. The wait is the longest layer wait, so the effective rate never
/// exceeds any layer.
#[derive(Clone, Default)]
pub struct RateLimiters {
    global: Option<Arc<RateLimiter>>,
    host: Option<Arc<RateLimiter>>,
    task: Option<Arc<RateLimiter>>,
}

impl RateLimiters {
    /// Builds the three layers; each `None` layer is unlimited.
    pub fn new(
        global: Option<Arc<RateLimiter>>,
        host: Option<Arc<RateLimiter>>,
        task: Option<Arc<RateLimiter>>,
    ) -> Self {
        Self { global, host, task }
    }

    /// Reserves `bytes` on every configured layer and returns the longest
    /// wait.
    pub fn reserve(&self, bytes: u64) -> Duration {
        let mut wait = Duration::ZERO;
        for limiter in [&self.global, &self.host, &self.task].into_iter().flatten() {
            wait = wait.max(limiter.reserve(bytes));
        }
        wait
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

    #[test]
    fn burst_tolerance_allows_an_initial_burst_before_pacing() {
        let limiter = RateLimiter::with_burst(1_000, 1_000);
        // GCRA grants the in-flight reservation plus one tolerance window.
        assert_eq!(limiter.reserve(500), Duration::ZERO);
        assert_eq!(limiter.reserve(500), Duration::ZERO);
        assert_eq!(limiter.reserve(500), Duration::ZERO);

        let wait = limiter.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "unexpected wait: {wait:?}"
        );
    }

    #[test]
    fn zero_burst_keeps_the_strict_schedule() {
        let limiter = RateLimiter::with_burst(1_000, 0);
        assert_eq!(limiter.reserve(500), Duration::ZERO);

        let wait = limiter.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "unexpected wait: {wait:?}"
        );
    }

    #[test]
    fn shared_global_layer_aggregates_across_transfers() {
        let global = Arc::new(RateLimiter::new(1_000));
        let first = RateLimiters::new(
            Some(Arc::clone(&global)),
            None,
            Some(Arc::new(RateLimiter::new(10_000))),
        );
        let second = RateLimiters::new(
            Some(Arc::clone(&global)),
            None,
            Some(Arc::new(RateLimiter::new(10_000))),
        );

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "the shared layer must delay the second transfer: {wait:?}"
        );
    }

    #[test]
    fn empty_layers_do_not_limit() {
        let limiters = RateLimiters::default();
        assert_eq!(limiters.reserve(u64::MAX), Duration::ZERO);
    }
}
