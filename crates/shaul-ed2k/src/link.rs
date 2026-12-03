//! Parsing of `ed2k://` file, server and server-list links.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;

use thiserror::Error;

use crate::hash::{AichHash, Ed2kHash, HashError, MAX_FILE_SIZE, PART_SIZE, part_count};

/// Protocol identifier stored in `ResourceKind::Custom`.
pub const PROTOCOL: &str = "ed2k";

/// A parsed `ed2k://` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ed2kLink {
    /// A file link that can be downloaded.
    File(Ed2kFile),
    /// A single server link, accepted by the `add-server` command.
    Server(Ed2kServer),
    /// A remote server-list link. Downloads do not accept these.
    ServerList(String),
}

/// A parsed `ed2k://|file|...` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ed2kFile {
    /// Decoded file name from the link, before path sanitization.
    pub name: String,
    /// File size in bytes.
    pub size: u64,
    /// ED2K file hash (MD4).
    pub hash: Ed2kHash,
    /// Optional AICH root hash.
    pub aich: Option<AichHash>,
    /// Optional MD4 part hashes carried by a `p=` field.
    pub part_hashes: Vec<Ed2kHash>,
    /// Optional initial peer addresses carried by a `sources,` field.
    pub sources: Vec<SocketAddrV4>,
}

/// A parsed `ed2k://|server|...|...|/` link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ed2kServer {
    /// Server address and port.
    pub address: SocketAddrV4,
}

/// Errors produced while parsing `ed2k://` links.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkError {
    /// The input did not start with the `ed2k://` scheme.
    #[error("not an ed2k link")]
    NotEd2k,
    /// The link was structurally invalid.
    #[error("malformed ed2k link: {0}")]
    Malformed(String),
    /// The link type is not supported.
    #[error("unsupported ed2k link type: {0}")]
    UnsupportedType(String),
    /// A hash field was malformed.
    #[error("invalid hash in ed2k link: {0}")]
    Hash(#[from] HashError),
    /// An IPv6 address appeared in a protocol that is IPv4-only in this
    /// implementation.
    #[error("IPv6 is not supported in ed2k links: {0}")]
    Ipv6Unsupported(String),
}

/// Parses an `ed2k://` link into its file, server or server-list form.
pub fn parse(raw: &str) -> Result<Ed2kLink, LinkError> {
    let trimmed = raw.trim();
    let Some(prefix) = trimmed.get(..7) else {
        return Err(LinkError::NotEd2k);
    };
    if !prefix.eq_ignore_ascii_case("ed2k://") {
        return Err(LinkError::NotEd2k);
    }
    let rest = &trimmed[7..];
    let tokens: Vec<&str> = rest.split('|').collect();

    let mut start = 0;
    while start < tokens.len() && tokens[start].is_empty() {
        start += 1;
    }
    let mut end = tokens.len();
    while end > start && (tokens[end - 1].is_empty() || tokens[end - 1] == "/") {
        end -= 1;
    }
    if start == end {
        return Err(LinkError::Malformed("link has no fields".to_string()));
    }

    let tokens = &tokens[start..end];
    let link_type = tokens[0];
    if link_type.eq_ignore_ascii_case("file") {
        parse_file(tokens)
    } else if link_type.eq_ignore_ascii_case("server") {
        parse_server(tokens)
    } else if link_type.eq_ignore_ascii_case("serverlist") {
        parse_server_list(tokens)
    } else {
        Err(LinkError::UnsupportedType(link_type.to_string()))
    }
}

fn parse_file(tokens: &[&str]) -> Result<Ed2kLink, LinkError> {
    if tokens.len() < 4 {
        return Err(LinkError::Malformed(
            "file link needs a name, size and hash".to_string(),
        ));
    }

    let name = percent_encoding::percent_decode_str(tokens[1])
        .decode_utf8_lossy()
        .into_owned();
    let size = tokens[2]
        .parse::<u64>()
        .map_err(|_| LinkError::Malformed(format!("invalid file size {:?}", tokens[2])))?;
    if size > MAX_FILE_SIZE {
        return Err(LinkError::Malformed(format!(
            "file size {size} exceeds the ED2K maximum {MAX_FILE_SIZE}"
        )));
    }
    let hash = Ed2kHash::from_hex(tokens[3])?;

    let mut aich = None;
    let mut part_hashes = Vec::new();
    let mut saw_part_hashes = false;
    let mut sources = Vec::new();

    for field in &tokens[4..] {
        if field.is_empty() || *field == "/" {
            continue;
        }
        if let Some(value) = field.strip_prefix("sources,") {
            sources.extend(parse_sources(value)?);
            continue;
        }
        if let Some((key, value)) = field.split_once('=') {
            if key.eq_ignore_ascii_case("h") {
                aich = Some(AichHash::from_base32(value)?);
            } else if key.eq_ignore_ascii_case("p") {
                part_hashes = parse_part_hashes(value)?;
                saw_part_hashes = true;
            } else if key.eq_ignore_ascii_case("s") {
                tracing::warn!(field = %field, "ignoring ed2k HTTP mirror field");
            } else {
                tracing::warn!(field = %field, "ignoring unknown ed2k link field");
            }
        } else {
            tracing::warn!(field = %field, "ignoring unknown ed2k link field");
        }
    }

    if saw_part_hashes {
        part_hashes = normalize_part_hashes(part_hashes, size)?;
    }

    Ok(Ed2kLink::File(Ed2kFile {
        name,
        size,
        hash,
        aich,
        part_hashes,
        sources,
    }))
}

fn parse_part_hashes(value: &str) -> Result<Vec<Ed2kHash>, LinkError> {
    if value.is_empty() {
        return Err(LinkError::Malformed("empty part hash list".to_string()));
    }
    value
        .split(':')
        .map(|part| Ed2kHash::from_hex(part).map_err(LinkError::from))
        .collect()
}

/// Accepts both the eMule "Red" part count and the older "Blue" count for
/// exact multiples, adding the missing empty-part hash for the latter.
fn normalize_part_hashes(mut hashes: Vec<Ed2kHash>, size: u64) -> Result<Vec<Ed2kHash>, LinkError> {
    let red = part_count(size);
    let blue = size.div_ceil(PART_SIZE);
    if hashes.len() as u64 == red {
        return Ok(hashes);
    }
    if size > 0 && hashes.len() as u64 == blue && red == blue + 1 {
        hashes.push(Ed2kHash::md4_empty());
        return Ok(hashes);
    }
    Err(LinkError::Malformed(format!(
        "part hash count {} does not match file size {size} (expected {red})",
        hashes.len()
    )))
}

fn parse_sources(value: &str) -> Result<Vec<SocketAddrV4>, LinkError> {
    if value.is_empty() {
        return Err(LinkError::Malformed("empty source list".to_string()));
    }
    value.split(',').map(parse_source).collect()
}

fn parse_source(token: &str) -> Result<SocketAddrV4, LinkError> {
    if token.is_empty() {
        return Err(LinkError::Malformed("empty source address".to_string()));
    }
    if token.starts_with('[') || token.matches(':').count() > 1 {
        return Err(LinkError::Ipv6Unsupported(token.to_string()));
    }
    let address = SocketAddrV4::from_str(token)
        .map_err(|_| LinkError::Malformed(format!("invalid source address {token:?}")))?;
    if address.port() == 0 {
        return Err(LinkError::Malformed(format!(
            "invalid source port in {token:?}"
        )));
    }
    Ok(address)
}

fn parse_server(tokens: &[&str]) -> Result<Ed2kLink, LinkError> {
    if tokens.len() < 3 {
        return Err(LinkError::Malformed(
            "server link needs an address and a port".to_string(),
        ));
    }
    let ip = parse_ipv4(tokens[1])?;
    let port = tokens[2]
        .parse::<u16>()
        .map_err(|_| LinkError::Malformed(format!("invalid server port {:?}", tokens[2])))?;
    if port == 0 {
        return Err(LinkError::Malformed(
            "server port must not be zero".to_string(),
        ));
    }
    Ok(Ed2kLink::Server(Ed2kServer {
        address: SocketAddrV4::new(ip, port),
    }))
}

fn parse_ipv4(raw: &str) -> Result<Ipv4Addr, LinkError> {
    if raw.starts_with('[') || raw.contains(':') {
        return Err(LinkError::Ipv6Unsupported(raw.to_string()));
    }
    Ipv4Addr::from_str(raw)
        .map_err(|_| LinkError::Malformed(format!("invalid IPv4 address {raw:?}")))
}

fn parse_server_list(tokens: &[&str]) -> Result<Ed2kLink, LinkError> {
    if tokens.len() < 2 || tokens[1].is_empty() {
        return Err(LinkError::Malformed(
            "server-list link needs a URL".to_string(),
        ));
    }
    Ok(Ed2kLink::ServerList(tokens[1].to_string()))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;
    use crate::hash::{Ed2kHash, MAX_FILE_SIZE, PART_SIZE};

    const HASH: &str = "0123456789abcdef0123456789abcdef";
    const PART_HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PART_HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn file(link: Ed2kLink) -> Ed2kFile {
        match link {
            Ed2kLink::File(file) => file,
            other => panic!("expected a file link, got {other:?}"),
        }
    }

    #[test]
    fn rejects_sizes_above_the_part_limit() {
        let max = format!("ed2k://|file|max.bin|{MAX_FILE_SIZE}|{HASH}|/");
        assert_eq!(file(parse(&max).unwrap()).size, MAX_FILE_SIZE);

        let too_large = format!("ed2k://|file|huge.bin|{}|{HASH}|/", MAX_FILE_SIZE + 1);
        assert!(matches!(parse(&too_large), Err(LinkError::Malformed(_))));
    }

    #[test]
    fn parses_basic_file_link() {
        let link = parse(&format!("ed2k://|file|example.bin|1048576|{HASH}|/")).unwrap();
        let file = file(link);
        assert_eq!(file.name, "example.bin");
        assert_eq!(file.size, 1_048_576);
        assert_eq!(file.hash, Ed2kHash::from_hex(HASH).unwrap());
        assert!(file.aich.is_none());
        assert!(file.part_hashes.is_empty());
        assert!(file.sources.is_empty());
    }

    #[test]
    fn decodes_percent_encoded_file_names() {
        let link = parse(&format!(
            "ed2k://|file|%E4%BD%A0%E5%A5%BD%20world.bin|5|{HASH}|/"
        ))
        .unwrap();
        assert_eq!(file(link).name, "你好 world.bin");
    }

    #[test]
    fn accepts_uppercase_scheme_and_type() {
        let link = parse(&format!("ED2K://|FILE|example.bin|1|{HASH}|/")).unwrap();
        assert_eq!(file(link).name, "example.bin");
    }

    #[test]
    fn parses_aich_root_in_either_case() {
        let upper = "A2NWOTYURUU3P3GCUB6KCNW3FTYYELQB";
        let expected = crate::hash::AichHash::from_base32(upper).unwrap();
        let link = parse(&format!("ed2k://|file|example.bin|1|{HASH}|h={upper}|/")).unwrap();
        assert_eq!(file(link).aich, Some(expected));

        let link = parse(&format!(
            "ed2k://|file|example.bin|1|{HASH}|h={}|/",
            upper.to_ascii_lowercase()
        ))
        .unwrap();
        assert_eq!(file(link).aich, Some(expected));
    }

    #[test]
    fn parses_red_part_hash_count_for_exact_multiple() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|{PART_SIZE}|{HASH}|p={PART_HASH_A}:{PART_HASH_B}|/"
        ))
        .unwrap();
        let file = file(link);
        assert_eq!(
            file.part_hashes,
            vec![
                Ed2kHash::from_hex(PART_HASH_A).unwrap(),
                Ed2kHash::from_hex(PART_HASH_B).unwrap()
            ]
        );
    }

    #[test]
    fn appends_empty_part_hash_for_blue_style_part_hashes() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|{PART_SIZE}|{HASH}|p={PART_HASH_A}|/"
        ))
        .unwrap();
        let file = file(link);
        assert_eq!(file.part_hashes.len(), 2);
        assert_eq!(
            file.part_hashes[0],
            Ed2kHash::from_hex(PART_HASH_A).unwrap()
        );
        assert_eq!(
            file.part_hashes[1].to_hex(),
            "31d6cfe0d16ae931b73c59d7e0c089c0"
        );
    }

    #[test]
    fn rejects_part_hash_counts_that_match_no_variant() {
        let link = format!("ed2k://|file|example.bin|10|{HASH}|p={PART_HASH_A}:{PART_HASH_B}|/");
        assert!(parse(&link).is_err());
    }

    #[test]
    fn parses_sources_field() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|1|{HASH}|sources,1.2.3.4:4662,5.6.7.8:5000|/"
        ))
        .unwrap();
        assert_eq!(
            file(link).sources,
            vec![
                SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 4662),
                SocketAddrV4::new(Ipv4Addr::new(5, 6, 7, 8), 5000)
            ]
        );
    }

    #[test]
    fn parses_sources_after_the_trailing_separator() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|1|{HASH}|/|sources,1.2.3.4:4662|/"
        ))
        .unwrap();
        assert_eq!(
            file(link).sources,
            vec![SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 4662)]
        );
    }

    #[test]
    fn ignores_http_mirror_fields() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|1|{HASH}|s=https://example.com/mirror|/"
        ))
        .unwrap();
        assert_eq!(file(link).name, "example.bin");
    }

    #[test]
    fn rejects_ipv6_sources() {
        let link = format!("ed2k://|file|example.bin|1|{HASH}|sources,[2001:db8::1]:4662|/");
        assert!(matches!(parse(&link), Err(LinkError::Ipv6Unsupported(_))));
    }

    #[test]
    fn parses_server_link() {
        let link = parse("ed2k://|server|176.123.5.89|4661|/").unwrap();
        assert_eq!(
            link,
            Ed2kLink::Server(Ed2kServer {
                address: SocketAddrV4::new(Ipv4Addr::new(176, 123, 5, 89), 4661)
            })
        );
    }

    #[test]
    fn rejects_ipv6_server_links() {
        let link = "ed2k://|server|[2001:db8::1]|4661|/";
        assert!(matches!(parse(link), Err(LinkError::Ipv6Unsupported(_))));
    }

    #[test]
    fn parses_server_list_link() {
        let link = parse("ed2k://|serverlist|https://upd.emule-security.org/server.met|/").unwrap();
        assert_eq!(
            link,
            Ed2kLink::ServerList("https://upd.emule-security.org/server.met".to_string())
        );
    }

    #[test]
    fn parses_files_larger_than_four_gib() {
        let link = parse(&format!("ed2k://|file|large.iso|5000000000|{HASH}|/")).unwrap();
        assert_eq!(file(link).size, 5_000_000_000);
    }

    #[test]
    fn rejects_non_ed2k_and_malformed_links() {
        assert!(matches!(
            parse("https://example.com"),
            Err(LinkError::NotEd2k)
        ));
        assert!(parse("ed2k://|file|name|not-a-size|0123456789abcdef0123456789abcdef|/").is_err());
        assert!(parse("ed2k://|file|name|1|zzz|/").is_err());
        assert!(parse("ed2k://|file|name|1|/").is_err());
        assert!(parse("ed2k://|server|not-an-ip|4661|/").is_err());
        assert!(parse("ed2k://|server|1.2.3.4|0|/").is_err());
        assert!(parse("ed2k://|server|1.2.3.4|99999|/").is_err());
        assert!(matches!(
            parse("ed2k://|nodeslist|https://example.com/nodes.dat|/"),
            Err(LinkError::UnsupportedType(_))
        ));
    }

    #[test]
    fn ignores_unknown_optional_fields() {
        let link = parse(&format!(
            "ed2k://|file|example.bin|1|{HASH}|unknown=value|/"
        ))
        .unwrap();
        assert_eq!(file(link).name, "example.bin");
    }
}
