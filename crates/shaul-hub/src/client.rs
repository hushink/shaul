use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use directories::BaseDirs;
use reqwest::header::{ACCEPT, HeaderName, HeaderValue, LINK, LOCATION, USER_AGENT};
use reqwest::{Client, Response};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use shaul_core::{
    Auth, Checksum, ChecksumAlgorithm, ConfigCell, CoreConfig, Error, Header, ProxySetting,
    RequestOptions, Result, expand_env, sanitize_file_name, validate_relative_path,
};
use shaul_http::client::proxy_from_config;
use url::Url;

use crate::config::HubConfig;
use crate::resource::{HubProvider, HubRepoType, HubResourceSpec};

/// A file discovered through a provider's metadata API.
#[derive(Clone, Debug)]
pub struct HubEntry {
    /// Repository-relative path.
    pub path: String,
    /// File size reported by the provider, when available.
    pub size: Option<u64>,
    /// Provider checksum (for example an LFS SHA-256), when available.
    pub checksum: Option<Checksum>,
    /// Cache hints such as `hub.blob`.
    pub metadata: BTreeMap<String, String>,
}

/// Network settings the Xet client can honor. Xet owns a separate HTTP stack,
/// so a configured proxy, no-proxy list or custom CA forces the HTTP backend.
#[cfg(feature = "xet")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct XetSettings {
    pub(crate) compatible: bool,
    pub(crate) connect_timeout: Duration,
    pub(crate) read_timeout: Duration,
}

#[cfg(feature = "xet")]
pub(crate) fn xet_settings_for(core: &CoreConfig) -> XetSettings {
    XetSettings {
        compatible: core.network.proxy.is_none()
            && core.network.no_proxy.is_none()
            && core.network.ca_certificate.is_none(),
        connect_timeout: Duration::from_secs(core.network.connect_timeout_secs.max(1)),
        read_timeout: Duration::from_secs(core.network.timeout_secs.max(1)),
    }
}

/// HTTP client, endpoint and cache configuration shared by Hub parsers and
/// the Hub backend.
#[derive(Clone)]
pub struct HubClient {
    core: ConfigCell<CoreConfig>,
    hub: ConfigCell<HubConfig>,
    runtime: Arc<RwLock<Arc<HubRuntime>>>,
    // Construction-time view used by the public accessors. Internal code
    // reads `runtime()` so endpoints, caches and headers follow live updates.
    hf_endpoint: Url,
    ms_endpoint: Url,
    hf_cache: PathBuf,
    ms_cache: PathBuf,
}

struct HubRuntime {
    core_generation: u64,
    hub_generation: u64,
    client: Client,
    hf_endpoint: Url,
    ms_endpoint: Url,
    hf_cache: PathBuf,
    ms_cache: PathBuf,
    global_headers: Vec<Header>,
    user_agent: String,
    timeout: Duration,
    #[cfg(feature = "xet")]
    xet_settings: XetSettings,
}

impl HubRuntime {
    fn build(
        core: &CoreConfig,
        hub: &HubConfig,
        core_generation: u64,
        hub_generation: u64,
    ) -> Result<Self> {
        let mut builder = Client::builder()
            // Redirects are followed manually so credential headers can be
            // stripped when a hop crosses origins.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(
                core.network.connect_timeout_secs.max(1),
            ))
            .user_agent(core.network.user_agent.clone());
        if let Some(proxy) = proxy_from_config(core)? {
            builder = builder.proxy(proxy);
        } else if matches!(core.proxy_setting(), ProxySetting::Disabled) {
            builder = builder.no_proxy();
        }
        builder = shaul_http::configure_tls(builder, core)?;
        let client = builder
            .build()
            .map_err(|error| Error::Backend(format!("failed to build Hub client: {error}")))?;
        Ok(Self {
            core_generation,
            hub_generation,
            client,
            hf_endpoint: parse_endpoint(&hub.hf_endpoint())?,
            ms_endpoint: parse_endpoint(&hub.modelscope_endpoint())?,
            hf_cache: hub.hf_cache_dir()?,
            ms_cache: hub.modelscope_cache_dir()?,
            global_headers: core.header_defaults()?,
            user_agent: core.network.user_agent.clone(),
            timeout: Duration::from_secs(core.network.timeout_secs.max(1)),
            #[cfg(feature = "xet")]
            xet_settings: xet_settings_for(core),
        })
    }
}

impl HubClient {
    /// Build a client from shared and Hub-specific configuration.
    pub fn new(core: &CoreConfig, hub: &HubConfig) -> Result<Self> {
        Self::with_config_cells(ConfigCell::new(core.clone()), ConfigCell::new(hub.clone()))
    }

    /// Build a client that follows `core` and `hub` as they are updated at run
    /// time. The two cells are expected to be updated together with the same
    /// generation.
    ///
    /// The [`HubClient::hf_endpoint`], [`HubClient::ms_endpoint`],
    /// [`HubClient::hf_cache`] and [`HubClient::ms_cache`] accessors return
    /// the construction-time view; transfers and metadata requests read the
    /// live cells.
    pub fn with_config_cells(
        core: ConfigCell<CoreConfig>,
        hub: ConfigCell<HubConfig>,
    ) -> Result<Self> {
        let core_snapshot = core.load();
        let hub_snapshot = hub.load();
        let runtime = HubRuntime::build(
            &core_snapshot.value,
            &hub_snapshot.value,
            core_snapshot.generation,
            hub_snapshot.generation,
        )?;
        Ok(Self {
            hf_endpoint: runtime.hf_endpoint.clone(),
            ms_endpoint: runtime.ms_endpoint.clone(),
            hf_cache: runtime.hf_cache.clone(),
            ms_cache: runtime.ms_cache.clone(),
            runtime: Arc::new(RwLock::new(Arc::new(runtime))),
            core,
            hub,
        })
    }

    fn runtime(&self) -> Arc<HubRuntime> {
        let core = self.core.load();
        let hub = self.hub.load();
        {
            let current = self
                .runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if current.core_generation == core.generation
                && current.hub_generation == hub.generation
            {
                return Arc::clone(&current);
            }
        }
        match HubRuntime::build(&core.value, &hub.value, core.generation, hub.generation) {
            Ok(rebuilt) => {
                let rebuilt = Arc::new(rebuilt);
                let mut guard = self
                    .runtime
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.core_generation >= rebuilt.core_generation
                    && guard.hub_generation >= rebuilt.hub_generation
                {
                    return Arc::clone(&guard);
                }
                *guard = Arc::clone(&rebuilt);
                rebuilt
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "cannot apply the new Hub configuration; keeping the previous one"
                );
                self.runtime
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            }
        }
    }

    /// Network settings Xet can honor.
    #[cfg(feature = "xet")]
    pub(crate) fn xet_settings(&self) -> XetSettings {
        self.runtime().xet_settings
    }

    /// Configured Hugging Face endpoint.
    pub fn hf_endpoint(&self) -> &Url {
        &self.hf_endpoint
    }

    /// Configured ModelScope endpoint.
    pub fn ms_endpoint(&self) -> &Url {
        &self.ms_endpoint
    }

    /// Resolved Hugging Face cache root.
    pub fn hf_cache(&self) -> &std::path::Path {
        &self.hf_cache
    }

    /// Resolved ModelScope cache root.
    pub fn ms_cache(&self) -> &std::path::Path {
        &self.ms_cache
    }

    /// Hugging Face endpoint currently in effect.
    pub(crate) fn live_hf_endpoint(&self) -> Url {
        self.runtime().hf_endpoint.clone()
    }

    /// ModelScope endpoint currently in effect.
    pub(crate) fn live_ms_endpoint(&self) -> Url {
        self.runtime().ms_endpoint.clone()
    }

    /// Global headers plus task overrides, without provider credentials.
    /// This is what gets persisted in a task sidecar.
    pub fn base_request_options(&self, request: &RequestOptions) -> Result<RequestOptions> {
        let global_headers = self.runtime().global_headers.clone();
        let mut options = request.merged(&global_headers);
        // Hub metadata calls and file transfers are always GET requests.
        // Non-GET methods are a direct-HTTP-only feature.
        options.method = None;
        options.body = None;
        Ok(options)
    }

    /// Merge config/task request overrides with provider credentials. User
    /// auth always wins; provider tokens are only added when none is present.
    /// Provider tokens are read at call time and are never persisted.
    pub fn request_options(
        &self,
        provider: HubProvider,
        request: &RequestOptions,
    ) -> Result<RequestOptions> {
        let mut options = self.base_request_options(request)?;
        let has_authorization = options
            .headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case("authorization"));
        if has_authorization || options.auth.is_some() {
            return Ok(options);
        }
        let mut credentials_added = false;
        match provider {
            HubProvider::HuggingFace => {
                if let Some(token) = hf_token() {
                    options.auth = Some(Auth::bearer(token));
                    credentials_added = true;
                }
            }
            HubProvider::ModelScope => {
                let credentials = modelscope_credentials();
                if let Some(token) = credentials.token {
                    options.auth = Some(Auth::bearer(token));
                    credentials_added = true;
                }
                if let Some(cookie) = credentials.cookie {
                    let has_cookie = options
                        .headers
                        .iter()
                        .any(|header| header.name.eq_ignore_ascii_case("cookie"));
                    if !has_cookie {
                        options
                            .headers
                            .push(Header::new("Cookie", format!("m_session_id={cookie}"))?);
                        credentials_added = true;
                    }
                }
            }
        }
        let runtime = self.runtime();
        let endpoint = match provider {
            HubProvider::HuggingFace => &runtime.hf_endpoint,
            HubProvider::ModelScope => &runtime.ms_endpoint,
        };
        if credentials_added && endpoint.scheme() == "http" {
            tracing::warn!(
                endpoint = %endpoint,
                "provider credentials are being sent over plaintext HTTP"
            );
        }
        Ok(options)
    }

    /// Build a Hugging Face `/resolve` URL for a repository file.
    pub fn hf_resolve_url(
        &self,
        repo: &str,
        repo_type: HubRepoType,
        revision: &str,
        path: &str,
    ) -> Result<Url> {
        let mut url = self.runtime().hf_endpoint.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| Error::Backend("invalid Hugging Face endpoint".to_string()))?;
            match repo_type {
                HubRepoType::Model => {}
                HubRepoType::Dataset => {
                    segments.push("datasets");
                }
            }
            push_repo(&mut segments, repo);
            segments.push("resolve");
            segments.push(revision);
            push_path(&mut segments, path);
        }
        Ok(url)
    }

    /// Build a ModelScope file download URL.
    pub fn modelscope_download_url(
        &self,
        repo: &str,
        repo_type: HubRepoType,
        revision: &str,
        path: &str,
    ) -> Result<Url> {
        let mut url = self.runtime().ms_endpoint.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| Error::Backend("invalid ModelScope endpoint".to_string()))?;
            segments.push("api");
            segments.push("v1");
            let repo_segment = match repo_type {
                HubRepoType::Model => "models",
                HubRepoType::Dataset => "datasets",
            };
            segments.push(repo_segment);
            push_repo(&mut segments, repo);
            segments.push("repo");
        }
        url.query_pairs_mut()
            .append_pair("Revision", revision)
            .append_pair("FilePath", path);
        Ok(url)
    }

    /// Builds a download URL from the endpoint configured *now*, rather than
    /// from a URL stored in a task sidecar.
    pub(crate) fn download_url(&self, spec: &HubResourceSpec, path: &str) -> Result<Url> {
        let revision = if spec.revision.trim().is_empty() {
            "main"
        } else {
            spec.revision.as_str()
        };
        match spec.provider {
            HubProvider::HuggingFace => {
                self.hf_resolve_url(&spec.repo, spec.repo_type, revision, path)
            }
            HubProvider::ModelScope => {
                self.modelscope_download_url(&spec.repo, spec.repo_type, revision, path)
            }
        }
    }

    /// Cache directory for a provider repository.
    pub fn cache_repo_dir(
        &self,
        provider: HubProvider,
        repo: &str,
        repo_type: HubRepoType,
    ) -> PathBuf {
        let prefix = match repo_type {
            HubRepoType::Model => "models",
            HubRepoType::Dataset => "datasets",
        };
        let repo = repo
            .split('/')
            .map(sanitize_file_name)
            .collect::<Vec<_>>()
            .join("--");
        let runtime = self.runtime();
        let root = match provider {
            HubProvider::HuggingFace => &runtime.hf_cache,
            HubProvider::ModelScope => &runtime.ms_cache,
        };
        root.join(format!("{prefix}--{repo}"))
    }

    /// List files in a Hugging Face repository revision.
    pub async fn hf_tree(
        &self,
        repo: &str,
        repo_type: HubRepoType,
        revision: &str,
        request: &RequestOptions,
    ) -> Result<Vec<HubEntry>> {
        let mut url = self.runtime().hf_endpoint.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| Error::Backend("invalid Hugging Face endpoint".to_string()))?;
            segments.push("api");
            let repo_segment = match repo_type {
                HubRepoType::Model => "models",
                HubRepoType::Dataset => "datasets",
            };
            segments.push(repo_segment);
            push_repo(&mut segments, repo);
            segments.push("tree");
            segments.push(revision);
        }
        url.query_pairs_mut()
            .append_pair("recursive", "true")
            .append_pair("expand", "true");

        let mut entries = Vec::new();
        let mut visited = 0_usize;
        let mut next = Some(url);
        let mut pages = 0_usize;
        while let Some(page_url) = next {
            pages += 1;
            if pages > MAX_HUB_TREE_PAGES {
                return Err(Error::Backend(format!(
                    "Hugging Face tree listing exceeds {MAX_HUB_TREE_PAGES} pages"
                )));
            }
            let (response, page_next): (Vec<HfEntry>, Option<Url>) = self
                .get_json_limited_page(page_url, request, MAX_JSON_BYTES)
                .await?;
            visited += response.len();
            if visited > MAX_HUB_TREE_ENTRIES {
                return Err(Error::Backend(format!(
                    "Hugging Face tree listing exceeds {MAX_HUB_TREE_ENTRIES} entries"
                )));
            }
            next = page_next;
            for entry in response {
                if let Some(entry) = hf_entry_to_hub_entry(entry)? {
                    entries.push(entry);
                }
            }
        }
        Ok(entries)
    }

    /// List files in a ModelScope repository revision.
    pub async fn modelscope_files(
        &self,
        repo: &str,
        repo_type: HubRepoType,
        revision: &str,
        request: &RequestOptions,
    ) -> Result<Vec<HubEntry>> {
        let mut url = self.runtime().ms_endpoint.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| Error::Backend("invalid ModelScope endpoint".to_string()))?;
            segments.push("api");
            segments.push("v1");
            let repo_segment = match repo_type {
                HubRepoType::Model => "models",
                HubRepoType::Dataset => "datasets",
            };
            segments.push(repo_segment);
            push_repo(&mut segments, repo);
            segments.push("repo");
            segments.push("files");
        }
        url.query_pairs_mut()
            .append_pair("Revision", revision)
            .append_pair("Recursive", "True");

        let response: MsResponse = self.get_json(url, request).await?;
        if response.code.is_some_and(|code| code != 200) {
            return Err(Error::Backend(format!(
                "ModelScope API error: {}",
                response
                    .message
                    .unwrap_or_else(|| "unknown error".to_string())
            )));
        }
        let files = response.data.map(|data| data.files).unwrap_or_default();
        let mut entries = Vec::new();
        for file in files {
            if file.kind.as_deref() == Some("tree") {
                continue;
            }
            let Some(path) = validated_hub_path(&file.path)? else {
                continue;
            };
            let checksum = file
                .sha256
                .as_deref()
                .and_then(|value| Checksum::new(ChecksumAlgorithm::Sha256, value).ok());
            let mut metadata = BTreeMap::new();
            if let Some(sha256) = &file.sha256 {
                metadata.insert("hub.blob".to_string(), sha256.clone());
                metadata.insert("hub.sha256".to_string(), sha256.clone());
            }
            entries.push(HubEntry {
                path,
                size: file.size,
                checksum,
                metadata,
            });
        }
        Ok(entries)
    }

    async fn get_json<T: DeserializeOwned>(&self, url: Url, request: &RequestOptions) -> Result<T> {
        self.get_json_limited(url, request, MAX_JSON_BYTES).await
    }

    async fn get_json_limited<T: DeserializeOwned>(
        &self,
        url: Url,
        request: &RequestOptions,
        max_bytes: usize,
    ) -> Result<T> {
        let (value, _) = self.get_json_limited_page(url, request, max_bytes).await?;
        Ok(value)
    }

    /// Fetches one JSON document and returns the `rel="next"` URL when the
    /// response advertises a same-origin next page.
    async fn get_json_limited_page<T: DeserializeOwned>(
        &self,
        url: Url,
        request: &RequestOptions,
        max_bytes: usize,
    ) -> Result<(T, Option<Url>)> {
        let runtime = self.runtime();
        let response = self.send(url.clone(), request).await?;
        let status = response.status();
        if !status.is_success() {
            let error_code = response
                .headers()
                .get("x-error-code")
                .and_then(|value| value.to_str().ok())
                .map(|value| format!(" ({value})"))
                .unwrap_or_default();
            let body = read_limited_text(response, MAX_ERROR_BODY_BYTES, runtime.timeout)
                .await
                .unwrap_or_default();
            let snippet: String = body.chars().take(300).collect();
            return Err(Error::Backend(format!(
                "Hub API HTTP {status}{error_code}: {snippet}"
            )));
        }
        let link = response
            .headers()
            .get(LINK)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = read_limited_text(response, max_bytes, runtime.timeout).await?;
        let value = serde_json::from_str(&text)
            .map_err(|error| Error::Backend(format!("Hub API returned invalid JSON: {error}")))?;
        let next = match link {
            Some(header) => next_page_url(&url, &header)?,
            None => None,
        };
        Ok((value, next))
    }

    async fn send(&self, url: Url, request: &RequestOptions) -> Result<Response> {
        let runtime = self.runtime();
        let mut current = url;
        let mut credentials_allowed = true;
        for _ in 0..=MAX_HUB_REDIRECTS {
            let hop = if credentials_allowed {
                request.clone()
            } else {
                strip_credentials(request)
            };
            let mut builder = runtime.client.get(current.clone());
            for header in &hop.headers {
                let name = HeaderName::from_bytes(header.name.as_bytes())
                    .map_err(|_| Error::Config(format!("invalid header name: {}", header.name)))?;
                let value = HeaderValue::from_str(&expand_env(&header.value)?).map_err(|_| {
                    Error::Config(format!("invalid value for header {}", header.name))
                })?;
                builder = builder.header(name, value);
            }
            if let Some(auth) = &hop.auth {
                builder = match auth {
                    Auth::Bearer { token } => builder.bearer_auth(expand_env(token)?),
                    Auth::Basic { username, password } => {
                        builder.basic_auth(expand_env(username)?, Some(expand_env(password)?))
                    }
                    Auth::Header(header) => {
                        let name =
                            HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
                                Error::Config(format!("invalid header name: {}", header.name))
                            })?;
                        let value =
                            HeaderValue::from_str(&expand_env(&header.value)?).map_err(|_| {
                                Error::Config(format!("invalid value for header {}", header.name))
                            })?;
                        builder.header(name, value)
                    }
                };
            }
            builder = builder
                .header(ACCEPT, "application/json")
                .header(USER_AGENT, &runtime.user_agent);
            let response = tokio::time::timeout(runtime.timeout, builder.send())
                .await
                .map_err(|_| Error::Backend("Hub API request timed out".to_string()))?
                .map_err(|error| {
                    Error::Backend(format!("Hub API request failed: {}", error.without_url()))
                })?;
            if response.status().is_redirection()
                && let Some(location) = response.headers().get(LOCATION)
            {
                let location = location.to_str().map_err(|_| {
                    Error::Backend("invalid Hub redirect Location header".to_string())
                })?;
                let next = current.join(location).map_err(|error| {
                    Error::Backend(format!("invalid Hub redirect URL: {error}"))
                })?;
                if !same_origin(&current, &next) {
                    credentials_allowed = false;
                }
                current = next;
                continue;
            }
            return Ok(response);
        }
        Err(Error::Backend("too many Hub redirects".to_string()))
    }
}

const MAX_HUB_REDIRECTS: usize = 10;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_HUB_TREE_PAGES: usize = 1_000;
const MAX_HUB_TREE_ENTRIES: usize = 200_000;

async fn read_limited_text(
    mut response: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
) -> Result<String> {
    let mut body = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::Backend("Hub API response timed out".to_string()));
        }
        let chunk = tokio::time::timeout(remaining, response.chunk())
            .await
            .map_err(|_| Error::Backend("Hub API response timed out".to_string()))?
            .map_err(|error| {
                Error::Backend(format!("Hub API response: {}", error.without_url()))
            })?;
        let Some(chunk) = chunk else {
            break;
        };
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Error::Backend(format!(
                "Hub API response is too large: more than {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| Error::Backend("Hub API response is not valid UTF-8".to_string()))
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.origin() == right.origin()
}

/// Resolves the `rel="next"` target of a `Link` header.
///
/// Pagination must stay on the configured Hub origin: a malicious or
/// compromised endpoint could otherwise redirect the authenticated listing
/// request to an unrelated host.
fn next_page_url(current: &Url, header: &str) -> Result<Option<Url>> {
    let Some(link) = parse_next_link(header) else {
        return Ok(None);
    };
    let next = current
        .join(link)
        .map_err(|error| Error::Backend(format!("invalid Hub pagination link: {error}")))?;
    if !same_origin(current, &next) {
        return Err(Error::Backend(
            "Hub pagination link points to a different origin".to_string(),
        ));
    }
    Ok(Some(next))
}

fn parse_next_link(header: &str) -> Option<&str> {
    header.split(',').find_map(|part| {
        let mut pieces = part.split(';');
        let target = pieces.next()?.trim();
        let target = target.strip_prefix('<')?.strip_suffix('>')?;
        let is_next = pieces.any(|parameter| {
            let mut pair = parameter.splitn(2, '=');
            let name = pair.next().map(str::trim).unwrap_or_default();
            let value = pair.next().map(str::trim).unwrap_or_default();
            name.eq_ignore_ascii_case("rel") && value.trim_matches('"').eq_ignore_ascii_case("next")
        });
        is_next.then_some(target)
    })
}

/// Converts one tree entry into a downloadable file. Non-LFS git blobs carry
/// their content SHA-1 as the object id, which gives cache reuse and
/// verification a real digest instead of size-only validation.
fn hf_entry_to_hub_entry(entry: HfEntry) -> Result<Option<HubEntry>> {
    if entry.kind.as_deref() != Some("file") {
        return Ok(None);
    }
    let Some(path) = validated_hub_path(&entry.path)? else {
        return Ok(None);
    };
    let mut metadata = BTreeMap::new();
    if let Some(oid) = &entry.oid {
        metadata.insert("hub.oid".to_string(), oid.clone());
    }
    if let Some(xet_hash) = &entry.xet_hash {
        metadata.insert("hub.xet_hash".to_string(), xet_hash.clone());
    }
    let (size, checksum, blob) = match entry.lfs {
        Some(lfs) => {
            metadata.insert("hub.lfs".to_string(), "true".to_string());
            metadata.insert("hub.blob".to_string(), lfs.oid.clone());
            let checksum = Checksum::new(ChecksumAlgorithm::Sha256, &lfs.oid).ok();
            (lfs.size.or(entry.size), checksum, Some(lfs.oid))
        }
        None => (entry.size, None, entry.oid.clone()),
    };
    if let Some(blob) = blob {
        metadata.entry("hub.blob".to_string()).or_insert(blob);
    }
    Ok(Some(HubEntry {
        path,
        size,
        checksum,
        metadata,
    }))
}

/// Drops credentials and credential-bearing headers before a cross-origin
/// redirect. The Hub client follows redirects manually, so this is the only
/// place that decides whether they may continue.
fn strip_credentials(request: &RequestOptions) -> RequestOptions {
    let mut stripped = request.clone();
    stripped
        .headers
        .retain(|header| shaul_core::is_cross_origin_safe_header(&header.name));
    stripped.auth = None;
    stripped.allow_cross_origin_auth = false;
    stripped
}

fn parse_endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value.trim())
        .map_err(|error| Error::Config(format!("invalid Hub endpoint {value}: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Config(format!(
            "Hub endpoint must be http(s): {value}"
        )));
    }
    Ok(url)
}

fn push_repo(segments: &mut url::PathSegmentsMut<'_>, repo: &str) {
    for part in repo.split('/') {
        if !part.is_empty() {
            segments.push(part);
        }
    }
}

fn push_path(segments: &mut url::PathSegmentsMut<'_>, path: &str) {
    for part in path.split('/') {
        if !part.is_empty() {
            segments.push(part);
        }
    }
}

/// Trim and validate a repository-relative path returned by provider metadata.
/// Returns `None` for paths that are empty after trimming.
fn validated_hub_path(raw: &str) -> Result<Option<String>> {
    let path = raw.trim_start_matches('/').to_string();
    if path.is_empty() {
        return Ok(None);
    }
    validate_relative_path(&path)
        .map_err(|_| Error::Backend(format!("unsafe Hub file path: {raw:?}")))?;
    Ok(Some(path))
}

#[derive(Deserialize)]
struct HfEntry {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    oid: Option<String>,
    #[serde(rename = "xetHash", default)]
    xet_hash: Option<String>,
    #[serde(default)]
    lfs: Option<HfLfs>,
}

#[derive(Deserialize)]
struct HfLfs {
    oid: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Deserialize)]
struct MsResponse {
    #[serde(rename = "Code", default)]
    code: Option<i64>,
    #[serde(rename = "Data", default)]
    data: Option<MsData>,
    #[serde(rename = "Message", default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct MsData {
    #[serde(rename = "Files", default)]
    files: Vec<MsFile>,
}

#[derive(Deserialize)]
struct MsFile {
    #[serde(rename = "Path", default)]
    path: String,
    #[serde(rename = "Size", default)]
    size: Option<u64>,
    #[serde(rename = "Sha256", default)]
    sha256: Option<String>,
    #[serde(rename = "Type", default)]
    kind: Option<String>,
}

/// Whether a Hugging Face token is available from the environment or an
/// official credential file. Used by `shaul doctor`.
pub fn hf_token_available() -> bool {
    hf_token().is_some()
}

/// Whether ModelScope credentials (a token or a session cookie) are available
/// from the environment or the official credential files.
pub fn modelscope_credentials_available() -> bool {
    let credentials = modelscope_credentials();
    credentials.token.is_some() || credentials.cookie.is_some()
}

fn hf_token() -> Option<String> {
    for name in ["HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    let mut paths = Vec::new();
    if let Ok(path) = std::env::var("HF_TOKEN_PATH")
        && !path.trim().is_empty()
    {
        paths.push(PathBuf::from(path));
    }
    if let Ok(home) = std::env::var("HF_HOME")
        && !home.trim().is_empty()
    {
        paths.push(PathBuf::from(home).join("token"));
    }
    if let Some(base) = BaseDirs::new() {
        paths.push(
            base.home_dir()
                .join(".cache")
                .join("huggingface")
                .join("token"),
        );
    }
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(path) {
            let token = text.trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

#[derive(Default)]
struct ModelScopeCredentials {
    token: Option<String>,
    cookie: Option<String>,
}

fn modelscope_credentials() -> ModelScopeCredentials {
    let mut credentials = ModelScopeCredentials::default();
    if let Ok(value) = std::env::var("MODELSCOPE_API_TOKEN") {
        let value = value.trim();
        if !value.is_empty() {
            credentials.token = Some(value.to_string());
        }
    }
    let Some(base) = BaseDirs::new() else {
        return credentials;
    };
    let path = base
        .home_dir()
        .join(".modelscope")
        .join("credentials")
        .join("cookies");
    let Ok(text) = std::fs::read_to_string(path) else {
        return credentials;
    };
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
        if credentials.token.is_none() {
            credentials.token = find_json_string(
                &value,
                &["token", "api_token", "access_token", "accessToken"],
            );
        }
        if credentials.cookie.is_none() {
            credentials.cookie = find_cookie(&value);
        }
        return credentials;
    }
    for line in text.lines() {
        if let Some(cookie) = parse_cookie_line(line) {
            credentials.cookie = Some(cookie);
            break;
        }
    }
    credentials
}

fn find_json_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    let object = value.as_object()?;
    for key in keys {
        if let Some(value) = object.get(*key).and_then(|value| value.as_str())
            && !value.trim().is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

fn find_cookie(value: &serde_json::Value) -> Option<String> {
    if let Some(cookie) = value
        .get("m_session_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        return Some(cookie.to_string());
    }
    let cookies = value.get("cookies")?;
    if let Some(cookie) = cookies
        .get("m_session_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        return Some(cookie.to_string());
    }
    if let Some(array) = cookies.as_array() {
        for item in array {
            if item.get("name").and_then(|value| value.as_str()) == Some("m_session_id")
                && let Some(value) = item.get("value").and_then(|value| value.as_str())
                && !value.is_empty()
            {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn parse_cookie_line(line: &str) -> Option<String> {
    let index = line.find("m_session_id")?;
    let rest = &line[index + "m_session_id".len()..];
    let rest = rest.trim_start().trim_start_matches('"');
    let rest = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'))?;
    let value = rest
        .trim_start()
        .trim_start_matches('"')
        .split([';', '"', ','])
        .next()
        .unwrap_or("")
        .trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cookie_line() {
        assert_eq!(
            parse_cookie_line("m_session_id=abc123; Path=/"),
            Some("abc123".to_string())
        );
        assert_eq!(
            parse_cookie_line("{\"m_session_id\": \"xyz\"}"),
            Some("xyz".to_string())
        );
    }

    #[test]
    fn keeps_git_blob_ids_out_of_provider_checksums() {
        let oid = "a".repeat(40);
        let entry: HfEntry = serde_json::from_str(&format!(
            r#"{{"type":"file","path":"a.bin","size":4,"oid":"{oid}"}}"#
        ))
        .unwrap();
        let entry = hf_entry_to_hub_entry(entry).unwrap().unwrap();
        assert!(
            entry.checksum.is_none(),
            "non-LFS git blobs have no provider-published digest"
        );
    }

    #[test]
    fn parses_xet_hash_from_tree_entries() {
        let entry: HfEntry =
            serde_json::from_str(r#"{"type":"file","path":"a","size":1,"xetHash":"abc"}"#).unwrap();
        assert_eq!(entry.xet_hash.as_deref(), Some("abc"));
    }

    #[test]
    fn builds_download_urls_from_the_current_endpoint() {
        let core = CoreConfig::default();
        let hub = HubConfig::builder()
            .hf_endpoint("https://mirror.example")
            .build();
        let client = HubClient::new(&core, &hub).unwrap();
        let spec = HubResourceSpec {
            provider: HubProvider::HuggingFace,
            repo: "org/repo".to_string(),
            repo_type: HubRepoType::Model,
            revision: "main".to_string(),
        };
        assert_eq!(
            client
                .download_url(&spec, "weights/model.bin")
                .unwrap()
                .as_str(),
            "https://mirror.example/org/repo/resolve/main/weights/model.bin"
        );

        let hub = HubConfig::builder()
            .modelscope_endpoint("https://ms.example")
            .build();
        let client = HubClient::new(&core, &hub).unwrap();
        let spec = HubResourceSpec {
            provider: HubProvider::ModelScope,
            ..spec
        };
        let url = client.download_url(&spec, "weights/model.bin").unwrap();
        assert!(
            url.as_str()
                .starts_with("https://ms.example/api/v1/models/org/repo/repo?")
        );
    }

    #[test]
    fn proxy_configuration_supports_disabling_ambient_proxies() {
        let mut core = CoreConfig::default();
        assert!(proxy_from_config(&core).unwrap().is_none());

        core.network.proxy = Some(String::new());
        assert_eq!(core.proxy_setting(), ProxySetting::Disabled);
        assert!(proxy_from_config(&core).unwrap().is_none());

        core.network.proxy = Some("http://127.0.0.1:8080".to_string());
        assert!(proxy_from_config(&core).unwrap().is_some());
    }

    #[test]
    fn validates_hub_paths() {
        assert_eq!(
            validated_hub_path("weights/model.bin").unwrap().as_deref(),
            Some("weights/model.bin")
        );
        assert_eq!(
            validated_hub_path("/weights/model.bin").unwrap().as_deref(),
            Some("weights/model.bin")
        );
        assert!(validated_hub_path("").unwrap().is_none());
        assert!(validated_hub_path("../escape.bin").is_err());
        assert!(validated_hub_path("..\\..\\escape.bin").is_err());
        assert!(validated_hub_path("C:/Windows/System32/evil.dll").is_err());
    }

    #[test]
    fn strips_unknown_headers_for_cross_origin_redirects() {
        let request = RequestOptions {
            headers: vec![
                Header::new("X-Company-Secret", "secret").unwrap(),
                Header::new("Accept-Language", "en").unwrap(),
            ],
            auth: Some(Auth::bearer("token")),
            ..RequestOptions::default()
        };
        let stripped = strip_credentials(&request);
        assert!(stripped.auth.is_none());
        assert!(
            stripped
                .headers
                .iter()
                .all(|header| header.name != "X-Company-Secret")
        );
        assert!(
            stripped
                .headers
                .iter()
                .any(|header| header.name == "Accept-Language")
        );
    }

    #[test]
    fn strips_credentials_for_cross_origin_redirects() {
        let request = RequestOptions {
            headers: vec![
                Header::new("Private-Token", "secret").unwrap(),
                Header::new("Accept-Language", "en").unwrap(),
            ],
            auth: Some(Auth::Header(
                Header::new("X-Custom-Secret", "secret").unwrap(),
            )),
            ..RequestOptions::default()
        };
        let stripped = strip_credentials(&request);
        assert!(stripped.auth.is_none());
        assert!(
            stripped
                .headers
                .iter()
                .all(|header| header.name != "Private-Token")
        );
        assert!(
            stripped
                .headers
                .iter()
                .any(|header| header.name == "Accept-Language")
        );
    }

    #[test]
    fn parses_hub_pagination_links() {
        let base =
            Url::parse("https://huggingface.co/api/models/org/repo/tree/main?recursive=true")
                .unwrap();
        let next = next_page_url(
            &base,
            "<https://huggingface.co/api/models/org/repo/tree/main?cursor=abc>; rel=\"next\", \
             <https://huggingface.co/api/models/org/repo/tree/main?cursor=prev>; rel=\"prev\"",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            next.as_str(),
            "https://huggingface.co/api/models/org/repo/tree/main?cursor=abc"
        );
        assert!(
            next_page_url(&base, "<https://evil.example/page2>; rel=\"next\"").is_err(),
            "cross-origin pagination must be rejected"
        );
        assert!(
            next_page_url(&base, "<https://huggingface.co/prev>; rel=\"prev\"")
                .unwrap()
                .is_none()
        );
        assert!(next_page_url(&base, "not a link header").unwrap().is_none());
    }

    async fn spawn_paginated_tree_server() -> (Url, std::sync::Arc<std::sync::atomic::AtomicUsize>)
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = Url::parse(&format!("http://{addr}")).unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_for_task = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                hits_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (body, link) = if request.contains("cursor=page2") {
                    (
                        r#"[{"type":"file","path":"sub/b.bin","size":2,"oid":"def"}]"#,
                        String::new(),
                    )
                } else {
                    (
                        r#"[{"type":"file","path":"a.bin","size":1,"oid":"abc"},
                            {"type":"directory","path":"sub"}]"#,
                        format!(
                            "Link: <http://{addr}/api/models/org/repo/tree/main?cursor=page2>; rel=\"next\"\r\n"
                        ),
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{body}",
                    body.len(),
                    link
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (endpoint, hits)
    }

    #[tokio::test]
    async fn follows_hub_tree_pagination() {
        let (endpoint, hits) = spawn_paginated_tree_server().await;
        let hub = HubConfig::builder()
            .hf_endpoint(endpoint.to_string())
            .build();
        let client = HubClient::new(&CoreConfig::default(), &hub).unwrap();
        let entries = client
            .hf_tree(
                "org/repo",
                HubRepoType::Model,
                "main",
                &RequestOptions::default(),
            )
            .await
            .unwrap();
        let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(paths, vec!["a.bin", "sub/b.bin"]);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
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
        Url::parse(&format!("http://{addr}/api/models/org/repo")).unwrap()
    }

    #[tokio::test]
    async fn rejects_oversized_metadata_before_buffering_it() {
        let url = spawn_oversized_server().await;
        let mut core = CoreConfig::default();
        core.network.timeout_secs = 1;
        let client = HubClient::new(&core, &HubConfig::default()).unwrap();
        let error = client
            .get_json_limited::<serde_json::Value>(url, &RequestOptions::default(), 64)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("too large"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "xet")]
    #[test]
    fn xet_settings_follow_the_http_network_configuration() {
        let core = CoreConfig::default();
        let settings = xet_settings_for(&core);
        assert!(settings.compatible);
        assert_eq!(settings.connect_timeout, Duration::from_secs(15));
        assert_eq!(settings.read_timeout, Duration::from_secs(60));

        let mut proxied = CoreConfig::default();
        proxied.network.proxy = Some("http://127.0.0.1:8080".to_string());
        assert!(!xet_settings_for(&proxied).compatible);

        let mut disabled = CoreConfig::default();
        disabled.network.proxy = Some(String::new());
        assert!(!xet_settings_for(&disabled).compatible);

        let mut no_proxy = CoreConfig::default();
        no_proxy.network.no_proxy = Some("localhost".to_string());
        assert!(!xet_settings_for(&no_proxy).compatible);

        let mut custom_ca = CoreConfig::default();
        custom_ca.network.ca_certificate = Some(PathBuf::from("ca.pem"));
        assert!(!xet_settings_for(&custom_ca).compatible);

        let mut timeouts = CoreConfig::default();
        timeouts.network.connect_timeout_secs = 7;
        timeouts.network.timeout_secs = 11;
        let settings = xet_settings_for(&timeouts);
        assert_eq!(settings.connect_timeout, Duration::from_secs(7));
        assert_eq!(settings.read_timeout, Duration::from_secs(11));
    }

    #[test]
    fn follows_endpoint_and_cache_cells() {
        let core = ConfigCell::new(CoreConfig::default());
        let hub = ConfigCell::new(
            HubConfig::builder()
                .hf_endpoint("https://hf.example")
                .hf_cache(PathBuf::from("first"))
                .build(),
        );
        let client = HubClient::with_config_cells(core, hub.clone()).unwrap();
        assert_eq!(client.live_hf_endpoint().host_str(), Some("hf.example"));
        assert_eq!(
            client.cache_repo_dir(HubProvider::HuggingFace, "org/repo", HubRepoType::Model),
            PathBuf::from("first").join("models--org--repo")
        );

        hub.store(
            1,
            HubConfig::builder()
                .hf_endpoint("https://hf2.example")
                .hf_cache(PathBuf::from("second"))
                .build(),
        );
        assert_eq!(client.live_hf_endpoint().host_str(), Some("hf2.example"));
        assert_eq!(
            client.cache_repo_dir(HubProvider::HuggingFace, "org/repo", HubRepoType::Model),
            PathBuf::from("second").join("models--org--repo")
        );
    }

    #[test]
    fn builds_cache_dirs() {
        let hub = HubConfig::builder()
            .hf_cache(PathBuf::from("cache"))
            .build();
        let client = HubClient::new(&CoreConfig::default(), &hub).unwrap();
        assert_eq!(
            client.cache_repo_dir(HubProvider::HuggingFace, "org/repo", HubRepoType::Model),
            PathBuf::from("cache").join("models--org--repo")
        );
    }
}
