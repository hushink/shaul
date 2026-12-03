use std::sync::Arc;
use std::time::Duration;

pub(crate) use shaul_core::rate::RateLimiter;
use shaul_core::{Error, Result};
use tokio_util::sync::CancellationToken;

/// Global, per-host and per-task limiters applied to one transfer.
#[derive(Clone, Default)]
pub(crate) struct RateLimiters {
    global: Option<Arc<RateLimiter>>,
    host: Option<Arc<RateLimiter>>,
    task: Option<Arc<RateLimiter>>,
}

impl RateLimiters {
    pub(crate) fn new(
        global: Option<Arc<RateLimiter>>,
        host: Option<Arc<RateLimiter>>,
        task: Option<Arc<RateLimiter>>,
    ) -> Self {
        Self { global, host, task }
    }

    /// Reserves `bytes` on every configured limiter and returns the longest
    /// wait. The effective rate is therefore the lower of the limits.
    pub(crate) fn reserve(&self, bytes: u64) -> Duration {
        let mut wait = Duration::ZERO;
        for limiter in [&self.global, &self.host, &self.task].into_iter().flatten() {
            wait = wait.max(limiter.reserve(bytes));
        }
        wait
    }

    pub(crate) async fn throttle(&self, bytes: u64, cancel: &CancellationToken) -> Result<()> {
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
    fn the_slowest_limiter_wins() {
        let global = Arc::new(RateLimiter::new(1_000));
        let task = Arc::new(RateLimiter::new(2_000));
        let limiters = RateLimiters::new(Some(global), None, Some(task));
        assert_eq!(limiters.reserve(100), Duration::ZERO);

        let wait = limiters.reserve(100);
        assert!(
            wait >= Duration::from_millis(95) && wait <= Duration::from_millis(105),
            "unexpected wait: {wait:?}"
        );
    }

    #[test]
    fn host_limiter_is_aggregated_with_the_others() {
        let host = Arc::new(RateLimiter::new(1_000));
        let limiters = RateLimiters::new(None, Some(host), None);
        assert_eq!(limiters.reserve(100), Duration::ZERO);
        let wait = limiters.reserve(100);
        assert!(
            wait >= Duration::from_millis(95) && wait <= Duration::from_millis(105),
            "unexpected wait: {wait:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_reservation() {
        let limiters = RateLimiters::new(Some(Arc::new(RateLimiter::new(1))), None, None);
        let cancel = CancellationToken::new();
        assert!(limiters.throttle(1, &cancel).await.is_ok());

        cancel.cancel();
        assert!(matches!(
            limiters.throttle(1, &cancel).await,
            Err(Error::Cancelled)
        ));
    }
}
