//! Hub backend configuration.

use std::path::PathBuf;

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use shaul_core::{Error, Result, shaul_home};

/// Hugging Face and ModelScope cache and endpoint settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct HubConfig {
    /// Populate a provider cache while downloading. HF uses the Python
    /// compatible `models--org--repo` layout.
    pub use_cache: bool,
    /// Override for the Hugging Face cache root.
    pub hf_cache: Option<PathBuf>,
    /// Override for the ModelScope cache root.
    pub modelscope_cache: Option<PathBuf>,
    /// Override for the Hugging Face endpoint; defaults to the public site.
    pub hf_endpoint: Option<String>,
    /// Override for the ModelScope endpoint; defaults to the public site.
    pub modelscope_endpoint: Option<String>,
    /// Whether Hugging Face Xet transfers are allowed. `None` keeps the
    /// default (enabled when the `xet` feature is built in).
    pub xet: Option<bool>,
}

impl HubConfig {
    /// Starts a builder with the Hub default configuration.
    pub fn builder() -> HubConfigBuilder {
        HubConfigBuilder {
            config: HubConfig::default(),
        }
    }

    /// Resolved Hugging Face cache root: configured override or
    /// `~/.cache/huggingface/hub`.
    pub fn hf_cache_dir(&self) -> Result<PathBuf> {
        if let Some(dir) = &self.hf_cache {
            return Ok(dir.clone());
        }
        let base = BaseDirs::new()
            .ok_or_else(|| Error::Config("cannot determine home directory".to_string()))?;
        Ok(base
            .home_dir()
            .join(".cache")
            .join("huggingface")
            .join("hub"))
    }

    /// Resolved ModelScope cache root: configured override or
    /// `~/.shaul/cache/modelscope`.
    pub fn modelscope_cache_dir(&self) -> Result<PathBuf> {
        if let Some(dir) = &self.modelscope_cache {
            return Ok(dir.clone());
        }
        Ok(shaul_home()?.join("cache").join("modelscope"))
    }

    /// Configured Hugging Face endpoint or the public default.
    pub fn hf_endpoint(&self) -> String {
        self.hf_endpoint
            .clone()
            .unwrap_or_else(|| "https://huggingface.co".to_string())
    }

    /// Configured ModelScope endpoint or the public default.
    pub fn modelscope_endpoint(&self) -> String {
        self.modelscope_endpoint
            .clone()
            .unwrap_or_else(|| "https://modelscope.cn".to_string())
    }

    /// Whether Xet transfers are enabled.
    pub fn xet_enabled(&self) -> bool {
        self.xet.unwrap_or(true)
    }
}

/// Builds a [`HubConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct HubConfigBuilder {
    config: HubConfig,
}

impl HubConfigBuilder {
    /// Enables or disables populating the provider cache.
    pub fn use_cache(mut self, use_cache: bool) -> Self {
        self.config.use_cache = use_cache;
        self
    }

    /// Sets the Hugging Face cache root.
    pub fn hf_cache(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.hf_cache = Some(dir.into());
        self
    }

    /// Sets the ModelScope cache root.
    pub fn modelscope_cache(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.modelscope_cache = Some(dir.into());
        self
    }

    /// Sets the Hugging Face endpoint.
    pub fn hf_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.config.hf_endpoint = Some(endpoint.into());
        self
    }

    /// Sets the ModelScope endpoint.
    pub fn modelscope_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.config.modelscope_endpoint = Some(endpoint.into());
        self
    }

    /// Enables or disables Xet transfers.
    pub fn xet(mut self, enabled: bool) -> Self {
        self.config.xet = Some(enabled);
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> HubConfig {
        self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_starts_from_defaults_and_sets_fields() {
        assert_eq!(HubConfig::builder().build(), HubConfig::default());

        let config = HubConfig::builder()
            .use_cache(true)
            .hf_cache("/tmp/hf")
            .modelscope_cache("/tmp/ms")
            .hf_endpoint("https://hf.example")
            .modelscope_endpoint("https://ms.example")
            .xet(false)
            .build();
        assert!(config.use_cache);
        assert_eq!(
            config.hf_cache.as_deref(),
            Some(std::path::Path::new("/tmp/hf"))
        );
        assert_eq!(
            config.modelscope_cache.as_deref(),
            Some(std::path::Path::new("/tmp/ms"))
        );
        assert_eq!(config.hf_endpoint(), "https://hf.example");
        assert_eq!(config.modelscope_endpoint(), "https://ms.example");
        assert!(!config.xet_enabled());
    }

    #[test]
    fn default_endpoints_and_cache_dirs_are_resolved() {
        let config = HubConfig::default();
        assert_eq!(config.hf_endpoint(), "https://huggingface.co");
        assert_eq!(config.modelscope_endpoint(), "https://modelscope.cn");
        assert!(config.xet_enabled());
        assert!(config.hf_cache_dir().unwrap().ends_with("huggingface/hub"));
        assert!(
            config
                .modelscope_cache_dir()
                .unwrap()
                .ends_with("modelscope")
        );
    }
}
