//! Live configuration shared by the default router and engine.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use shaul_core::{ConfigCell, CoreConfig};

#[cfg(feature = "bt")]
use crate::BtConfig;
use crate::Config;
#[cfg(feature = "ed2k")]
use crate::Ed2kConfig;
use crate::HubConfig;

/// Cloneable handles to the configuration sections used by the default
/// backend assembly.
///
/// Backends read their section from these cells on each operation. Updates are
/// applied atomically with one generation so a reader cannot mix a new core
/// configuration with an old provider configuration.
pub struct RuntimeConfig {
    core: ConfigCell<CoreConfig>,
    hub: ConfigCell<HubConfig>,
    #[cfg(feature = "bt")]
    bt: ConfigCell<BtConfig>,
    #[cfg(feature = "ed2k")]
    ed2k: ConfigCell<Ed2kConfig>,
    config: RwLock<Arc<Config>>,
    generation: AtomicU64,
    apply_lock: Mutex<()>,
}

impl RuntimeConfig {
    /// Creates cells holding `config` at generation 0.
    pub fn new(config: Config) -> Self {
        Self {
            core: ConfigCell::new(config.core.clone()),
            hub: ConfigCell::new(config.hub.clone()),
            #[cfg(feature = "bt")]
            bt: ConfigCell::new(config.bt.clone()),
            #[cfg(feature = "ed2k")]
            ed2k: ConfigCell::new(config.ed2k.clone()),
            config: RwLock::new(Arc::new(config)),
            generation: AtomicU64::new(0),
            apply_lock: Mutex::new(()),
        }
    }

    /// Replaces every section that changed with one new generation and
    /// returns the runtime generation.
    ///
    /// Unchanged sections keep their previous generation, so their backends do
    /// not rebuild internal clients or sessions for an unrelated change.
    pub fn apply(&self, config: Config) -> u64 {
        let _guard = self
            .apply_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if self.core.load().value != config.core {
            self.core.store(generation, config.core.clone());
        }
        if self.hub.load().value != config.hub {
            self.hub.store(generation, config.hub.clone());
        }
        #[cfg(feature = "bt")]
        if self.bt.load().value != config.bt {
            self.bt.store(generation, config.bt.clone());
        }
        #[cfg(feature = "ed2k")]
        if self.ed2k.load().value != config.ed2k {
            self.ed2k.store(generation, config.ed2k.clone());
        }
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(config);
        generation
    }

    /// Returns a copy of the configuration currently in effect.
    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .clone()
    }

    /// Current configuration generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Shared core configuration cell.
    pub fn core(&self) -> &ConfigCell<CoreConfig> {
        &self.core
    }

    /// Shared Hub configuration cell.
    pub fn hub(&self) -> &ConfigCell<HubConfig> {
        &self.hub
    }

    /// Shared BitTorrent configuration cell.
    #[cfg(feature = "bt")]
    pub fn bt(&self) -> &ConfigCell<BtConfig> {
        &self.bt
    }

    /// Shared ED2K configuration cell.
    #[cfg(feature = "ed2k")]
    pub fn ed2k(&self) -> &ConfigCell<Ed2kConfig> {
        &self.ed2k
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_only_bumps_changed_sections() {
        let config = Config::default();
        let cells = RuntimeConfig::new(config.clone());
        let mut updated = config.clone();
        updated.network.timeout_secs += 1;

        let generation = cells.apply(updated);

        assert_eq!(generation, 1);
        assert_eq!(cells.core().generation(), 1);
        assert_eq!(cells.hub().generation(), 0);
        #[cfg(feature = "ed2k")]
        assert_eq!(cells.ed2k().generation(), 0);
    }
}
