//! Thread-safe runtime configuration cells shared by the engine and backends.

use std::sync::{Arc, RwLock};

/// An immutable configuration value stamped with the generation that produced
/// it.
#[derive(Clone, Debug)]
pub struct ConfigSnapshot<T> {
    /// Monotonic generation of the runtime configuration.
    pub generation: u64,
    /// Configuration value at that generation.
    pub value: T,
}

/// A cloneable handle to the current configuration snapshot.
///
/// Clones share the same cell. Readers only clone an [`Arc`], so backends can
/// load the current configuration on every task without copying the value.
pub struct ConfigCell<T> {
    inner: Arc<RwLock<Arc<ConfigSnapshot<T>>>>,
}

impl<T> Clone for ConfigCell<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> std::fmt::Debug for ConfigCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigCell")
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl<T> ConfigCell<T> {
    /// Creates a cell holding `value` at generation 0.
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Arc::new(ConfigSnapshot {
                generation: 0,
                value,
            }))),
        }
    }

    /// Returns the current snapshot.
    pub fn load(&self) -> Arc<ConfigSnapshot<T>> {
        Arc::clone(
            &self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// Stores `value` at `generation`.
    ///
    /// Older generations are ignored so a stale writer cannot roll back a
    /// newer configuration.
    pub fn store(&self, generation: u64, value: T) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if generation < guard.generation {
            return;
        }
        *guard = Arc::new(ConfigSnapshot { generation, value });
    }

    /// Current generation.
    pub fn generation(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_same_snapshot() {
        let cell = ConfigCell::new(1_u32);
        let clone = cell.clone();
        clone.store(3, 7);
        assert_eq!(cell.load().value, 7);
        assert_eq!(cell.generation(), 3);
    }

    #[test]
    fn stale_generations_are_ignored() {
        let cell = ConfigCell::new(1_u32);
        cell.store(5, 5);
        cell.store(4, 4);
        assert_eq!(cell.load().value, 5);
        assert_eq!(cell.generation(), 5);
    }
}
