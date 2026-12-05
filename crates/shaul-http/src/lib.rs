//! Direct-link HTTP backend for shaul.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Segmented direct-link download backend.
pub mod backend;
mod budget;
/// Shared HTTP client helpers for protocol metadata clients.
pub mod client;
mod digest;
mod filename;
/// Parser for direct HTTP/HTTPS links.
pub mod parser;
mod rate;
/// Shared checkpoint and concatenation helpers for segment-based backends.
pub mod segment;
mod work;

pub use backend::HttpBackend;
pub use parser::DirectLinkParser;

use shaul_core::{CoreConfig, Error, ParserRegistry, Result, Router, backend_arc, parser_arc};

/// Applies `network.ca_certificate` to a reqwest client builder. The file may
/// contain one or more PEM-encoded root certificates.
pub fn configure_tls(
    builder: reqwest::ClientBuilder,
    config: &CoreConfig,
) -> Result<reqwest::ClientBuilder> {
    let Some(path) = &config.network.ca_certificate else {
        return Ok(builder);
    };
    let pem = std::fs::read(path).map_err(|error| {
        Error::Config(format!(
            "could not read CA certificate {}: {error}",
            path.display()
        ))
    })?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|error| {
        Error::Config(format!(
            "invalid CA certificate {}: {error}",
            path.display()
        ))
    })?;
    Ok(certs
        .into_iter()
        .fold(builder, |builder, cert| builder.add_root_certificate(cert)))
}

/// Build a router containing only the default direct-link HTTP stack.
pub fn default_router(config: &CoreConfig) -> Result<Router> {
    let parser = ParserRegistry::new().with(parser_arc(DirectLinkParser));
    let backend = backend_arc(HttpBackend::new(config)?);
    Ok(Router::new(parser, vec![backend]))
}
