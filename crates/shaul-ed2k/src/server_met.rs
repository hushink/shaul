//! Parsing of binary eMule `server.met` server lists.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;

use thiserror::Error;

/// One server entry read from a `server.met` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerEntry {
    /// IPv4 address and port of the server.
    pub address: SocketAddrV4,
    /// Display name from the `ST_SERVERNAME` tag, when present.
    pub name: Option<String>,
}

/// A server entry plus the optional TCP obfuscation port from `server.met`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerDetails {
    /// Address and display name.
    pub entry: ServerEntry,
    /// `ST_TCPPORTOBFUSCATION` value, when the server advertises one.
    pub obfuscation_port: Option<u16>,
}

/// Errors produced while parsing a `server.met` file.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerMetError {
    /// The file header is not `0xE0` (eMule) or `0x0E` (legacy).
    #[error("unsupported server.met header: 0x{0:02X}")]
    Header(u8),
    /// The file ended before a field or tag value was complete.
    #[error("server.met is truncated while reading {0}")]
    Truncated(&'static str),
    /// The declared server count cannot fit in the file.
    #[error("server.met declares too many servers: {0}")]
    TooManyServers(u32),
    /// A tag uses a value type whose length cannot be determined.
    #[error("unknown server.met tag type: 0x{0:02X}")]
    UnknownTagType(u8),
}

/// Parses the binary contents of a `server.met` file.
pub fn parse_server_met(bytes: &[u8]) -> Result<Vec<ServerEntry>, ServerMetError> {
    Ok(parse_server_met_details(bytes)?
        .into_iter()
        .map(|details| details.entry)
        .collect())
}

/// Parses a `server.met` file including optional obfuscation ports.
pub fn parse_server_met_details(bytes: &[u8]) -> Result<Vec<ServerDetails>, ServerMetError> {
    let mut reader = Reader::new(bytes);
    let header = reader.u8("header")?;
    if header != 0xE0 && header != 0x0E {
        return Err(ServerMetError::Header(header));
    }
    let count = reader.u32_le("server count")?;
    if u64::from(count) > reader.remaining() as u64 / 10 {
        return Err(ServerMetError::TooManyServers(count));
    }

    let mut entries = Vec::new();
    for _ in 0..count {
        let ip = reader.take(4, "server entry")?;
        let ip = Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]);
        let port = reader.u16_le("server entry")?;
        let tag_count = reader.u32_le("server entry")?;
        if u64::from(tag_count) > reader.remaining() as u64 / 2 {
            return Err(ServerMetError::Truncated("server tags"));
        }

        let mut name = None;
        let mut obfuscation_port = None;
        for _ in 0..tag_count {
            let tag = read_tag(&mut reader)?;
            match tag.name_id {
                Some(0x01) => name = tag.string_value.filter(|value| !value.is_empty()),
                Some(0x97) => {
                    obfuscation_port = tag
                        .int_value
                        .and_then(|value| u16::try_from(value).ok())
                        .filter(|port| *port != 0);
                }
                _ => {}
            }
        }

        if ip.is_unspecified() || port == 0 {
            continue;
        }
        entries.push(ServerDetails {
            entry: ServerEntry {
                address: SocketAddrV4::new(ip, port),
                name,
            },
            obfuscation_port,
        });
    }
    Ok(entries)
}

/// Reads and parses a `server.met` file from disk.
pub fn read_server_met(path: &Path) -> io::Result<Vec<ServerEntry>> {
    let bytes = std::fs::read(path)?;
    parse_server_met(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reads a `server.met` file including optional obfuscation ports.
pub fn read_server_met_details(path: &Path) -> io::Result<Vec<ServerDetails>> {
    let bytes = std::fs::read(path)?;
    parse_server_met_details(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.offset
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], ServerMetError> {
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(ServerMetError::Truncated(what))?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, ServerMetError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16_le(&mut self, what: &'static str) -> Result<u16, ServerMetError> {
        let bytes = self.take(2, what)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32_le(&mut self, what: &'static str) -> Result<u32, ServerMetError> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

struct Tag {
    name_id: Option<u8>,
    int_value: Option<u64>,
    string_value: Option<String>,
}

fn read_tag(reader: &mut Reader<'_>) -> Result<Tag, ServerMetError> {
    let raw_type = reader.u8("tag type")?;
    let compact = raw_type & 0x80 != 0;
    let tag_type = raw_type & 0x7F;

    let name_id = if compact {
        Some(reader.u8("tag name")?)
    } else {
        let name_len = reader.u16_le("tag name")? as usize;
        if name_len == 1 {
            Some(reader.u8("tag name")?)
        } else {
            let _name = reader.take(name_len, "tag name")?;
            None
        }
    };

    let mut int_value = None;
    match tag_type {
        // 16-byte hash.
        0x01 => {
            reader.take(16, "tag value")?;
        }
        // Length-prefixed UTF-8 string.
        0x02 => {
            let len = reader.u16_le("tag value")? as usize;
            let value = reader.take(len, "tag value")?;
            return Ok(Tag {
                name_id,
                int_value: None,
                string_value: Some(decode_ed2k_string(value)),
            });
        }
        // uint32.
        0x03 => int_value = Some(u64::from(reader.u32_le("tag value")?)),
        // float32.
        0x04 => {
            reader.take(4, "tag value")?;
        }
        // bool.
        0x05 => {
            reader.take(1, "tag value")?;
        }
        // bool array: u16 bit count, then (bits / 8) + 1 bytes.
        0x06 => {
            let bits = reader.u16_le("tag value")? as usize;
            reader.take(bits / 8 + 1, "tag value")?;
        }
        // blob: u32 length, then bytes.
        0x07 => {
            let len = reader.u32_le("tag value")? as usize;
            reader.take(len, "tag value")?;
        }
        // uint16.
        0x08 => int_value = Some(u64::from(reader.u16_le("tag value")?)),
        // uint8.
        0x09 => int_value = Some(u64::from(reader.u8("tag value")?)),
        // uint64.
        0x0B => {
            let bytes = reader.take(8, "tag value")?;
            int_value = Some(u64::from_le_bytes(bytes.try_into().expect("8 bytes")));
        }
        // Compressed string types: the length is encoded in the type.
        0x11..=0x26 => {
            let len = usize::from(tag_type - 0x10);
            let value = reader.take(len, "tag value")?;
            return Ok(Tag {
                name_id,
                int_value: None,
                string_value: Some(decode_ed2k_string(value)),
            });
        }
        _ => return Err(ServerMetError::UnknownTagType(tag_type)),
    }

    Ok(Tag {
        name_id,
        int_value,
        string_value: None,
    })
}

fn decode_ed2k_string(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).trim().to_string()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;

    fn tag_string_old(name_id: u8, value: &str) -> Vec<u8> {
        tag_string_bytes_old(name_id, value.as_bytes())
    }

    fn tag_string_bytes_old(name_id: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![0x02, 0x01, 0x00, name_id];
        out.extend((value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    fn tag_string_compact(name_id: u8, value: &str) -> Vec<u8> {
        let mut out = vec![0x82, name_id];
        out.extend((value.len() as u16).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn tag_u32_old(name_id: u8, value: u32) -> Vec<u8> {
        let mut out = vec![0x03, 0x01, 0x00, name_id];
        out.extend(value.to_le_bytes());
        out
    }

    fn named_tag(name: &str, tag_type: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag_type];
        out.extend((name.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(value);
        out
    }

    fn server(ip: [u8; 4], port: u16, tags: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ip);
        out.extend(port.to_le_bytes());
        out.extend((tags.len() as u32).to_le_bytes());
        for tag in tags {
            out.extend_from_slice(tag);
        }
        out
    }

    fn met(header: u8, servers: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![header];
        out.extend((servers.len() as u32).to_le_bytes());
        for server in servers {
            out.extend_from_slice(server);
        }
        out
    }

    #[test]
    fn parses_the_tcp_obfuscation_port() {
        let bytes = met(
            0xE0,
            &[server(
                [1, 2, 3, 4],
                4661,
                &[tag_string_old(0x01, "Obfuscated"), tag_u32_old(0x97, 5000)],
            )],
        );
        let details = parse_server_met_details(&bytes).unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].entry.address.port(), 4661);
        assert_eq!(details[0].obfuscation_port, Some(5000));

        // The lightweight view stays compatible with the existing API.
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(entries[0].address.port(), 4661);
    }

    #[test]
    fn parses_server_name_and_address() {
        let bytes = met(
            0xE0,
            &[server([1, 2, 3, 4], 4661, &[tag_string_old(0x01, "Test")])],
        );
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(
            entries,
            vec![ServerEntry {
                address: SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 4661),
                name: Some("Test".to_string()),
            }]
        );
    }

    #[test]
    fn accepts_the_legacy_header() {
        let bytes = met(0x0E, &[server([5, 6, 7, 8], 5000, &[])]);
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(entries[0].address.port(), 5000);
        assert_eq!(entries[0].name, None);
    }

    #[test]
    fn parses_compact_tags() {
        let bytes = met(
            0xE0,
            &[server(
                [1, 2, 3, 4],
                4661,
                &[tag_string_compact(0x01, "Compact")],
            )],
        );
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(entries[0].name.as_deref(), Some("Compact"));
    }

    #[test]
    fn strips_a_utf8_bom_from_string_tags() {
        let mut value = vec![0xEF, 0xBB, 0xBF];
        value.extend_from_slice("BOM".as_bytes());
        let bytes = met(
            0xE0,
            &[server(
                [1, 2, 3, 4],
                4661,
                &[tag_string_bytes_old(0x01, &value)],
            )],
        );
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(entries[0].name.as_deref(), Some("BOM"));
    }

    #[test]
    fn skips_all_value_types_to_reach_the_next_server() {
        let bool_array = {
            let mut tag = vec![0x06, 0x01, 0x00, 0x0B];
            tag.extend(10_u16.to_le_bytes());
            tag.extend([0_u8; 2]);
            tag
        };
        let blob = {
            let mut tag = vec![0x07, 0x01, 0x00, 0x0B];
            tag.extend(5_u32.to_le_bytes());
            tag.extend(b"hello");
            tag
        };
        let str_tag = vec![0x14, 0x01, 0x00, 0x0B, b'a', b'b', b'c', b'd'];
        let first = server(
            [9, 9, 9, 9],
            4000,
            &[
                tag_u32_old(0x0C, 42),
                named_tag("users", 0x03, &7_u32.to_le_bytes()),
                bool_array,
                blob,
                str_tag,
            ],
        );
        let second = server([1, 2, 3, 4], 4661, &[tag_string_old(0x01, "Second")]);
        let bytes = met(0xE0, &[first, second]);
        let entries = parse_server_met(&bytes).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, None);
        assert_eq!(entries[1].name.as_deref(), Some("Second"));
    }

    #[test]
    fn skips_unspecified_addresses_and_zero_ports() {
        let bytes = met(
            0xE0,
            &[
                server([0, 0, 0, 0], 4661, &[]),
                server([1, 2, 3, 4], 0, &[]),
            ],
        );
        let entries = parse_server_met(&bytes).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn rejects_bad_headers_and_unknown_tag_types() {
        let bad_header = met(0xAA, &[]);
        assert!(matches!(
            parse_server_met(&bad_header),
            Err(ServerMetError::Header(0xAA))
        ));

        let unknown = met(
            0xE0,
            &[server([1, 2, 3, 4], 4661, &[vec![0x0C, 0x01, 0x00, 0x01]])],
        );
        assert!(matches!(
            parse_server_met(&unknown),
            Err(ServerMetError::UnknownTagType(0x0C))
        ));
    }

    #[test]
    fn rejects_truncated_and_oversized_lists() {
        let full = met(0xE0, &[server([1, 2, 3, 4], 4661, &[])]);
        assert!(parse_server_met(&full[..full.len() - 1]).is_err());
        assert!(parse_server_met(&[]).is_err());

        let mut too_many = vec![0xE0];
        too_many.extend(1_000_000_u32.to_le_bytes());
        assert!(matches!(
            parse_server_met(&too_many),
            Err(ServerMetError::TooManyServers(1_000_000))
        ));
    }
}
