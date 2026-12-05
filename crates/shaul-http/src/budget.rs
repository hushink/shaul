use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shaul_core::{Error, Result};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

const OUTCOME_NONE: u8 = 0;
const OUTCOME_SUCCESS: u8 = 1;
const OUTCOME_FAILURE: u8 = 2;

/// Adaptive limits for an active-request budget.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    cooldown_base: Duration,
    cooldown_max: Duration,
    max_hosts: usize,
    idle_ttl: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            cooldown_base: Duration::from_secs(1),
            cooldown_max: Duration::from_secs(30),
            max_hosts: 256,
            idle_ttl: Duration::from_secs(10 * 60),
        }
    }
}

/// Shared active-request budget for the HTTP file-transfer paths.
///
/// The global cap stays static. Each host starts at the configured per-host
/// cap and backs off after a retryable failure; after an exponential cooldown
/// every success raises the host limit by one again.
pub(crate) struct ConnectionBudget {
    inner: Arc<BudgetInner>,
    global: Arc<Semaphore>,
}

struct BudgetInner {
    per_host_max: usize,
    policy: Policy,
    hosts: Mutex<HashMap<String, HostState>>,
    wake: Notify,
}

struct HostState {
    limit: usize,
    active: usize,
    failures: u32,
    cooldown_until: Instant,
    last_used: Instant,
}

impl HostState {
    fn new(limit: usize) -> Self {
        let now = Instant::now();
        Self {
            limit,
            active: 0,
            failures: 0,
            cooldown_until: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            last_used: now,
        }
    }
}

impl ConnectionBudget {
    pub(crate) fn new(global: usize, per_host: usize) -> Self {
        Self::with_policy(global, per_host, Policy::default())
    }

    pub(crate) fn with_policy(global: usize, per_host: usize, policy: Policy) -> Self {
        Self {
            inner: Arc::new(BudgetInner {
                per_host_max: per_host.max(1),
                policy,
                hosts: Mutex::new(HashMap::new()),
                wake: Notify::new(),
            }),
            global: Arc::new(Semaphore::new(global.max(1))),
        }
    }

    /// Acquires one host permit and one global permit. The host is acquired
    /// first so a busy host cannot consume the global budget while waiting for
    /// its own per-host slot.
    pub(crate) async fn acquire(
        &self,
        host: &str,
        cancel: &CancellationToken,
    ) -> Result<ConnectionPermit> {
        loop {
            let notified = self.inner.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.reserve(host) {
                let global = tokio::select! {
                    _ = cancel.cancelled() => {
                        self.inner.release(host);
                        return Err(Error::Cancelled);
                    }
                    permit = Arc::clone(&self.global).acquire_owned() => permit,
                };
                return match global {
                    Ok(global) => Ok(ConnectionPermit {
                        inner: Arc::clone(&self.inner),
                        host: host.to_string(),
                        _global: global,
                        outcome: AtomicU8::new(OUTCOME_NONE),
                    }),
                    Err(_) => {
                        self.inner.release(host);
                        Err(Error::Other("global connection budget closed".to_string()))
                    }
                };
            }
            tokio::select! {
                _ = notified.as_mut() => {}
                _ = cancel.cancelled() => return Err(Error::Cancelled),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn tracked_hosts(&self) -> usize {
        self.inner
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn host_active(&self, host: &str) -> usize {
        self.inner
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(host)
            .map(|state| state.active)
            .unwrap_or(0)
    }
}

impl BudgetInner {
    fn reserve(&self, host: &str) -> bool {
        let mut hosts = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.prune(&mut hosts);
        let state = hosts
            .entry(host.to_string())
            .or_insert_with(|| HostState::new(self.per_host_max));
        state.last_used = Instant::now();
        if state.active < state.limit {
            state.active += 1;
            true
        } else {
            false
        }
    }

    fn release(&self, host: &str) {
        {
            let mut hosts = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = hosts.get_mut(host) {
                state.active = state.active.saturating_sub(1);
            }
        }
        self.wake.notify_waiters();
    }

    fn record_success(&self, host: &str) {
        let now = Instant::now();
        let changed = {
            let mut hosts = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match hosts.get_mut(host) {
                Some(state) if state.limit < self.per_host_max && now >= state.cooldown_until => {
                    state.limit += 1;
                    state.failures = 0;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.wake.notify_waiters();
        }
    }

    fn record_failure(&self, host: &str) {
        let now = Instant::now();
        let changed = {
            let mut hosts = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match hosts.get_mut(host) {
                Some(state) if now >= state.cooldown_until => {
                    state.limit = (state.limit / 2).max(1);
                    state.failures = state.failures.saturating_add(1).min(16);
                    let shift = state.failures.saturating_sub(1).min(5);
                    let cooldown = self
                        .policy
                        .cooldown_base
                        .saturating_mul(1_u32 << shift)
                        .min(self.policy.cooldown_max);
                    state.cooldown_until = now + cooldown;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.wake.notify_waiters();
        }
    }

    fn prune(&self, hosts: &mut HashMap<String, HostState>) {
        if hosts.len() < self.policy.max_hosts {
            return;
        }
        let now = Instant::now();
        hosts.retain(|_, state| {
            state.active > 0 || now.duration_since(state.last_used) < self.policy.idle_ttl
        });
    }
}

/// Holds active-request permits until the response body is done.
pub(crate) struct ConnectionPermit {
    inner: Arc<BudgetInner>,
    host: String,
    _global: OwnedSemaphorePermit,
    outcome: AtomicU8,
}

impl ConnectionPermit {
    /// Reports a fully successful request to the host limiter.
    pub(crate) fn succeeded(&self) {
        if self
            .outcome
            .compare_exchange(
                OUTCOME_NONE,
                OUTCOME_SUCCESS,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            self.inner.record_success(&self.host);
        }
    }

    /// Reports a retryable failure (status, timeout or body error) to the host
    /// limiter.
    pub(crate) fn failed(&self) {
        if self
            .outcome
            .compare_exchange(
                OUTCOME_NONE,
                OUTCOME_FAILURE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            self.inner.record_failure(&self.host);
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.inner.release(&self.host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn enforces_the_global_budget() {
        let budget = ConnectionBudget::new(2, 10);
        let cancel = CancellationToken::new();
        let _first = budget.acquire("a", &cancel).await.unwrap();
        let _second = budget.acquire("a", &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "a third request exceeded the global budget"
        );
    }

    #[tokio::test]
    async fn enforces_the_per_host_budget() {
        let budget = ConnectionBudget::new(10, 1);
        let cancel = CancellationToken::new();
        let _first = budget.acquire("a", &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "a second request to the same host exceeded the per-host budget"
        );
        let _other_host = budget.acquire("b", &cancel).await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_acquisition() {
        let budget = ConnectionBudget::new(1, 1);
        let cancel = CancellationToken::new();
        let _first = budget.acquire("a", &cancel).await.unwrap();
        cancel.cancel();
        assert!(matches!(
            budget.acquire("a", &cancel).await,
            Err(Error::Cancelled)
        ));
    }

    fn fast_policy() -> Policy {
        Policy {
            cooldown_base: Duration::from_millis(40),
            cooldown_max: Duration::from_millis(40),
            max_hosts: 64,
            idle_ttl: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn failures_halve_the_per_host_limit() {
        let budget = ConnectionBudget::with_policy(64, 4, fast_policy());
        let cancel = CancellationToken::new();
        let first = budget.acquire("a", &cancel).await.unwrap();
        let second = budget.acquire("a", &cancel).await.unwrap();
        let third = budget.acquire("a", &cancel).await.unwrap();
        let fourth = budget.acquire("a", &cancel).await.unwrap();
        first.failed();
        drop(first);
        drop(second);
        drop(third);
        let replacement = budget.acquire("a", &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "the halved limit must reject another request"
        );
        drop(fourth);
        drop(replacement);
    }

    #[tokio::test]
    async fn failures_inside_the_cooldown_do_not_halve_again() {
        let budget = ConnectionBudget::with_policy(64, 8, fast_policy());
        let cancel = CancellationToken::new();
        let mut permits = Vec::new();
        for _ in 0..8 {
            permits.push(budget.acquire("a", &cancel).await.unwrap());
        }
        permits[0].failed();
        permits[1].failed();
        for _ in 0..4 {
            drop(permits.remove(0));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "four active requests must fill the halved limit"
        );
        drop(permits.remove(0));
        let _replacement =
            tokio::time::timeout(Duration::from_millis(100), budget.acquire("a", &cancel))
                .await
                .expect("a second failure inside the cooldown must not halve again")
                .unwrap();
    }

    #[tokio::test]
    async fn successes_after_the_cooldown_raise_the_limit_one_step() {
        let budget = ConnectionBudget::with_policy(64, 4, fast_policy());
        let cancel = CancellationToken::new();
        let first = budget.acquire("a", &cancel).await.unwrap();
        let second = budget.acquire("a", &cancel).await.unwrap();
        let third = budget.acquire("a", &cancel).await.unwrap();
        let fourth = budget.acquire("a", &cancel).await.unwrap();
        first.failed();
        drop(first);
        drop(second);
        drop(third);
        drop(fourth);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let a = budget.acquire("a", &cancel).await.unwrap();
        a.succeeded();
        a.failed();
        let b = tokio::time::timeout(Duration::from_millis(100), budget.acquire("a", &cancel))
            .await
            .expect("the raised limit must allow another request")
            .unwrap();
        let c = budget.acquire("a", &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "a permit records only its first outcome"
        );
        drop(a);
        drop(b);
        drop(c);
    }

    #[tokio::test]
    async fn host_limits_are_learned_per_host() {
        let budget = ConnectionBudget::with_policy(64, 2, fast_policy());
        let cancel = CancellationToken::new();
        let a1 = budget.acquire("a", &cancel).await.unwrap();
        a1.failed();
        drop(a1);
        let b1 = budget.acquire("b", &cancel).await.unwrap();
        let b2 = budget.acquire("b", &cancel).await.unwrap();
        let a2 = budget.acquire("a", &cancel).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.acquire("a", &cancel))
                .await
                .is_err(),
            "host a must keep its reduced limit"
        );
        drop(a2);
        drop(b1);
        drop(b2);
    }

    #[tokio::test]
    async fn cancellation_releases_a_reserved_host_slot() {
        let budget = Arc::new(ConnectionBudget::with_policy(1, 2, fast_policy()));
        let cancel = CancellationToken::new();
        let first = budget.acquire("a", &cancel).await.unwrap();
        let waiter_cancel = CancellationToken::new();
        let waiter = {
            let budget = Arc::clone(&budget);
            let cancel = waiter_cancel.clone();
            tokio::spawn(async move { budget.acquire("a", &cancel).await })
        };
        for _ in 0..100 {
            if budget.host_active("a") == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            budget.host_active("a"),
            2,
            "the waiter must reserve a host slot before blocking on the global budget"
        );
        waiter_cancel.cancel();
        assert!(matches!(waiter.await.unwrap(), Err(Error::Cancelled)));
        assert_eq!(
            budget.host_active("a"),
            1,
            "the cancelled waiter must release its host slot"
        );
        drop(first);
        assert_eq!(budget.host_active("a"), 0);
    }

    #[tokio::test]
    async fn idle_host_state_is_pruned() {
        let mut policy = fast_policy();
        policy.max_hosts = 2;
        policy.idle_ttl = Duration::ZERO;
        let budget = ConnectionBudget::with_policy(8, 2, policy);
        let cancel = CancellationToken::new();
        for host in ["a", "b", "c"] {
            let permit = budget.acquire(host, &cancel).await.unwrap();
            drop(permit);
        }
        assert!(budget.tracked_hosts() <= 2);
    }
}
