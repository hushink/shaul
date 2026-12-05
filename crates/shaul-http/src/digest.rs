//! HTTP Digest authentication (RFC 7616).
//!
//! Only `qop=auth` is supported; `auth-int` requires request-body hashes and
//! is not used by download servers. NTLM/Negotiate are connection-oriented
//! and intentionally not handled here.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use http::header::{HeaderMap, WWW_AUTHENTICATE};
use md5::Md5;
use reqwest::Method;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl Algorithm {
    fn base(self) -> Self {
        match self {
            Self::Md5Sess => Self::Md5,
            Self::Sha256Sess => Self::Sha256,
            other => other,
        }
    }

    fn is_session(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }
}

fn hash(algorithm: Algorithm, data: &str) -> String {
    match algorithm.base() {
        Algorithm::Md5 | Algorithm::Md5Sess => hex::encode(Md5::digest(data.as_bytes())),
        Algorithm::Sha256 | Algorithm::Sha256Sess => hex::encode(Sha256::digest(data.as_bytes())),
    }
}

/// A parsed `WWW-Authenticate: Digest ...` challenge.
#[derive(Clone, Debug)]
pub(crate) struct Challenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    algorithm: Algorithm,
    qop: Option<String>,
}

impl Challenge {
    /// Returns the first Digest challenge on the response.
    pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Self> {
        headers
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .find_map(|value| Self::parse(value.to_str().ok()?))
    }

    fn parse(value: &str) -> Option<Self> {
        let (scheme, rest) = value.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("digest") {
            return None;
        }
        let params: HashMap<String, String> = parse_params(rest)
            .into_iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect();
        let realm = params.get("realm")?.clone();
        let nonce = params.get("nonce")?.clone();
        let algorithm = match params
            .get("algorithm")
            .map(|value| value.to_ascii_uppercase())
            .as_deref()
        {
            None | Some("MD5") => Algorithm::Md5,
            Some("MD5-SESS") => Algorithm::Md5Sess,
            Some("SHA-256") => Algorithm::Sha256,
            Some("SHA-256-SESS") => Algorithm::Sha256Sess,
            _ => return None,
        };
        let qop = match params.get("qop") {
            None => None,
            Some(value) => {
                let has_auth = value
                    .split(',')
                    .map(str::trim)
                    .any(|token| token.eq_ignore_ascii_case("auth"));
                if !has_auth {
                    return None;
                }
                Some("auth".to_string())
            }
        };
        Some(Self {
            realm,
            nonce,
            opaque: params.get("opaque").cloned(),
            algorithm,
            qop,
        })
    }
}

/// Parses the `key=value` list of a Digest challenge, honouring quoted values.
fn parse_params(input: &str) -> Vec<(String, String)> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut params = Vec::new();
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index] == b',' || bytes[index].is_ascii_whitespace()) {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && bytes[index] != b',' {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            break;
        }
        let key = input[key_start..index].trim().to_string();
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value = if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            let mut value = String::new();
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' if index + 1 < bytes.len() => {
                        value.push(bytes[index + 1] as char);
                        index += 2;
                    }
                    b'"' => {
                        index += 1;
                        break;
                    }
                    byte => {
                        value.push(byte as char);
                        index += 1;
                    }
                }
            }
            value
        } else {
            let start = index;
            while index < bytes.len() && bytes[index] != b',' {
                index += 1;
            }
            input[start..index].trim().to_string()
        };
        params.push((key, value));
    }
    params
}

/// Per-host Digest state shared by every request of a task.
pub(crate) struct DigestAuth {
    username: String,
    password: String,
    realm: String,
    nonce: String,
    opaque: Option<String>,
    algorithm: Algorithm,
    qop: Option<String>,
    cnonce: String,
    nc: AtomicU32,
}

impl DigestAuth {
    pub(crate) fn new(challenge: Challenge, username: String, password: String) -> Self {
        Self::with_cnonce(
            challenge,
            username,
            password,
            Uuid::new_v4().simple().to_string(),
        )
    }

    fn with_cnonce(
        challenge: Challenge,
        username: String,
        password: String,
        cnonce: String,
    ) -> Self {
        Self {
            username,
            password,
            realm: challenge.realm,
            nonce: challenge.nonce,
            opaque: challenge.opaque,
            algorithm: challenge.algorithm,
            qop: challenge.qop,
            cnonce,
            nc: AtomicU32::new(0),
        }
    }

    pub(crate) fn username(&self) -> &str {
        &self.username
    }

    /// Builds the `Authorization: Digest ...` value for one request and
    /// increments the nonce count.
    pub(crate) fn authorization(&self, method: &Method, uri: &str) -> String {
        let algorithm = self.algorithm;
        let mut ha1 = hash(
            algorithm,
            &format!("{}:{}:{}", self.username, self.realm, self.password),
        );
        if algorithm.is_session() {
            ha1 = hash(algorithm, &format!("{ha1}:{}:{}", self.nonce, self.cnonce));
        }
        let ha2 = hash(algorithm, &format!("{}:{uri}", method.as_str()));
        let nc = self.nc.fetch_add(1, Ordering::SeqCst) + 1;
        let nc = format!("{nc:08x}");
        let response = match &self.qop {
            Some(qop) => hash(
                algorithm,
                &format!("{ha1}:{}:{nc}:{}:{qop}:{ha2}", self.nonce, self.cnonce),
            ),
            None => hash(algorithm, &format!("{ha1}:{}:{ha2}", self.nonce)),
        };
        let mut header = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\", algorithm={}",
            quote(&self.username),
            quote(&self.realm),
            quote(&self.nonce),
            quote(uri),
            response,
            algorithm.name()
        );
        if let Some(qop) = &self.qop {
            header.push_str(&format!(
                ", qop={qop}, nc={nc}, cnonce=\"{}\"",
                quote(&self.cnonce)
            ));
        }
        if let Some(opaque) = &self.opaque {
            header.push_str(&format!(", opaque=\"{}\"", quote(opaque)));
        }
        header
    }
}

fn quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn challenge(value: &str) -> Challenge {
        Challenge::parse(value).unwrap()
    }

    #[test]
    fn parses_a_digest_challenge() {
        let parsed = challenge(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        );
        assert_eq!(parsed.realm, "testrealm@host.com");
        assert_eq!(parsed.qop.as_deref(), Some("auth"));
        assert_eq!(parsed.algorithm, Algorithm::Md5);
        assert!(parsed.opaque.is_some());
        assert!(Challenge::parse("Basic realm=\"x\"").is_none());
    }

    #[test]
    fn parses_headers_with_multiple_challenges() {
        let mut headers = HeaderMap::new();
        headers.append(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"basic\""),
        );
        headers.append(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Digest realm=\"d\", nonce=\"n\", qop=\"auth\""),
        );
        let parsed = Challenge::from_headers(&headers).unwrap();
        assert_eq!(parsed.realm, "d");
    }

    #[test]
    fn matches_the_rfc_2617_md5_vector() {
        let auth = DigestAuth::with_cnonce(
            challenge(
                "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
                 nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
                 opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
            ),
            "Mufasa".to_string(),
            "Circle Of Life".to_string(),
            "0a4f113b".to_string(),
        );
        let header = auth.authorization(&Method::GET, "/dir/index.html");
        assert!(
            header.contains("response=\"6629fae49393a05397450978507c4ef1\""),
            "{header}"
        );
        assert!(header.contains("nc=00000001"));
        assert!(header.contains("qop=auth"));
    }

    #[test]
    fn matches_the_rfc_7616_sha256_vector() {
        let auth = DigestAuth::with_cnonce(
            challenge(
                "Digest realm=\"http-auth@example.org\", qop=\"auth\", \
                 nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", \
                 algorithm=SHA-256",
            ),
            "Mufasa".to_string(),
            "Circle of Life".to_string(),
            "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ".to_string(),
        );
        let header = auth.authorization(&Method::GET, "/dir/index.html");
        assert!(
            header.contains(
                "response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""
            ),
            "{header}"
        );
        assert!(header.contains("algorithm=SHA-256"));
    }

    #[test]
    fn increments_the_nonce_count() {
        let auth = DigestAuth::with_cnonce(
            challenge("Digest realm=\"r\", nonce=\"n\", qop=\"auth\""),
            "u".to_string(),
            "p".to_string(),
            "c".to_string(),
        );
        let first = auth.authorization(&Method::GET, "/");
        let second = auth.authorization(&Method::GET, "/");
        assert!(first.contains("nc=00000001"));
        assert!(second.contains("nc=00000002"));
        assert_ne!(
            first.split("response=\"").nth(1),
            second.split("response=\"").nth(1)
        );
    }

    #[test]
    fn rejects_qop_auth_int_only() {
        assert!(Challenge::parse("Digest realm=\"r\", nonce=\"n\", qop=\"auth-int\"").is_none());
    }
}
