use std::time::Duration;

use base64::Engine;
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use shaul_core::{Auth, Config, Error, ProxySetting, RequestOptions, Result, expand_env};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_REDIRECTS: usize = 10;
const MAX_PLAYLIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_KEY_BYTES: usize = 1024;

enum FetchError {
    Retryable(Error),
    Fatal(Error),
}

/// HTTP client used to fetch HLS playlists and initialization segments.
#[derive(Clone)]
pub struct HlsClient {
    client: Client,
    timeout: Duration,
    retries: u32,
}

impl HlsClient {
    /// Build a client from the proxy, timeout and user-agent settings in
    /// `config`.
    pub fn new(config: &Config) -> Result<Self> {
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(
                config.network.connect_timeout_secs.max(1),
            ))
            .user_agent(config.network.user_agent.clone());
        if let Some(proxy) = proxy_from_config(config)? {
            builder = builder.proxy(proxy);
        } else if matches!(config.proxy_setting(), ProxySetting::Disabled) {
            builder = builder.no_proxy();
        }
        builder = shaul_http::configure_tls(builder, config)?;
        let client = builder
            .build()
            .map_err(|error| Error::Backend(format!("failed to build HLS client: {error}")))?;
        Ok(Self {
            client,
            timeout: Duration::from_secs(config.network.timeout_secs.max(1)),
            retries: config.network.retries,
        })
    }

    /// Fetch a playlist or other small text resource with the task's headers
    /// and authentication. Returns the body and the final URL after
    /// redirects, which is the base for relative playlist URIs.
    pub async fn fetch_text(
        &self,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
    ) -> Result<(String, Url)> {
        let (bytes, final_url) = self
            .fetch_body(url, request, cancel, MAX_PLAYLIST_BYTES)
            .await?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::Backend("HLS playlist is not valid UTF-8".to_string()))?;
        Ok((text, final_url))
    }

    /// Fetch a 16-byte AES-128 key with the task's headers and authentication.
    pub async fn fetch_key(
        &self,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
    ) -> Result<[u8; 16]> {
        let (bytes, _) = self.fetch_body(url, request, cancel, MAX_KEY_BYTES).await?;
        let length = bytes.len();
        bytes
            .try_into()
            .map_err(|_| Error::Backend(format!("AES-128 HLS key must be 16 bytes, got {length}")))
    }

    async fn fetch_body(
        &self,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Url)> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::Backend(format!(
                "HLS URL must use http or https: {url}"
            )));
        }
        let mut attempt = 0u32;
        loop {
            match self.fetch_once(url, request, cancel, max_bytes).await {
                Ok(result) => return Ok(result),
                Err(FetchError::Fatal(error)) => return Err(error),
                Err(FetchError::Retryable(error)) => {
                    if attempt >= self.retries {
                        return Err(error);
                    }
                    tracing::warn!(attempt, error = %error, "HLS request failed; retrying");
                    let delay = Duration::from_millis(200u64.saturating_mul(1 << attempt.min(5)));
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(Error::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    attempt += 1;
                }
            }
        }
    }

    async fn fetch_once(
        &self,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
        max_bytes: usize,
    ) -> std::result::Result<(Vec<u8>, Url), FetchError> {
        let mut current = url.clone();
        let mut headers = build_headers(request).map_err(FetchError::Fatal)?;
        for _ in 0..MAX_REDIRECTS {
            let builder = self.client.get(current.clone()).headers(headers.clone());
            let response = tokio::select! {
                _ = cancel.cancelled() => return Err(FetchError::Fatal(Error::Cancelled)),
                result = tokio::time::timeout(self.timeout, builder.send()) => match result {
                    Ok(response) => response.map_err(|error| {
                        FetchError::Retryable(Error::Backend(format!(
                            "HLS request failed: {}",
                            error.without_url()
                        )))
                    })?,
                    Err(_) => {
                        return Err(FetchError::Retryable(Error::Backend(
                            "HLS request timed out while waiting for response headers"
                                .to_string(),
                        )));
                    }
                },
            };
            let status = response.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                let Some(location) = response.headers().get(LOCATION) else {
                    return Err(FetchError::Fatal(Error::Backend(
                        "HLS redirect response is missing Location".to_string(),
                    )));
                };
                let location = location.to_str().map_err(|_| {
                    FetchError::Fatal(Error::Backend(
                        "HLS redirect Location is not valid UTF-8".to_string(),
                    ))
                })?;
                let next = current.join(location).map_err(|error| {
                    FetchError::Fatal(Error::Backend(format!("invalid HLS redirect URL: {error}")))
                })?;
                if !same_origin(&current, &next) && !request.allow_cross_origin_auth {
                    for name in request.sensitive_header_names() {
                        headers.remove(name.as_str());
                    }
                    headers.remove(AUTHORIZATION);
                    headers.remove(COOKIE);
                }
                current = next;
                continue;
            }
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                return Err(FetchError::Retryable(Error::Backend(format!(
                    "HTTP {status}"
                ))));
            }
            if !status.is_success() {
                return Err(FetchError::Fatal(Error::Backend(format!("HTTP {status}"))));
            }
            if let Some(length) = response.content_length()
                && length > max_bytes as u64
            {
                return Err(FetchError::Fatal(Error::Backend(format!(
                    "HLS response is too large: {length} bytes"
                ))));
            }
            let bytes = read_limited_body(response, max_bytes, self.timeout, cancel, "HLS").await?;
            return Ok((bytes, current));
        }
        Err(FetchError::Fatal(Error::Backend(
            "too many HLS redirects".to_string(),
        )))
    }
}

async fn read_limited_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
    cancel: &CancellationToken,
    label: &str,
) -> std::result::Result<Vec<u8>, FetchError> {
    let mut body = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(FetchError::Retryable(Error::Backend(format!(
                "{label} request timed out while reading the response"
            ))));
        }
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(FetchError::Fatal(Error::Cancelled)),
            result = tokio::time::timeout(remaining, response.chunk()) => match result {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    return Err(FetchError::Retryable(Error::Backend(format!(
                        "could not read {label} response: {}",
                        error.without_url()
                    ))));
                }
                Err(_) => {
                    return Err(FetchError::Retryable(Error::Backend(format!(
                        "{label} request timed out while reading the response"
                    ))));
                }
            },
        };
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(FetchError::Fatal(Error::Backend(format!(
                "{label} response is too large: more than {max_bytes} bytes"
            ))));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn build_headers(request: &RequestOptions) -> Result<HeaderMap> {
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

pub(crate) fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn proxy_from_config(config: &Config) -> Result<Option<reqwest::Proxy>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use shaul_core::Header;

    #[test]
    fn builds_bearer_and_basic_headers() {
        let request = RequestOptions {
            auth: Some(Auth::bearer("secret")),
            ..RequestOptions::default()
        };
        let headers = build_headers(&request).unwrap();
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer secret");

        let request = RequestOptions {
            auth: Some(Auth::basic("user", "pass")),
            ..RequestOptions::default()
        };
        let headers = build_headers(&request).unwrap();
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Basic dXNlcjpwYXNz");
    }

    #[test]
    fn task_authorization_header_wins_over_auth() {
        let request = RequestOptions {
            headers: vec![Header::new("Authorization", "Bearer header").unwrap()],
            auth: Some(Auth::bearer("auth")),
            ..RequestOptions::default()
        };
        let headers = build_headers(&request).unwrap();
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer header");
    }

    #[test]
    fn compares_origins_including_the_default_port() {
        let left = Url::parse("https://example.com/a").unwrap();
        let right = Url::parse("https://example.com:443/b").unwrap();
        let other = Url::parse("https://cdn.example.com/b").unwrap();
        assert!(same_origin(&left, &right));
        assert!(!same_origin(&left, &other));
    }

    async fn spawn_oversized_server() -> Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
                )
                .await;
            let chunk = vec![b'a'; 4096];
            let header = format!("{:x}\r\n", chunk.len());
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&chunk).await;
            let _ = socket.write_all(b"\r\n").await;
            // Keep the connection open so a buffering reader waits for EOF.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        Url::parse(&format!("http://{addr}/playlist.m3u8")).unwrap()
    }

    #[tokio::test]
    async fn rejects_oversized_metadata_before_buffering_it() {
        let url = spawn_oversized_server().await;
        let mut config = Config::default();
        config.network.timeout_secs = 1;
        config.network.retries = 0;
        let client = HlsClient::new(&config).unwrap();
        let error = client
            .fetch_body(
                &url,
                &RequestOptions::default(),
                &CancellationToken::new(),
                64,
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("too large"),
            "unexpected error: {error}"
        );
    }
}
