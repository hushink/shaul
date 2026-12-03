//! Link parser that turns ED2K file links into shaul resources.

use std::collections::BTreeMap;

use async_trait::async_trait;
use shaul_core::{
    Error, Link, LinkParser, ParseOptions, Resource, ResourceKind, Result, sanitize_file_name,
};

use crate::link::{self, Ed2kLink, PROTOCOL};

/// Metadata key holding the ED2K file hash as lowercase hexadecimal.
pub const META_HASH: &str = "ed2k.hash";
/// Metadata key holding the file size in bytes as decimal text.
pub const META_SIZE: &str = "ed2k.size";
/// Metadata key holding the sanitized display file name.
pub const META_NAME: &str = "ed2k.name";
/// Metadata key holding the AICH root hash as lowercase hexadecimal.
pub const META_AICH: &str = "ed2k.aich";
/// Metadata key holding `p=` part hashes as colon-separated lowercase hex.
pub const META_PART_HASHES: &str = "ed2k.part_hashes";
/// Metadata key holding initial sources as comma-separated `ip:port` pairs.
pub const META_SOURCES: &str = "ed2k.sources";

/// Parser for `ed2k://` file links.
#[derive(Clone, Debug, Default)]
pub struct Ed2kParser;

/// Sanitizes a name that the link parser already percent-decoded.
///
/// `sanitize_file_name` percent-decodes its input again, so literal `%`
/// characters are escaped first to avoid decoding the name twice.
fn sanitize_decoded_name(name: &str) -> String {
    sanitize_file_name(&name.replace('%', "%25"))
}

#[async_trait]
impl LinkParser for Ed2kParser {
    fn name(&self) -> &'static str {
        "ed2k"
    }

    fn supports(&self, link: &Link) -> bool {
        link.as_str()
            .trim()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ed2k://"))
    }

    async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource> {
        if options.checksum.is_some() {
            return Err(Error::Config(
                "--checksum is not supported for ED2K tasks".to_string(),
            ));
        }

        let parsed =
            link::parse(link.as_str()).map_err(|error| Error::InvalidLink(error.to_string()))?;
        let file = match parsed {
            Ed2kLink::File(file) => file,
            Ed2kLink::Server(_) => {
                return Err(Error::InvalidLink(
                    "ed2k server links are not downloads; add them with `shaul ed2k add-server`"
                        .to_string(),
                ));
            }
            Ed2kLink::ServerList(_) => {
                return Err(Error::InvalidLink(
                    "ed2k server-list links are not downloads; update the server list through configuration"
                        .to_string(),
                ));
            }
        };

        let name = if file.name.trim().is_empty() {
            file.hash.to_hex()
        } else {
            sanitize_decoded_name(&file.name)
        };

        let mut metadata = BTreeMap::new();
        metadata.insert(META_HASH.to_string(), file.hash.to_hex());
        metadata.insert(META_SIZE.to_string(), file.size.to_string());
        metadata.insert(META_NAME.to_string(), name.clone());
        if let Some(aich) = file.aich {
            metadata.insert(META_AICH.to_string(), aich.to_hex());
        }
        if !file.part_hashes.is_empty() {
            let encoded = file
                .part_hashes
                .iter()
                .map(|hash| hash.to_hex())
                .collect::<Vec<_>>()
                .join(":");
            metadata.insert(META_PART_HASHES.to_string(), encoded);
        }
        if !file.sources.is_empty() {
            let encoded = file
                .sources
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            metadata.insert(META_SOURCES.to_string(), encoded);
        }

        Ok(Resource {
            kind: ResourceKind::Custom {
                protocol: PROTOCOL.to_string(),
            },
            name,
            files: Vec::new(),
            request: options.request.clone(),
            checksum: None,
            revision: None,
            metadata,
        })
    }
}

#[cfg(test)]
mod tests {
    use shaul_core::{Checksum, Link, ParseOptions, ResourceKind};

    use super::*;
    use crate::hash::{AichHash, PART_SIZE};

    const HASH: &str = "0123456789abcdef0123456789abcdef";
    const PART_HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PART_HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn parses_file_link_into_custom_resource() {
        let parser = Ed2kParser;
        let link = Link::new(format!("ed2k://|file|example.bin|1048576|{HASH}|/")).unwrap();
        assert!(parser.supports(&link));

        let resource = parser.parse(&link, &ParseOptions::default()).await.unwrap();
        assert_eq!(resource.name, "example.bin");
        assert!(resource.files.is_empty());
        assert!(matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == PROTOCOL
        ));
        assert_eq!(
            resource.metadata.get(META_HASH).map(String::as_str),
            Some(HASH)
        );
        assert_eq!(
            resource.metadata.get(META_SIZE).map(String::as_str),
            Some("1048576")
        );
        assert_eq!(
            resource.metadata.get(META_NAME).map(String::as_str),
            Some("example.bin")
        );
        assert!(!resource.metadata.contains_key(META_AICH));
        assert!(!resource.metadata.contains_key(META_PART_HASHES));
        assert!(!resource.metadata.contains_key(META_SOURCES));
    }

    #[tokio::test]
    async fn carries_aich_part_hashes_and_sources_in_metadata() {
        let parser = Ed2kParser;
        let aich = "A2NWOTYURUU3P3GCUB6KCNW3FTYYELQB";
        let link = Link::new(format!(
            "ed2k://|file|example.bin|{PART_SIZE}|{HASH}|h={aich}|p={PART_HASH_A}:{PART_HASH_B}|sources,1.2.3.4:4662,5.6.7.8:5000|/"
        ))
        .unwrap();

        let resource = parser.parse(&link, &ParseOptions::default()).await.unwrap();
        assert_eq!(
            resource.metadata.get(META_AICH).map(String::as_str),
            Some(AichHash::from_base32(aich).unwrap().to_hex().as_str())
        );
        assert_eq!(
            resource.metadata.get(META_PART_HASHES).map(String::as_str),
            Some(format!("{PART_HASH_A}:{PART_HASH_B}").as_str())
        );
        assert_eq!(
            resource.metadata.get(META_SOURCES).map(String::as_str),
            Some("1.2.3.4:4662,5.6.7.8:5000")
        );
    }

    #[tokio::test]
    async fn sanitizes_unsafe_file_names() {
        let parser = Ed2kParser;
        let link = Link::new(format!("ed2k://|file|%2E%2E%2Fevil%3F.bin|1|{HASH}|/")).unwrap();
        let resource = parser.parse(&link, &ParseOptions::default()).await.unwrap();
        assert!(!resource.name.contains('/'));
        assert!(!resource.name.contains('?'));
        assert!(!resource.name.is_empty());
        assert_eq!(
            resource.metadata.get(META_NAME).map(String::as_str),
            Some(resource.name.as_str())
        );
    }

    #[tokio::test]
    async fn falls_back_to_the_hash_for_an_empty_file_name() {
        let parser = Ed2kParser;
        let link = Link::new(format!("ed2k://|file||1|{HASH}|/")).unwrap();
        let resource = parser.parse(&link, &ParseOptions::default()).await.unwrap();
        assert_eq!(resource.name, HASH);
    }

    #[tokio::test]
    async fn rejects_server_and_server_list_links() {
        let parser = Ed2kParser;
        let link = Link::new("ed2k://|server|1.2.3.4|4661|/").unwrap();
        let error = parser
            .parse(&link, &ParseOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("add-server"), "{error}");

        let link = Link::new("ed2k://|serverlist|https://example.com/server.met|/").unwrap();
        let error = parser
            .parse(&link, &ParseOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("server-list"), "{error}");
    }

    #[tokio::test]
    async fn rejects_checksums_for_ed2k_tasks() {
        let parser = Ed2kParser;
        let link = Link::new(format!("ed2k://|file|example.bin|1|{HASH}|/")).unwrap();
        let options = ParseOptions {
            checksum: Some(
                Checksum::parse(
                    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                )
                .unwrap(),
            ),
            ..ParseOptions::default()
        };
        let error = parser.parse(&link, &options).await.unwrap_err();
        assert!(error.to_string().contains("--checksum"), "{error}");
    }

    #[test]
    fn supports_only_ed2k_links() {
        let parser = Ed2kParser;
        assert!(
            parser.supports(
                &Link::new("ed2k://|file|a|1|0123456789abcdef0123456789abcdef|/").unwrap()
            )
        );
        assert!(!parser.supports(&Link::new("https://example.com/file").unwrap()));
        assert!(!parser.supports(
            &Link::new("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567").unwrap()
        ));
    }
}
