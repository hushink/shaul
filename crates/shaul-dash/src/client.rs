use std::sync::{Arc, RwLock};
use std::time::Duration;

#[cfg(test)]
use reqwest::header::AUTHORIZATION;
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use shaul_core::{ConfigCell, CoreConfig, Error, ProxySetting, RequestOptions, Result};
use shaul_http::client::{build_headers, proxy_from_config, same_origin};
use shaul_http::segment::request_for_origin;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_REDIRECTS: usize = 10;
const MAX_MPD_BYTES: usize = 16 * 1024 * 1024;

enum FetchError {
    Retryable(Error),
    Fatal(Error),
}

/// HTTP client used to fetch DASH MPD documents.
#[derive(Clone)]
pub struct DashClient {
    config: ConfigCell<CoreConfig>,
    runtime: Arc<RwLock<Arc<DashRuntime>>>,
}

struct DashRuntime {
    generation: u64,
    client: Client,
    timeout: Duration,
    retries: u32,
}

impl DashRuntime {
    fn build(config: &CoreConfig, generation: u64) -> Result<Self> {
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
            .map_err(|error| Error::Backend(format!("failed to build DASH client: {error}")))?;
        Ok(Self {
            generation,
            client,
            timeout: Duration::from_secs(config.network.timeout_secs.max(1)),
            retries: config.network.retries,
        })
    }
}

impl DashClient {
    /// Build a client from the proxy, timeout and user-agent settings in
    /// `config`.
    pub fn new(config: &CoreConfig) -> Result<Self> {
        Self::with_config_cell(ConfigCell::new(config.clone()))
    }

    /// Build a client that follows `config` as it is updated at run time.
    pub fn with_config_cell(config: ConfigCell<CoreConfig>) -> Result<Self> {
        let snapshot = config.load();
        let runtime = DashRuntime::build(&snapshot.value, snapshot.generation)?;
        Ok(Self {
            config,
            runtime: Arc::new(RwLock::new(Arc::new(runtime))),
        })
    }

    fn runtime(&self) -> Result<Arc<DashRuntime>> {
        let snapshot = self.config.load();
        {
            let current = self
                .runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if current.generation == snapshot.generation {
                return Ok(Arc::clone(&current));
            }
        }
        let rebuilt = Arc::new(DashRuntime::build(&snapshot.value, snapshot.generation)?);
        let mut guard = self
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation >= rebuilt.generation {
            return Ok(Arc::clone(&guard));
        }
        *guard = Arc::clone(&rebuilt);
        Ok(rebuilt)
    }

    /// Fetch an MPD document with the task's headers and authentication.
    /// Returns the body and the final URL after redirects, which is the base
    /// for relative BaseURLs.
    pub async fn fetch_text(
        &self,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
    ) -> Result<(String, Url)> {
        let (bytes, final_url) = self.fetch_body(url, request, cancel, MAX_MPD_BYTES).await?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::Backend("DASH manifest is not valid UTF-8".to_string()))?;
        Ok((text, final_url))
    }

    /// Fetches a manifest from `primary`, falling back to HTTP(S) mirrors in
    /// order. A mirror on another origin does not receive the primary
    /// manifest's credentials unless cross-origin auth is enabled.
    pub(crate) async fn fetch_text_with_mirrors<F>(
        &self,
        primary: &Url,
        mirrors: &[Url],
        request: &RequestOptions,
        trust_origin: &Url,
        cancel: &CancellationToken,
        mut warn: F,
    ) -> Result<(String, Url)>
    where
        F: FnMut(String),
    {
        let sources = manifest_sources(primary, mirrors);
        let mut last_error = None;
        for (index, source) in sources.iter().enumerate() {
            let options = request_for_origin(request, trust_origin, source);
            match self.fetch_text(source, &options, cancel).await {
                Ok((text, final_url)) => {
                    if index > 0 {
                        warn("falling back to a DASH manifest mirror".to_string());
                    }
                    return Ok((text, final_url));
                }
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    warn(format!(
                        "DASH manifest source {} failed: {error}",
                        index + 1
                    ));
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Backend("no DASH manifest sources".to_string())))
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
                "DASH URL must use http or https: {url}"
            )));
        }
        let runtime = self.runtime()?;
        let mut attempt = 0u32;
        loop {
            match self
                .fetch_once(&runtime, url, request, cancel, max_bytes)
                .await
            {
                Ok(result) => return Ok(result),
                Err(FetchError::Fatal(error)) => return Err(error),
                Err(FetchError::Retryable(error)) => {
                    if attempt >= runtime.retries {
                        return Err(error);
                    }
                    tracing::warn!(attempt, error = %error, "DASH request failed; retrying");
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
        runtime: &DashRuntime,
        url: &Url,
        request: &RequestOptions,
        cancel: &CancellationToken,
        max_bytes: usize,
    ) -> std::result::Result<(Vec<u8>, Url), FetchError> {
        let mut current = url.clone();
        let mut headers = build_headers(request).map_err(FetchError::Fatal)?;
        for _ in 0..MAX_REDIRECTS {
            let builder = runtime.client.get(current.clone()).headers(headers.clone());
            let response = tokio::select! {
                _ = cancel.cancelled() => return Err(FetchError::Fatal(Error::Cancelled)),
                result = tokio::time::timeout(runtime.timeout, builder.send()) => match result {
                    Ok(response) => response.map_err(|error| {
                        FetchError::Retryable(Error::Backend(format!(
                            "DASH request failed: {}",
                            error.without_url()
                        )))
                    })?,
                    Err(_) => {
                        return Err(FetchError::Retryable(Error::Backend(
                            "DASH request timed out while waiting for response headers"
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
                        "DASH redirect response is missing Location".to_string(),
                    )));
                };
                let location = location.to_str().map_err(|_| {
                    FetchError::Fatal(Error::Backend(
                        "DASH redirect Location is not valid UTF-8".to_string(),
                    ))
                })?;
                let next = current.join(location).map_err(|error| {
                    FetchError::Fatal(Error::Backend(format!(
                        "invalid DASH redirect URL: {error}"
                    )))
                })?;
                if !same_origin(&current, &next) && !request.allow_cross_origin_auth {
                    shaul_core::strip_cross_origin_headers(&mut headers);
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
                    "DASH manifest is too large: {length} bytes"
                ))));
            }
            let bytes =
                read_limited_body(response, max_bytes, runtime.timeout, cancel, "DASH").await?;
            return Ok((bytes, current));
        }
        Err(FetchError::Fatal(Error::Backend(
            "too many DASH redirects".to_string(),
        )))
    }
}

/// Manifest sources: the primary URL followed by unique HTTP(S) mirrors.
pub(crate) fn manifest_sources(primary: &Url, mirrors: &[Url]) -> Vec<Url> {
    let mut sources = vec![primary.clone()];
    for mirror in mirrors {
        if !matches!(mirror.scheme(), "http" | "https") {
            continue;
        }
        if !sources.contains(mirror) {
            sources.push(mirror.clone());
        }
    }
    sources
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

#[cfg(test)]
mod tests {
    use super::*;
    use shaul_core::{Auth, Header};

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
    fn selects_http_manifest_sources_in_order() {
        let primary = Url::parse("https://example.com/a.mpd").unwrap();
        let mirrors = vec![
            primary.clone(),
            Url::parse("http://mirror.example/b.mpd").unwrap(),
            Url::parse("ftp://mirror.example/c.mpd").unwrap(),
            Url::parse("https://mirror.example/b.mpd").unwrap(),
            Url::parse("http://mirror.example/b.mpd").unwrap(),
        ];
        let sources = manifest_sources(&primary, &mirrors);
        assert_eq!(
            sources,
            vec![
                primary,
                Url::parse("http://mirror.example/b.mpd").unwrap(),
                Url::parse("https://mirror.example/b.mpd").unwrap(),
            ]
        );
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
        Url::parse(&format!("http://{addr}/manifest.mpd")).unwrap()
    }

    #[tokio::test]
    async fn rejects_oversized_metadata_before_buffering_it() {
        let url = spawn_oversized_server().await;
        let mut config = CoreConfig::default();
        config.network.timeout_secs = 1;
        config.network.retries = 0;
        let client = DashClient::new(&config).unwrap();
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
