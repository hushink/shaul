//! Shared HTTP client helpers for protocol-specific metadata clients.

use base64::Engine;
use http::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use shaul_core::{Auth, CoreConfig, Error, ProxySetting, RequestOptions, Result, expand_env};
use url::Url;

/// Builds request headers from configured headers and authentication. Caller
/// reserved headers are skipped.
pub fn build_headers(request: &RequestOptions) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for header in &request.headers {
        if !is_reserved(&header.name) {
            insert_header(&mut headers, &header.name, &expand_env(&header.value)?)?;
        }
    }
    if !headers.contains_key(AUTHORIZATION) {
        match &request.auth {
            Some(Auth::Bearer { token }) => {
                insert_header(
                    &mut headers,
                    "authorization",
                    &format!("Bearer {}", expand_env(token)?),
                )?;
            }
            Some(Auth::Basic { username, password }) => {
                let encoded = base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    expand_env(username)?,
                    expand_env(password)?
                ));
                insert_header(&mut headers, "authorization", &format!("Basic {encoded}"))?;
            }
            Some(Auth::Header(header)) => {
                insert_header(&mut headers, &header.name, &expand_env(&header.value)?)?;
            }
            None => {}
        }
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| Error::Config(format!("invalid header name: {name}")))?;
    let value = HeaderValue::from_str(value)
        .map_err(|_| Error::Config(format!("invalid value for header: {name}")))?;
    headers.insert(name, value);
    Ok(())
}

fn is_reserved(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "range"
            | "if-range"
            | "host"
            | "content-length"
            | "accept-encoding"
            | "connection"
            | "transfer-encoding"
    )
}

/// Compares scheme, host and effective port.
pub fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// Builds a reqwest proxy from the explicit proxy configuration, honoring the
/// configured `no_proxy` list.
pub fn proxy_from_config(config: &CoreConfig) -> Result<Option<reqwest::Proxy>> {
    let ProxySetting::Url(url) = config.proxy_setting() else {
        return Ok(None);
    };
    let mut proxy = reqwest::Proxy::all(&url)
        .map_err(|error| Error::Config(format!("invalid proxy URL: {error}")))?;
    if let Some(value) = config.network.no_proxy.as_deref()
        && let Some(no_proxy) = reqwest::NoProxy::from_string(value)
    {
        proxy = proxy.no_proxy(Some(no_proxy));
    }
    Ok(Some(proxy))
}
