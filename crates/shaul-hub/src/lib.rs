//! Hugging Face and ModelScope link parsers and download backends.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Hub download backend.
pub mod backend;
mod cache;
/// Hugging Face and ModelScope API client.
pub mod client;
/// Hub backend configuration.
pub mod config;
/// Parsers for Hub repository and file links.
pub mod parser;
/// Hub protocol identifiers, resource metadata and provider types.
pub mod resource;

pub use backend::HubBackend;
pub use client::{HubClient, HubEntry, hf_token_available, modelscope_credentials_available};
pub use config::{HubConfig, HubConfigBuilder};
pub use parser::{HuggingFaceParser, ModelScopeParser};
pub use resource::{
    HUB_PROTOCOL, HubProvider, HubRepoType, META_PROVIDER, META_REPO, META_REPO_TYPE, META_REVISION,
};
