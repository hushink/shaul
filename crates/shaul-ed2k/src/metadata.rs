//! Decoding ED2K fields from a shaul resource's metadata map.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::FromStr;

use shaul_core::{Error, Result};

use crate::hash::{AichHash, Ed2kHash, MAX_FILE_SIZE, part_count};
use crate::parser::{META_AICH, META_HASH, META_NAME, META_PART_HASHES, META_SIZE, META_SOURCES};

/// ED2K fields decoded from a resource metadata map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ed2kMetadata {
    /// ED2K file hash.
    pub hash: Ed2kHash,
    /// File size in bytes.
    pub size: u64,
    /// Sanitized display name.
    pub name: String,
    /// Optional AICH root hash.
    pub aich: Option<AichHash>,
    /// Optional part hashes carried by the link.
    pub part_hashes: Vec<Ed2kHash>,
    /// Optional initial peer addresses carried by the link.
    pub sources: Vec<SocketAddr>,
}

/// Decodes and validates ED2K metadata written by the link parser.
pub fn parse_metadata(metadata: &BTreeMap<String, String>) -> Result<Ed2kMetadata> {
    let hash = Ed2kHash::from_hex(required(metadata, META_HASH)?)
        .map_err(|error| backend(format!("invalid ED2K hash: {error}")))?;

    let size_raw = required(metadata, META_SIZE)?;
    let size = size_raw
        .parse::<u64>()
        .map_err(|_| backend(format!("invalid ED2K file size: {size_raw:?}")))?;
    if size > MAX_FILE_SIZE {
        return Err(backend(format!(
            "ED2K file size {size} exceeds the protocol maximum {MAX_FILE_SIZE}"
        )));
    }

    let name = metadata
        .get(META_NAME)
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| hash.to_hex());

    let aich = match metadata.get(META_AICH) {
        Some(value) if !value.is_empty() => Some(
            AichHash::from_hex(value)
                .map_err(|error| backend(format!("invalid ED2K AICH hash: {error}")))?,
        ),
        _ => None,
    };

    let part_hashes = match metadata.get(META_PART_HASHES) {
        Some(value) if !value.is_empty() => value
            .split(':')
            .map(|part| {
                Ed2kHash::from_hex(part)
                    .map_err(|error| backend(format!("invalid ED2K part hash: {error}")))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    let expected = part_count(size);
    if !part_hashes.is_empty() && part_hashes.len() as u64 != expected {
        return Err(backend(format!(
            "ED2K metadata has {} part hashes, expected {expected}",
            part_hashes.len()
        )));
    }

    let sources = match metadata.get(META_SOURCES) {
        Some(value) if !value.is_empty() => value
            .split(',')
            .map(|source| {
                SocketAddr::from_str(source.trim())
                    .map_err(|_| backend(format!("invalid ED2K source address: {source:?}")))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
    };

    Ok(Ed2kMetadata {
        hash,
        size,
        name,
        aich,
        part_hashes,
        sources,
    })
}

fn required<'a>(metadata: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str> {
    metadata
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| backend(format!("missing ED2K metadata key: {key}")))
}

fn backend(message: String) -> Error {
    Error::Backend(message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::str::FromStr;

    use super::*;
    use crate::hash::{AichHash, Ed2kHash};

    fn base() -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                META_HASH.to_string(),
                "0123456789abcdef0123456789abcdef".to_string(),
            ),
            (META_SIZE.to_string(), "1234".to_string()),
            (META_NAME.to_string(), "sample.bin".to_string()),
        ])
    }

    #[test]
    fn parses_required_and_optional_fields() {
        let mut metadata = base();
        metadata.insert(
            META_AICH.to_string(),
            AichHash::from_base32("A2NWOTYURUU3P3GCUB6KCNW3FTYYELQB")
                .unwrap()
                .to_hex(),
        );
        metadata.insert(
            META_PART_HASHES.to_string(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        );
        metadata.insert(
            META_SOURCES.to_string(),
            "1.2.3.4:4662,5.6.7.8:5000".to_string(),
        );

        let parsed = parse_metadata(&metadata).unwrap();
        assert_eq!(
            parsed.hash,
            Ed2kHash::from_hex("0123456789abcdef0123456789abcdef").unwrap()
        );
        assert_eq!(parsed.size, 1234);
        assert_eq!(parsed.name, "sample.bin");
        assert!(parsed.aich.is_some());
        assert_eq!(parsed.part_hashes.len(), 1);
        assert_eq!(
            parsed.sources,
            vec![
                SocketAddr::from_str("1.2.3.4:4662").unwrap(),
                SocketAddr::from_str("5.6.7.8:5000").unwrap()
            ]
        );
    }

    #[test]
    fn parses_ipv6_sources() {
        let mut metadata = base();
        metadata.insert(
            META_SOURCES.to_string(),
            "[2001:db8::1]:4662,1.2.3.4:4662".to_string(),
        );
        let parsed = parse_metadata(&metadata).unwrap();
        assert_eq!(
            parsed.sources,
            vec![
                SocketAddr::from_str("[2001:db8::1]:4662").unwrap(),
                SocketAddr::from_str("1.2.3.4:4662").unwrap()
            ]
        );
    }

    #[test]
    fn defaults_name_to_the_hash_and_optionals_to_empty() {
        let mut metadata = base();
        metadata.remove(META_NAME);
        let parsed = parse_metadata(&metadata).unwrap();
        assert_eq!(parsed.name, parsed.hash.to_hex());
        assert!(parsed.aich.is_none());
        assert!(parsed.part_hashes.is_empty());
        assert!(parsed.sources.is_empty());
    }

    #[test]
    fn rejects_sizes_above_the_part_limit() {
        let mut metadata = base();
        metadata.insert(META_SIZE.to_string(), MAX_FILE_SIZE.to_string());
        assert!(parse_metadata(&metadata).is_ok());

        metadata.insert(META_SIZE.to_string(), (MAX_FILE_SIZE + 1).to_string());
        assert!(parse_metadata(&metadata).is_err());
    }

    #[test]
    fn rejects_missing_or_invalid_fields() {
        let mut metadata = base();
        metadata.remove(META_HASH);
        assert!(parse_metadata(&metadata).is_err());

        let mut metadata = base();
        metadata.insert(META_SIZE.to_string(), "not-a-size".to_string());
        assert!(parse_metadata(&metadata).is_err());

        let mut metadata = base();
        metadata.insert(META_PART_HASHES.to_string(), "zz".to_string());
        assert!(parse_metadata(&metadata).is_err());

        let mut metadata = base();
        metadata.insert(META_SOURCES.to_string(), "not-an-address".to_string());
        assert!(parse_metadata(&metadata).is_err());
    }
}
