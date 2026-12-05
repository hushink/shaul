//! Route definitions.

use crate::fault::Fault;

/// Digest challenge published by a route.
#[derive(Clone, Debug)]
pub(crate) struct DigestConfig {
    pub(crate) realm: String,
    pub(crate) nonce: String,
}

/// Description of one path served by [`TestServer`](crate::TestServer).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Route {
    pub(crate) path: String,
    pub(crate) len: u64,
    pub(crate) seed: u8,
    pub(crate) body: Option<Vec<u8>>,
    pub(crate) content_type: Option<String>,
    pub(crate) etag: Option<String>,
    pub(crate) weak_etag: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) range_support: bool,
    pub(crate) faults: Vec<Fault>,
    pub(crate) digest: Option<DigestConfig>,
}

impl Route {
    /// Serves `len` deterministic bytes at `path`.
    pub fn new(path: impl Into<String>, len: u64) -> Self {
        Self {
            path: path.into(),
            len,
            seed: 0,
            body: None,
            content_type: None,
            etag: None,
            weak_etag: None,
            last_modified: None,
            range_support: true,
            faults: Vec::new(),
            digest: None,
        }
    }

    /// Serves a fixed text body at `path` with `text/plain` content type.
    pub fn text(path: impl Into<String>, text: impl Into<String>) -> Self {
        let body = text.into().into_bytes();
        let mut route = Self::new(path, body.len() as u64);
        route.body = Some(body);
        route.content_type = Some("text/plain; charset=utf-8".to_string());
        route
    }

    /// Serves a fixed byte body at `path`.
    pub fn bytes(path: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        let body = body.into();
        let mut route = Self::new(path, body.len() as u64);
        route.body = Some(body);
        route
    }

    /// Overrides the `Content-Type` response header.
    #[must_use]
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Challenges requests with a Digest `WWW-Authenticate` header unless they
    /// already carry an `Authorization: Digest ...` credential.
    #[must_use]
    pub fn require_digest(mut self, realm: impl Into<String>, nonce: impl Into<String>) -> Self {
        self.digest = Some(DigestConfig {
            realm: realm.into(),
            nonce: nonce.into(),
        });
        self
    }

    /// Selects the content seed.
    #[must_use]
    pub fn seed(mut self, seed: u8) -> Self {
        self.seed = seed;
        self
    }

    /// Publishes a strong `ETag` for conditional and `If-Range` requests.
    #[must_use]
    pub fn etag(mut self, etag: impl Into<String>) -> Self {
        self.etag = Some(normalize_tag(&etag.into()));
        self.weak_etag = None;
        self
    }

    /// Publishes a weak `ETag`. Weak validators never satisfy `If-Range`.
    #[must_use]
    pub fn weak_etag(mut self, etag: impl Into<String>) -> Self {
        self.weak_etag = Some(normalize_tag(&etag.into()));
        self.etag = None;
        self
    }

    /// Publishes a `Last-Modified` value.
    #[must_use]
    pub fn last_modified(mut self, value: impl Into<String>) -> Self {
        self.last_modified = Some(value.into());
        self
    }

    /// Ignores `Range` headers and always serves the full body with `200 OK`.
    #[must_use]
    pub fn no_range(mut self) -> Self {
        self.range_support = false;
        self
    }

    /// Appends a fault. Faults are evaluated in insertion order.
    #[must_use]
    pub fn fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }

    pub(crate) fn strong_tag(&self) -> Option<String> {
        if self.weak_etag.is_some() {
            return None;
        }
        Some(
            self.etag
                .clone()
                .unwrap_or_else(|| format!("\"shaul-{:x}-{}\"", self.len, self.seed)),
        )
    }

    pub(crate) fn weak_tag(&self) -> Option<&str> {
        self.weak_etag.as_deref()
    }
}

fn normalize_tag(value: &str) -> String {
    if value.starts_with('"') || value.starts_with("W/") {
        value.to_string()
    } else {
        format!("\"{value}\"")
    }
}
