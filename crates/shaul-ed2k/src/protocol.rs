//! ED2K server and peer message payloads.

use std::net::{Ipv4Addr, SocketAddrV4};

use thiserror::Error;

use crate::tags::{self, Tag, TagError, TagName, TagValue};
use crate::wire::{MAX_DECOMPRESSED_SIZE, PROTOCOL_EDONKEY, PROTOCOL_EMULE, Packet, opcode};

/// eDonkey protocol version advertised at server login.
pub const EDONKEY_VERSION: u32 = 0x3C;

/// Server feature flags we advertise: compact tags, UTF-8 names and large
/// files. Compression, obfuscation and credits are deliberately not set.
pub const SERVER_FLAGS: u32 = 0x0000_0008 | 0x0000_0010 | 0x0000_0100;

/// Client IDs below this value are LowID callback handles, not IPv4
/// addresses.
pub const LOW_ID_LIMIT: u32 = 0x0100_0000;

/// Stock tag IDs used by this crate.
pub mod tag_id {
    /// Client name.
    pub const NAME: u8 = 0x01;
    /// eDonkey protocol version.
    pub const VERSION: u8 = 0x11;
    /// Server capability flags.
    pub const SERVER_FLAGS: u8 = 0x20;
}

/// A client-to-server login request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginRequest {
    /// Random per-process client hash.
    pub user_hash: [u8; 16],
    /// Client ID from a previous session, or zero on first login.
    pub client_id: u32,
    /// Advertised TCP listen port; zero for this outbound-only client.
    pub tcp_port: u16,
    /// Client tags.
    pub tags: Vec<Tag>,
}

impl LoginRequest {
    /// Encodes the request as an eD2K login packet.
    pub fn encode(&self) -> Result<Packet, MessageError> {
        let tags = tags::encode_tags(&self.tags)?;
        let count =
            u32::try_from(self.tags.len()).map_err(|_| MessageError::TooLarge(self.tags.len()))?;
        let mut payload = Vec::with_capacity(16 + 4 + 2 + 4 + tags.len());
        payload.extend_from_slice(&self.user_hash);
        payload.extend_from_slice(&self.client_id.to_le_bytes());
        payload.extend_from_slice(&self.tcp_port.to_le_bytes());
        payload.extend_from_slice(&count.to_le_bytes());
        payload.extend_from_slice(&tags);
        Ok(Packet::new(
            PROTOCOL_EDONKEY,
            opcode::LOGIN_REQUEST,
            payload,
        ))
    }
}

/// Tags sent with a login: honest client name, eDonkey version and supported
/// server flags.
pub fn default_login_tags(client_name: &str) -> Vec<Tag> {
    vec![
        Tag {
            name: TagName::Id(tag_id::NAME),
            value: TagValue::String(client_name.to_string()),
        },
        Tag {
            name: TagName::Id(tag_id::VERSION),
            value: TagValue::U32(EDONKEY_VERSION),
        },
        Tag {
            name: TagName::Id(tag_id::SERVER_FLAGS),
            value: TagValue::U32(SERVER_FLAGS),
        },
    ]
}

/// eMule extended tag IDs used by this crate.
pub mod emule_tag_id {
    /// Source-exchange protocol version.
    pub const SOURCE_EXCHANGE: u8 = 0x23;
    /// Miscellaneous capability flags, including CryptLayer support.
    pub const MISCOPTIONS2: u8 = 0xFE;
}

/// `MISCOPTIONS2` capability bits used by this crate.
pub mod misc_options2 {
    /// The client supports CryptLayer obfuscation.
    pub const SUPPORTS_CRYPT_LAYER: u32 = 1 << 7;
    /// The client prefers CryptLayer obfuscation.
    pub const REQUESTS_CRYPT_LAYER: u32 = 1 << 8;
    /// The client refuses unencrypted peer connections.
    pub const REQUIRES_CRYPT_LAYER: u32 = 1 << 9;
    /// The client supports source exchange version 2.
    pub const SUPPORTS_SOURCE_EXCHANGE2: u32 = 1 << 10;
}

/// Capability flags advertised in `MISCOPTIONS2`.
pub const DEFAULT_MISCOPTIONS2: u32 = misc_options2::SUPPORTS_CRYPT_LAYER
    | misc_options2::REQUESTS_CRYPT_LAYER
    | misc_options2::SUPPORTS_SOURCE_EXCHANGE2;

/// CryptLayer capabilities reported by a peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CryptOptions {
    /// The peer supports obfuscation.
    pub supports: bool,
    /// The peer prefers obfuscation.
    pub requests: bool,
    /// The peer refuses unencrypted connections.
    pub requires: bool,
}

/// Reads the peer's CryptLayer bits from its `MISCOPTIONS2` tag.
pub fn parse_crypt_options(tags: &[Tag]) -> CryptOptions {
    let mut options = CryptOptions::default();
    for tag in tags {
        if tag.name != TagName::Id(emule_tag_id::MISCOPTIONS2) {
            continue;
        }
        let TagValue::U32(value) = &tag.value else {
            continue;
        };
        options.supports = value & misc_options2::SUPPORTS_CRYPT_LAYER != 0;
        options.requests = value & misc_options2::REQUESTS_CRYPT_LAYER != 0;
        options.requires = value & misc_options2::REQUIRES_CRYPT_LAYER != 0;
        break;
    }
    options
}

/// Source-exchange protocol version advertised to peers.
pub const SOURCE_EXCHANGE_VERSION: u32 = 3;

/// Tags sent with a peer hello: client name and eDonkey version.
pub fn default_hello_tags(client_name: &str) -> Vec<Tag> {
    vec![
        Tag {
            name: TagName::Id(tag_id::NAME),
            value: TagValue::String(client_name.to_string()),
        },
        Tag {
            name: TagName::Id(tag_id::VERSION),
            value: TagValue::U32(EDONKEY_VERSION),
        },
    ]
}

/// Tags sent with eMule info: only capabilities this crate implements.
///
/// Compression, secure identification and credits are deliberately not
/// advertised.
pub fn default_emule_tags() -> Vec<Tag> {
    vec![
        Tag {
            name: TagName::Id(emule_tag_id::SOURCE_EXCHANGE),
            value: TagValue::U32(SOURCE_EXCHANGE_VERSION),
        },
        Tag {
            name: TagName::Id(emule_tag_id::MISCOPTIONS2),
            value: TagValue::U32(DEFAULT_MISCOPTIONS2),
        },
    ]
}

/// The client ID assigned by a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdChange {
    /// Assigned client ID. Values below [`LOW_ID_LIMIT`] mean LowID.
    pub client_id: u32,
}

/// Parses an `OP_IDCHANGE` payload; trailing optional fields are ignored.
pub fn parse_id_change(payload: &[u8]) -> Result<IdChange, MessageError> {
    let mut reader = Reader::new(payload);
    Ok(IdChange {
        client_id: reader.u32("client id")?,
    })
}

/// Builds an `OP_CALLBACKREQUEST` asking the server to tell `client_id` to
/// connect back to our advertised TCP port.
pub fn callback_request(client_id: u32) -> Packet {
    Packet::new(
        PROTOCOL_EDONKEY,
        opcode::CALLBACK_REQUEST,
        client_id.to_le_bytes().to_vec(),
    )
}

/// A parsed `OP_CALLBACKREQUESTED` payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallbackRequested {
    /// Address the LowID peer should connect to.
    pub address: SocketAddrV4,
}

/// Parses an `OP_CALLBACKREQUESTED` payload `<IP 4><PORT 2>`.
pub fn parse_callback_requested(payload: &[u8]) -> Result<CallbackRequested, MessageError> {
    let mut reader = Reader::new(payload);
    let ip = reader.take(4, "callback address")?;
    let port = reader.u16("callback port")?;
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(CallbackRequested {
        address: SocketAddrV4::new(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]), port),
    })
}

/// Validates an `OP_CALLBACKFAIL` payload.
///
/// eMule documents the packet as carrying no payload; some servers echo the
/// target client ID.
pub fn parse_callback_failed(payload: &[u8]) -> Result<(), MessageError> {
    match payload.len() {
        0 | 4 => Ok(()),
        other => Err(MessageError::Trailing(other)),
    }
}

/// Builds a source query. Files above 4 GiB use the v2large size encoding.
pub fn get_sources_request(hash: [u8; 16], size: u64) -> Packet {
    let large = size > u64::from(u32::MAX);
    let mut payload = Vec::with_capacity(if large { 28 } else { 20 });
    payload.extend_from_slice(&hash);
    if large {
        payload.extend_from_slice(&0_u32.to_le_bytes());
        payload.extend_from_slice(&size.to_le_bytes());
    } else {
        payload.extend_from_slice(&(size as u32).to_le_bytes());
    }
    Packet::new(PROTOCOL_EDONKEY, opcode::GET_SOURCES, payload)
}

/// One source reported by a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// HighID IPv4 address or LowID callback handle.
    pub client_id: u32,
    /// Peer TCP port.
    pub port: u16,
}

impl SourceEntry {
    /// Returns `true` when this source is a LowID callback handle.
    pub fn is_low_id(&self) -> bool {
        self.client_id < LOW_ID_LIMIT
    }

    /// Returns the peer IPv4 address for HighID sources.
    pub fn ipv4(&self) -> Option<Ipv4Addr> {
        (!self.is_low_id()).then(|| Ipv4Addr::from(self.client_id.to_le_bytes()))
    }

    /// Returns the dialable peer address for HighID sources.
    pub fn socket_addr(&self) -> Option<SocketAddrV4> {
        self.ipv4().map(|ip| SocketAddrV4::new(ip, self.port))
    }
}

/// A parsed `OP_FOUNDSOURCES` reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundSources {
    /// File hash the sources belong to.
    pub hash: [u8; 16],
    /// Reported sources, including LowID callback handles.
    pub sources: Vec<SourceEntry>,
}

/// Parses an `OP_FOUNDSOURCES` payload.
pub fn parse_found_sources(payload: &[u8]) -> Result<FoundSources, MessageError> {
    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    let count = reader.u8("source count")? as usize;
    let mut sources = Vec::with_capacity(count);
    for _ in 0..count {
        let client_id = reader.u32("source id")?;
        let port = reader.u16("source port")?;
        sources.push(SourceEntry { client_id, port });
    }
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(FoundSources { hash, sources })
}

/// Minimum peer source-exchange version that implies SX2 support.
pub const SOURCE_EXCHANGE2_MIN_VERSION: u32 = 3;

/// SX2 protocol version requested from peers.
pub const SOURCE_EXCHANGE2_REQUEST_VERSION: u8 = 4;

/// One source reported through source exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceExchangeEntry {
    /// HighID IPv4 address or LowID callback handle.
    pub client_id: u32,
    /// Peer TCP port.
    pub port: u16,
    /// IPv4 address of the server the source is connected to.
    pub server_ip: u32,
    /// Port of that server.
    pub server_port: u16,
    /// Source user hash, present in answer versions 2 and later.
    pub user_hash: Option<[u8; 16]>,
    /// Crypt-layer options, present in answer version 4.
    pub crypt_options: Option<u8>,
}

impl SourceExchangeEntry {
    /// Returns `true` when this source is a LowID callback handle.
    pub fn is_low_id(&self) -> bool {
        self.client_id < LOW_ID_LIMIT
    }

    /// Returns the source IPv4 address for HighID entries.
    pub fn ipv4(&self) -> Option<Ipv4Addr> {
        (!self.is_low_id()).then(|| Ipv4Addr::from(self.client_id.to_le_bytes()))
    }

    /// Returns the dialable peer address for HighID entries.
    pub fn socket_addr(&self) -> Option<SocketAddrV4> {
        self.ipv4().map(|ip| SocketAddrV4::new(ip, self.port))
    }

    /// Returns the server a LowID source is connected to, which is the server
    /// that must forward a callback request.
    pub fn server_socket_addr(&self) -> Option<SocketAddrV4> {
        (self.server_ip != 0 && self.server_port != 0).then(|| {
            SocketAddrV4::new(
                Ipv4Addr::from(self.server_ip.to_le_bytes()),
                self.server_port,
            )
        })
    }
}

/// A parsed `OP_ANSWERSOURCES2` reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceExchangeAnswer {
    /// SX2 answer version used by the peer.
    pub version: u8,
    /// File hash the sources belong to.
    pub hash: [u8; 16],
    /// Exchanged sources.
    pub sources: Vec<SourceExchangeEntry>,
}

/// Builds an SX2 source request. No options are currently defined.
pub fn request_sources2(hash: [u8; 16]) -> Packet {
    let mut payload = Vec::with_capacity(19);
    payload.extend_from_slice(&hash);
    payload.push(SOURCE_EXCHANGE2_REQUEST_VERSION);
    payload.extend_from_slice(&0_u16.to_le_bytes());
    Packet::new(PROTOCOL_EMULE, opcode::REQUESTS_SOURCES2, payload)
}

/// Parses an `OP_ANSWERSOURCES2` payload.
///
/// Only versions 1 through 4 are understood; newer versions may add fields
/// this crate cannot safely skip.
pub fn parse_sources_answer2(payload: &[u8]) -> Result<SourceExchangeAnswer, MessageError> {
    let mut reader = Reader::new(payload);
    let version = reader.u8("source exchange version")?;
    if !(1..=4).contains(&version) {
        return Err(MessageError::Unsupported("source exchange version"));
    }
    let hash = reader.hash16("file hash")?;
    let count = reader.u16("source count")? as usize;
    let mut sources = Vec::with_capacity(count);
    for _ in 0..count {
        let client_id = reader.u32("source id")?;
        let port = reader.u16("source port")?;
        let server_ip = reader.u32("source server id")?;
        let server_port = reader.u16("source server port")?;
        let user_hash = (version >= 2)
            .then(|| reader.hash16("source user hash"))
            .transpose()?;
        let crypt_options = (version >= 4)
            .then(|| reader.u8("source crypt options"))
            .transpose()?;
        sources.push(SourceExchangeEntry {
            client_id,
            port,
            server_ip,
            server_port,
            user_hash,
            crypt_options,
        });
    }
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(SourceExchangeAnswer {
        version,
        hash,
        sources,
    })
}

/// A peer `OP_HELLO` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// Random per-process client hash.
    pub user_hash: [u8; 16],
    /// Client ID from the server login, or zero.
    pub client_id: u32,
    /// Advertised TCP listen port; zero for this outbound-only client.
    pub tcp_port: u16,
    /// Client tags.
    pub tags: Vec<Tag>,
    /// Server the client is connected to; zero when unconnected.
    pub server_ip: Ipv4Addr,
    /// Port of that server; zero when unconnected.
    pub server_port: u16,
}

/// Builds a peer hello packet.
pub fn build_hello(hello: &Hello) -> Result<Packet, MessageError> {
    let tags = tags::encode_tags(&hello.tags)?;
    let count =
        u32::try_from(hello.tags.len()).map_err(|_| MessageError::TooLarge(hello.tags.len()))?;
    let mut payload = Vec::with_capacity(33 + tags.len());
    payload.push(0x10);
    payload.extend_from_slice(&hello.user_hash);
    payload.extend_from_slice(&hello.client_id.to_le_bytes());
    payload.extend_from_slice(&hello.tcp_port.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    payload.extend_from_slice(&tags);
    payload.extend_from_slice(&hello.server_ip.octets());
    payload.extend_from_slice(&hello.server_port.to_le_bytes());
    Ok(Packet::new(PROTOCOL_EDONKEY, opcode::HELLO, payload))
}

/// Parses a peer hello payload.
pub fn parse_hello(payload: &[u8]) -> Result<Hello, MessageError> {
    let mut reader = Reader::new(payload);
    let hash_length = reader.u8("hash length")?;
    if hash_length != 0x10 {
        return Err(MessageError::InvalidHashLength(hash_length));
    }
    let user_hash = reader.hash16("user hash")?;
    let client_id = reader.u32("client id")?;
    let tcp_port = reader.u16("tcp port")?;
    let expected = reader.u32("tag count")? as usize;
    if reader.remaining() < 6 {
        return Err(MessageError::Truncated("server address"));
    }
    let tag_length = reader.remaining() - 6;
    let tags = tags::parse_tags(reader.take(tag_length, "tags")?)?;
    if tags.len() != expected {
        return Err(MessageError::TagCountMismatch {
            expected,
            actual: tags.len(),
        });
    }
    let ip = reader.take(4, "server address")?;
    let server_ip = Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]);
    let server_port = reader.u16("server port")?;
    Ok(Hello {
        user_hash,
        client_id,
        tcp_port,
        tags,
        server_ip,
        server_port,
    })
}

/// A peer `OP_HELLOANSWER` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloAnswer {
    /// Peer client hash.
    pub user_hash: [u8; 16],
    /// Peer client ID.
    pub client_id: u32,
    /// Peer TCP port.
    pub tcp_port: u16,
    /// Peer client tags.
    pub tags: Vec<Tag>,
    /// Server the peer is connected to.
    pub server_ip: Ipv4Addr,
    /// Server port.
    pub server_port: u16,
}

/// Builds a peer hello answer packet.
pub fn build_hello_answer(answer: &HelloAnswer) -> Result<Packet, MessageError> {
    let tags = tags::encode_tags(&answer.tags)?;
    let count =
        u32::try_from(answer.tags.len()).map_err(|_| MessageError::TooLarge(answer.tags.len()))?;
    let mut payload = Vec::with_capacity(32 + tags.len());
    payload.extend_from_slice(&answer.user_hash);
    payload.extend_from_slice(&answer.client_id.to_le_bytes());
    payload.extend_from_slice(&answer.tcp_port.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    payload.extend_from_slice(&tags);
    payload.extend_from_slice(&answer.server_ip.octets());
    payload.extend_from_slice(&answer.server_port.to_le_bytes());
    Ok(Packet::new(PROTOCOL_EDONKEY, opcode::HELLO_ANSWER, payload))
}

/// Parses a peer hello answer payload.
pub fn parse_hello_answer(payload: &[u8]) -> Result<HelloAnswer, MessageError> {
    let mut reader = Reader::new(payload);
    let user_hash = reader.hash16("user hash")?;
    let client_id = reader.u32("client id")?;
    let tcp_port = reader.u16("tcp port")?;
    let expected = reader.u32("tag count")? as usize;
    if reader.remaining() < 6 {
        return Err(MessageError::Truncated("server address"));
    }
    let tag_length = reader.remaining() - 6;
    let tags = tags::parse_tags(reader.take(tag_length, "tags")?)?;
    if tags.len() != expected {
        return Err(MessageError::TagCountMismatch {
            expected,
            actual: tags.len(),
        });
    }
    let ip = reader.take(4, "server address")?;
    let server_ip = Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]);
    let server_port = reader.u16("server port")?;
    Ok(HelloAnswer {
        user_hash,
        client_id,
        tcp_port,
        tags,
        server_ip,
        server_port,
    })
}

/// An eMule `OP_EMULEINFO` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmuleInfo {
    /// Client version byte advertised by the peer.
    pub client_version: u8,
    /// eMule extended protocol version (`0x01`).
    pub protocol_version: u8,
    /// Capability tags.
    pub tags: Vec<Tag>,
}

/// Builds an eMule info packet, either as a request or as an answer.
pub fn build_emule_info(info: &EmuleInfo, answer: bool) -> Result<Packet, MessageError> {
    let tags = tags::encode_tags(&info.tags)?;
    let count =
        u32::try_from(info.tags.len()).map_err(|_| MessageError::TooLarge(info.tags.len()))?;
    let mut payload = Vec::with_capacity(6 + tags.len());
    payload.push(info.client_version);
    payload.push(info.protocol_version);
    payload.extend_from_slice(&count.to_le_bytes());
    payload.extend_from_slice(&tags);
    let opcode = if answer {
        opcode::EMULE_INFO_ANSWER
    } else {
        opcode::EMULE_INFO
    };
    Ok(Packet::new(PROTOCOL_EMULE, opcode, payload))
}

/// Parses an eMule info payload.
pub fn parse_emule_info(payload: &[u8]) -> Result<EmuleInfo, MessageError> {
    let mut reader = Reader::new(payload);
    let client_version = reader.u8("client version")?;
    let protocol_version = reader.u8("protocol version")?;
    if protocol_version == 0xFF {
        return Err(MessageError::Unsupported("OS info packet"));
    }
    let expected = reader.u32("tag count")? as usize;
    let tag_length = reader.remaining();
    let parsed = tags::parse_tags(reader.take(tag_length, "tags")?)?;
    if parsed.len() != expected {
        return Err(MessageError::TagCountMismatch {
            expected,
            actual: parsed.len(),
        });
    }
    Ok(EmuleInfo {
        client_version,
        protocol_version,
        tags: parsed,
    })
}

/// A parsed `OP_SENDINGPART` or `OP_SENDINGPART_I64` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendingPart {
    /// File hash the data belongs to.
    pub hash: [u8; 16],
    /// Inclusive start offset.
    pub start: u64,
    /// Exclusive end offset.
    pub end: u64,
    /// Received bytes.
    pub data: Vec<u8>,
}

/// A parsed `OP_FILESTATUS` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    /// File hash.
    pub hash: [u8; 16],
    /// Number of parts.
    pub part_count: u16,
    /// Part-availability bitmap with `ceil(part_count / 8)` bytes.
    pub parts: Vec<u8>,
}

fn hash_packet(opcode: u8, hash: [u8; 16]) -> Packet {
    Packet::new(PROTOCOL_EDONKEY, opcode, hash.to_vec())
}

/// Builds an `OP_STARTUPLOADREQ` packet asking a peer for an upload slot.
pub fn start_upload_request(hash: [u8; 16]) -> Packet {
    hash_packet(opcode::START_UPLOAD_REQ, hash)
}

/// Builds a legacy `OP_HASHSETREQUEST` packet.
pub fn hashset_request(hash: [u8; 16]) -> Packet {
    hash_packet(opcode::HASHSET_REQUEST, hash)
}

/// Builds an `OP_FILEREQANSNOFIL` packet refusing an upload request.
pub fn file_req_ans_no_file(hash: [u8; 16]) -> Packet {
    hash_packet(opcode::FILE_REQ_ANS_NO_FILE, hash)
}

/// Parses an `OP_FILEREQANSNOFIL` payload.
pub fn parse_file_req_ans_no_file(payload: &[u8]) -> Result<[u8; 16], MessageError> {
    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(hash)
}

/// Parses the rank from an `OP_QUEUERANKING` payload.
pub fn parse_queue_ranking(payload: &[u8]) -> Result<u16, MessageError> {
    let mut reader = Reader::new(payload);
    reader.u16("queue rank")
}

/// Parses a legacy `OP_HASHSETANSWER` payload.
///
/// eMule and aMule put the file hash before the part-hash count, while some
/// older protocol descriptions put the count first. Both layouts are accepted;
/// the eMule layout wins when a payload fits both.
pub fn parse_hashset_answer(payload: &[u8]) -> Result<Vec<[u8; 16]>, MessageError> {
    if let Some(hashes) = parse_hashset_after_file_hash(payload) {
        return Ok(hashes);
    }
    let mut reader = Reader::new(payload);
    let count = reader.u16("hash count")? as usize;
    if count.saturating_mul(16) > reader.remaining() {
        return Err(MessageError::Truncated("part hashes"));
    }
    let mut hashes = Vec::with_capacity(count);
    for _ in 0..count {
        hashes.push(reader.hash16("part hash")?);
    }
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(hashes)
}

/// Parses `<file hash 16><count u16><part hashes>`, returning `None` when the
/// payload does not have that exact length.
fn parse_hashset_after_file_hash(payload: &[u8]) -> Option<Vec<[u8; 16]>> {
    if payload.len() < 18 {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([payload[16], payload[17]]));
    if 18 + count.checked_mul(16)? != payload.len() {
        return None;
    }
    let hashes = payload[18..].as_chunks::<16>().0.to_vec();
    Some(hashes)
}

/// Builds a 32-bit `OP_REQUESTPARTS` packet with up to three ranges.
///
/// eMule expects all three start offsets before all three end offsets.
pub fn request_parts_32(hash: [u8; 16], ranges: [(u32, u32); 3]) -> Packet {
    let mut payload = Vec::with_capacity(16 + 24);
    payload.extend_from_slice(&hash);
    for (start, _) in ranges {
        payload.extend_from_slice(&start.to_le_bytes());
    }
    for (_, end) in ranges {
        payload.extend_from_slice(&end.to_le_bytes());
    }
    Packet::new(PROTOCOL_EDONKEY, opcode::REQUEST_PARTS, payload)
}

/// Builds a 64-bit `OP_REQUESTPARTS_I64` packet with up to three ranges.
///
/// eMule expects all three start offsets before all three end offsets.
pub fn request_parts_64(hash: [u8; 16], ranges: [(u64, u64); 3]) -> Packet {
    let mut payload = Vec::with_capacity(16 + 48);
    payload.extend_from_slice(&hash);
    for (start, _) in ranges {
        payload.extend_from_slice(&start.to_le_bytes());
    }
    for (_, end) in ranges {
        payload.extend_from_slice(&end.to_le_bytes());
    }
    Packet::new(PROTOCOL_EDONKEY, opcode::REQUEST_PARTS_I64, payload)
}

/// Parses an `OP_SENDINGPART` payload.
pub fn parse_sending_part_32(payload: &[u8]) -> Result<SendingPart, MessageError> {
    parse_sending_part(payload, false)
}

/// Parses an `OP_SENDINGPART_I64` payload.
pub fn parse_sending_part_64(payload: &[u8]) -> Result<SendingPart, MessageError> {
    parse_sending_part(payload, true)
}

/// Parses a zlib-compressed `OP_COMPRESSEDPART` payload.
pub fn parse_compressed_part_32(payload: &[u8]) -> Result<SendingPart, MessageError> {
    parse_compressed_part(payload, false)
}

/// Parses a zlib-compressed `OP_COMPRESSEDPART_I64` payload.
pub fn parse_compressed_part_64(payload: &[u8]) -> Result<SendingPart, MessageError> {
    parse_compressed_part(payload, true)
}

fn parse_compressed_part(payload: &[u8], wide: bool) -> Result<SendingPart, MessageError> {
    use std::io::Read;

    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    let start = if wide {
        reader.u64("start offset")?
    } else {
        u64::from(reader.u32("start offset")?)
    };
    let size = reader.u32("part size")? as usize;
    let compressed = reader.take(reader.remaining(), "compressed part data")?;
    let mut decoder = flate2::read::ZlibDecoder::new(compressed);
    let mut data = Vec::with_capacity(size.min(MAX_DECOMPRESSED_SIZE));
    decoder
        .by_ref()
        .take(MAX_DECOMPRESSED_SIZE as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| MessageError::InvalidCompressedPart("zlib decode failed"))?;
    if data.len() > MAX_DECOMPRESSED_SIZE {
        return Err(MessageError::InvalidCompressedPart(
            "decompressed part is too large",
        ));
    }
    let end = start
        .checked_add(size as u64)
        .ok_or(MessageError::InvalidCompressedPart("part range overflow"))?;
    if data.len() != size {
        return Err(MessageError::InvalidRange {
            start,
            end,
            actual: data.len(),
        });
    }
    Ok(SendingPart {
        hash,
        start,
        end,
        data,
    })
}

fn parse_sending_part(payload: &[u8], wide: bool) -> Result<SendingPart, MessageError> {
    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    let (start, end) = if wide {
        (reader.u64("start offset")?, reader.u64("end offset")?)
    } else {
        (
            u64::from(reader.u32("start offset")?),
            u64::from(reader.u32("end offset")?),
        )
    };
    let data_length = reader.remaining();
    let data = reader.take(data_length, "part data")?.to_vec();
    let expected = end.checked_sub(start).ok_or(MessageError::InvalidRange {
        start,
        end,
        actual: data.len(),
    })?;
    if expected != data.len() as u64 {
        return Err(MessageError::InvalidRange {
            start,
            end,
            actual: data.len(),
        });
    }
    Ok(SendingPart {
        hash,
        start,
        end,
        data,
    })
}

/// Parses an `OP_FILESTATUS` payload.
pub fn parse_file_status(payload: &[u8]) -> Result<FileStatus, MessageError> {
    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    let part_count = reader.u16("part count")?;
    let bitmap_length = usize::from(part_count).div_ceil(8);
    let parts = reader.take(bitmap_length, "part bitmap")?.to_vec();
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    Ok(FileStatus {
        hash,
        part_count,
        parts,
    })
}

/// File identifier used by eMule hash-set messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentifier {
    /// MD4 file hash.
    pub hash: [u8; 16],
    /// File size, when the identifier carries it.
    pub size: Option<u64>,
    /// AICH master hash, when the identifier carries it.
    pub aich: Option<[u8; 20]>,
}

impl FileIdentifier {
    /// Encodes the identifier descriptor and its present fields.
    pub fn encode(&self) -> Vec<u8> {
        let mut descriptor = 0x01; // MD4 file hash is always present.
        if self.size.is_some() {
            descriptor |= 0x02;
        }
        if self.aich.is_some() {
            descriptor |= 0x04;
        }
        let mut encoded = vec![descriptor];
        encoded.extend_from_slice(&self.hash);
        if let Some(size) = self.size {
            encoded.extend_from_slice(&size.to_le_bytes());
        }
        if let Some(aich) = self.aich {
            encoded.extend_from_slice(&aich);
        }
        encoded
    }
}

/// MD4 part hash set carried by a hash-set answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Md4HashSet {
    /// MD4 file hash duplicated in the set.
    pub hash: [u8; 16],
    /// MD4 part hashes in ascending part order.
    pub hashes: Vec<[u8; 16]>,
}

/// AICH part hash set carried by a hash-set answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AichHashSet {
    /// AICH master hash duplicated in the set.
    pub master: [u8; 20],
    /// AICH part hashes in ascending part order.
    pub part_hashes: Vec<[u8; 20]>,
}

/// A parsed `OP_HASHSETANSWER2` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashsetAnswer2 {
    /// Responder's file identifier.
    pub file: FileIdentifier,
    /// Options byte describing which sets follow.
    pub options: u8,
    /// MD4 part hash set, when present.
    pub md4: Option<Md4HashSet>,
    /// AICH part hash set, when present.
    pub aich: Option<AichHashSet>,
}

/// Builds an `OP_HASHSETREQUEST2` packet.
pub fn hashset_request2(file: &FileIdentifier, options: u8) -> Packet {
    let mut payload = file.encode();
    payload.push(options);
    Packet::new(PROTOCOL_EMULE, opcode::HASHSET_REQUEST2, payload)
}

/// Parses an `OP_HASHSETANSWER2` payload.
pub fn parse_hashset_answer2(payload: &[u8]) -> Result<HashsetAnswer2, MessageError> {
    let mut reader = Reader::new(payload);
    let file = parse_file_identifier(&mut reader)?;
    let options = reader.u8("hash set options")?;
    if options & 0xFC != 0 {
        tracing::warn!(options, "ignoring reserved hash-set option bits");
    }

    let md4 = if options & 0x01 != 0 {
        let hash = reader.hash16("MD4 file hash")?;
        let count = reader.u16("MD4 hash count")? as usize;
        if count.saturating_mul(16) > reader.remaining() {
            return Err(MessageError::Truncated("MD4 part hashes"));
        }
        let mut hashes = Vec::with_capacity(count);
        for _ in 0..count {
            hashes.push(reader.hash16("MD4 part hash")?);
        }
        Some(Md4HashSet { hash, hashes })
    } else {
        None
    };

    let aich = if options & 0x02 != 0 {
        let master = reader.hash20("AICH master hash")?;
        let count = reader.u16("AICH hash count")? as usize;
        if count.saturating_mul(20) > reader.remaining() {
            return Err(MessageError::Truncated("AICH part hashes"));
        }
        let mut part_hashes = Vec::with_capacity(count);
        for _ in 0..count {
            part_hashes.push(reader.hash20("AICH part hash")?);
        }
        Some(AichHashSet {
            master,
            part_hashes,
        })
    } else {
        None
    };

    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }
    if let Some(md4) = &md4
        && md4.hash != file.hash
    {
        return Err(MessageError::InvalidFileIdentifier(
            "MD4 hash differs between identifier and hash set",
        ));
    }
    if let Some(aich) = &aich
        && let Some(file_aich) = file.aich
        && aich.master != file_aich
    {
        return Err(MessageError::InvalidFileIdentifier(
            "AICH master differs between identifier and hash set",
        ));
    }

    Ok(HashsetAnswer2 {
        file,
        options,
        md4,
        aich,
    })
}

fn parse_file_identifier(reader: &mut Reader<'_>) -> Result<FileIdentifier, MessageError> {
    let descriptor = reader.u8("file identifier")?;
    if descriptor & 0x18 != 0 {
        return Err(MessageError::InvalidFileIdentifier(
            "mandatory option bits are set",
        ));
    }
    if descriptor & 0xE0 != 0 {
        tracing::warn!(descriptor, "ignoring reserved file identifier option bits");
    }
    if descriptor & 0x01 == 0 {
        return Err(MessageError::InvalidFileIdentifier(
            "MD4 file hash is missing",
        ));
    }
    let hash = reader.hash16("file hash")?;
    let size = if descriptor & 0x02 != 0 {
        Some(reader.u64("file size")?)
    } else {
        None
    };
    let aich = if descriptor & 0x04 != 0 {
        Some(reader.hash20("AICH hash")?)
    } else {
        None
    };
    Ok(FileIdentifier { hash, size, aich })
}

/// One hash entry in AICH recovery data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AichRecoveryEntry {
    /// Tree-path identifier; the root is 1, left appends 1, right appends 0.
    pub identifier: u32,
    /// SHA-1 hash.
    pub hash: [u8; 20],
}

/// Successful AICH recovery answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AichAnswer {
    /// MD4 file hash.
    pub hash: [u8; 16],
    /// Part index.
    pub part: u16,
    /// AICH master hash.
    pub master: [u8; 20],
    /// Recovery entries: verifying siblings followed by the part's block
    /// hashes.
    pub recovery: Vec<AichRecoveryEntry>,
}

/// Parsed AICH answer: either a failure or recovery data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AichAnswerParse {
    /// The peer answered with only the MD4 hash and no recovery data.
    Failure([u8; 16]),
    /// Recovery data for the requested part.
    Success(AichAnswer),
}

/// Builds an `OP_AICHREQUEST` packet.
pub fn aich_request(hash: [u8; 16], part: u16, master: [u8; 20]) -> Packet {
    let mut payload = Vec::with_capacity(38);
    payload.extend_from_slice(&hash);
    payload.extend_from_slice(&part.to_le_bytes());
    payload.extend_from_slice(&master);
    Packet::new(PROTOCOL_EDONKEY, opcode::AICH_REQUEST, payload)
}

/// Parses an `OP_AICHANSWER` payload.
pub fn parse_aich_answer(
    payload: &[u8],
    large_file: bool,
) -> Result<AichAnswerParse, MessageError> {
    if payload.len() == 16 {
        let mut hash = [0_u8; 16];
        hash.copy_from_slice(payload);
        return Ok(AichAnswerParse::Failure(hash));
    }

    let mut reader = Reader::new(payload);
    let hash = reader.hash16("file hash")?;
    let part = reader.u16("part index")?;
    let master = reader.hash20("AICH master")?;

    let mut recovery = Vec::new();
    if large_file {
        let count16 = reader.u16("16-bit count")?;
        if count16 != 0 {
            return Err(MessageError::InvalidAichRecovery(
                "nonzero 16-bit count in 32-bit mode",
            ));
        }
        let count = reader.u16("32-bit count")? as usize;
        if count.saturating_mul(24) > reader.remaining() {
            return Err(MessageError::Truncated("AICH recovery hashes"));
        }
        for _ in 0..count {
            let identifier = reader.u32("recovery identifier")?;
            if identifier <= 1 || identifier > 0x40_0000 {
                return Err(MessageError::InvalidAichRecovery(
                    "invalid recovery identifier",
                ));
            }
            recovery.push(AichRecoveryEntry {
                identifier,
                hash: reader.hash20("recovery hash")?,
            });
        }
    } else {
        let count = reader.u16("16-bit count")? as usize;
        if count.saturating_mul(22) > reader.remaining() {
            return Err(MessageError::Truncated("AICH recovery hashes"));
        }
        for _ in 0..count {
            let identifier = u32::from(reader.u16("recovery identifier")?);
            if identifier <= 1 {
                return Err(MessageError::InvalidAichRecovery(
                    "invalid recovery identifier",
                ));
            }
            recovery.push(AichRecoveryEntry {
                identifier,
                hash: reader.hash20("recovery hash")?,
            });
        }
        let trailing = reader.u16("32-bit count")?;
        if trailing != 0 {
            return Err(MessageError::InvalidAichRecovery(
                "nonzero 32-bit count in 16-bit mode",
            ));
        }
    }
    if !reader.is_empty() {
        return Err(MessageError::Trailing(reader.remaining()));
    }

    Ok(AichAnswerParse::Success(AichAnswer {
        hash,
        part,
        master,
        recovery,
    }))
}

/// Errors produced while encoding or parsing protocol messages.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageError {
    /// The payload ended before a field was complete.
    #[error("truncated message while reading {0}")]
    Truncated(&'static str),
    /// The payload had bytes left after a complete message.
    #[error("{0} trailing bytes after message")]
    Trailing(usize),
    /// A tag could not be encoded or decoded.
    #[error("tag error: {0}")]
    Tag(#[from] TagError),
    /// A message field exceeded its wire-format limit.
    #[error("message is too large: {0}")]
    TooLarge(usize),
    /// The HELLO hash length prefix was not 16.
    #[error("invalid hash length prefix: {0}")]
    InvalidHashLength(u8),
    /// The declared tag count did not match the encoded tags.
    #[error("tag count mismatch: expected {expected}, got {actual}")]
    TagCountMismatch {
        /// Tag count declared in the message.
        expected: usize,
        /// Number of tags actually decoded.
        actual: usize,
    },
    /// The message uses an optional variant this crate does not implement.
    #[error("unsupported message variant: {0}")]
    Unsupported(&'static str),
    /// A part range did not match its data length.
    #[error("invalid part range {start}..{end} with {actual} data bytes")]
    InvalidRange {
        /// Inclusive start offset.
        start: u64,
        /// Exclusive end offset.
        end: u64,
        /// Bytes actually received.
        actual: usize,
    },
    /// A hash-set file identifier was malformed or inconsistent.
    #[error("invalid file identifier: {0}")]
    InvalidFileIdentifier(&'static str),
    /// AICH recovery data was malformed.
    #[error("invalid AICH recovery data: {0}")]
    InvalidAichRecovery(&'static str),
    /// A compressed file part could not be decoded.
    #[error("invalid compressed part: {0}")]
    InvalidCompressedPart(&'static str),
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_empty(&self) -> bool {
        self.offset >= self.bytes.len()
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.offset
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], MessageError> {
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(MessageError::Truncated(what))?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, MessageError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, MessageError> {
        let bytes = self.take(2, what)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, MessageError> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn hash16(&mut self, what: &'static str) -> Result<[u8; 16], MessageError> {
        let bytes = self.take(16, what)?;
        let mut hash = [0_u8; 16];
        hash.copy_from_slice(bytes);
        Ok(hash)
    }

    fn u64(&mut self, what: &'static str) -> Result<u64, MessageError> {
        let bytes = self.take(8, what)?;
        Ok(u64::from_le_bytes(
            bytes.try_into().expect("fixed length slice"),
        ))
    }

    fn hash20(&mut self, what: &'static str) -> Result<[u8; 20], MessageError> {
        let bytes = self.take(20, what)?;
        let mut hash = [0_u8; 20];
        hash.copy_from_slice(bytes);
        Ok(hash)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;
    use crate::tags::{TagName, TagValue, encode_tags};

    const HASH: [u8; 16] = [0xAB; 16];

    #[test]
    fn get_sources_uses_a_hash_and_u32_size() {
        let packet = get_sources_request(HASH, 1234);
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, crate::wire::opcode::GET_SOURCES);
        let mut expected = Vec::from(HASH);
        expected.extend_from_slice(&1234_u32.to_le_bytes());
        assert_eq!(packet.payload, expected);
    }

    #[test]
    fn get_sources_uses_v2large_above_four_gib() {
        let size = 5_000_000_000_u64;
        let packet = get_sources_request(HASH, size);
        let mut expected = Vec::from(HASH);
        expected.extend_from_slice(&0_u32.to_le_bytes());
        expected.extend_from_slice(&size.to_le_bytes());
        assert_eq!(packet.payload, expected);

        let boundary = get_sources_request(HASH, u64::from(u32::MAX) + 1);
        assert_eq!(boundary.payload.len(), 28);
    }

    #[test]
    fn login_request_encodes_its_header_and_tags() {
        let tags = default_login_tags("shaul/2.0.0");
        let request = LoginRequest {
            user_hash: [1; 16],
            client_id: 0,
            tcp_port: 0,
            tags: tags.clone(),
        };
        let packet = request.encode().unwrap();
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, crate::wire::opcode::LOGIN_REQUEST);

        let mut expected = Vec::from([1_u8; 16]);
        expected.extend_from_slice(&0_u32.to_le_bytes());
        expected.extend_from_slice(&0_u16.to_le_bytes());
        expected.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        expected.extend(encode_tags(&tags).unwrap());
        assert_eq!(packet.payload, expected);
    }

    #[test]
    fn default_login_tags_identify_the_client_honestly() {
        let tags = default_login_tags("shaul/2.0.0");
        assert!(tags.contains(&Tag {
            name: TagName::Id(0x01),
            value: TagValue::String("shaul/2.0.0".to_string()),
        }));
        assert!(tags.contains(&Tag {
            name: TagName::Id(0x11),
            value: TagValue::U32(EDONKEY_VERSION),
        }));
        assert!(tags.contains(&Tag {
            name: TagName::Id(0x20),
            value: TagValue::U32(SERVER_FLAGS),
        }));
        assert!(!tags.iter().any(|tag| tag.name == TagName::Id(0xFB)));
    }

    #[test]
    fn parses_id_change_and_ignores_trailing_fields() {
        let payload = [0x78, 0x56, 0x34, 0x12, 0xFF];
        assert_eq!(
            parse_id_change(&payload).unwrap(),
            IdChange {
                client_id: 0x1234_5678
            }
        );
        assert!(parse_id_change(&[0x01, 0x02]).is_err());
    }

    #[test]
    fn parses_high_id_sources_in_network_byte_order() {
        let mut payload = Vec::from(HASH);
        payload.push(1);
        payload.extend_from_slice(&[3, 193, 202, 81]);
        payload.extend_from_slice(&4662_u16.to_le_bytes());

        let found = parse_found_sources(&payload).unwrap();
        assert_eq!(
            found.sources[0].ipv4(),
            Some(Ipv4Addr::new(3, 193, 202, 81))
        );
    }

    #[test]
    fn parses_high_and_low_id_sources() {
        let mut payload = Vec::from(HASH);
        payload.push(2);
        payload.extend_from_slice(&[1, 2, 3, 4]);
        payload.extend_from_slice(&4662_u16.to_le_bytes());
        payload.extend_from_slice(&0x0000_1234_u32.to_le_bytes());
        payload.extend_from_slice(&4662_u16.to_le_bytes());

        let found = parse_found_sources(&payload).unwrap();
        assert_eq!(found.hash, HASH);
        assert_eq!(found.sources.len(), 2);
        assert!(!found.sources[0].is_low_id());
        assert_eq!(found.sources[0].ipv4(), Some(Ipv4Addr::new(1, 2, 3, 4)));
        assert_eq!(
            found.sources[0].socket_addr(),
            Some(SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 4662))
        );
        assert!(found.sources[1].is_low_id());
        assert_eq!(found.sources[1].ipv4(), None);
    }

    #[test]
    fn parses_zero_source_replies() {
        let mut payload = Vec::from(HASH);
        payload.push(0);
        let found = parse_found_sources(&payload).unwrap();
        assert!(found.sources.is_empty());
    }

    #[test]
    fn rejects_malformed_source_replies() {
        assert!(parse_found_sources(&HASH).is_err());

        let mut truncated = Vec::from(HASH);
        truncated.push(1);
        truncated.extend_from_slice(&0x0102_0304_u32.to_le_bytes());
        assert!(parse_found_sources(&truncated).is_err());

        let mut trailing = Vec::from(HASH);
        trailing.push(0);
        trailing.push(0xFF);
        assert!(parse_found_sources(&trailing).is_err());
    }

    fn hello() -> Hello {
        Hello {
            user_hash: [1; 16],
            client_id: 0x0102_0304,
            tcp_port: 0,
            tags: vec![crate::tags::Tag {
                name: crate::tags::TagName::Id(0x01),
                value: crate::tags::TagValue::String("shaul".to_string()),
            }],
            server_ip: Ipv4Addr::new(5, 6, 7, 8),
            server_port: 4661,
        }
    }

    fn hello_answer() -> HelloAnswer {
        HelloAnswer {
            user_hash: [2; 16],
            client_id: 5,
            tcp_port: 5000,
            tags: vec![],
            server_ip: Ipv4Addr::new(9, 8, 7, 6),
            server_port: 4661,
        }
    }

    #[test]
    fn hello_packets_include_a_tag_count() {
        let packet = build_hello(&hello()).unwrap();
        assert_eq!(&packet.payload[23..27], &1_u32.to_le_bytes());

        let answer = build_hello_answer(&hello_answer()).unwrap();
        assert_eq!(&answer.payload[22..26], &0_u32.to_le_bytes());

        let mut mismatched = build_hello(&hello()).unwrap().payload;
        mismatched[23..27].copy_from_slice(&2_u32.to_le_bytes());
        assert!(matches!(
            parse_hello(&mismatched),
            Err(MessageError::TagCountMismatch { .. })
        ));
    }

    #[test]
    fn hello_round_trips_with_its_hash_length_prefix() {
        let packet = build_hello(&hello()).unwrap();
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, crate::wire::opcode::HELLO);
        assert_eq!(packet.payload[0], 0x10);
        assert_eq!(parse_hello(&packet.payload).unwrap(), hello());
    }

    #[test]
    fn hello_answer_round_trips_with_the_server_address() {
        let packet = build_hello_answer(&hello_answer()).unwrap();
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, crate::wire::opcode::HELLO_ANSWER);
        assert_eq!(parse_hello_answer(&packet.payload).unwrap(), hello_answer());
    }

    #[test]
    fn hello_messages_reject_truncated_or_malformed_payloads() {
        assert!(parse_hello(&[0x10; 20]).is_err());
        assert!(parse_hello(&[0x11, 0, 0]).is_err());
        assert!(parse_hello_answer(&[0; 20]).is_err());

        let mut truncated = build_hello_answer(&hello_answer()).unwrap().payload;
        truncated.truncate(truncated.len() - 1);
        assert!(parse_hello_answer(&truncated).is_err());
    }

    #[test]
    fn emule_info_round_trips_as_info_and_answer() {
        let info = EmuleInfo {
            client_version: 1,
            protocol_version: 1,
            tags: vec![crate::tags::Tag {
                name: crate::tags::TagName::Id(0x23),
                value: crate::tags::TagValue::U32(3),
            }],
        };
        let packet = build_emule_info(&info, false).unwrap();
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EMULE);
        assert_eq!(packet.opcode, crate::wire::opcode::EMULE_INFO);
        assert_eq!(parse_emule_info(&packet.payload).unwrap(), info);

        let answer = build_emule_info(&info, true).unwrap();
        assert_eq!(answer.opcode, crate::wire::opcode::EMULE_INFO_ANSWER);
        assert_eq!(parse_emule_info(&answer.payload).unwrap(), info);
    }

    #[test]
    fn emule_info_rejects_os_info_and_tag_count_mismatches() {
        let mut os_info = vec![1, 0xFF];
        os_info.extend_from_slice(&0_u32.to_le_bytes());
        assert!(matches!(
            parse_emule_info(&os_info),
            Err(MessageError::Unsupported(_))
        ));

        let mut mismatch = vec![1, 1];
        mismatch.extend_from_slice(&5_u32.to_le_bytes());
        assert!(matches!(
            parse_emule_info(&mismatch),
            Err(MessageError::TagCountMismatch { .. })
        ));
    }

    #[test]
    fn hash_carrying_requests_encode_the_file_hash() {
        let start = start_upload_request(HASH);
        assert_eq!(start.opcode, crate::wire::opcode::START_UPLOAD_REQ);
        assert_eq!(start.payload, HASH.to_vec());

        let hashset = hashset_request(HASH);
        assert_eq!(hashset.opcode, crate::wire::opcode::HASHSET_REQUEST);
        assert_eq!(hashset.payload, HASH.to_vec());

        let no_file = file_req_ans_no_file(HASH);
        assert_eq!(no_file.opcode, crate::wire::opcode::FILE_REQ_ANS_NO_FILE);
        assert_eq!(no_file.payload, HASH.to_vec());
        assert_eq!(parse_file_req_ans_no_file(&no_file.payload).unwrap(), HASH);
    }

    #[test]
    fn parses_queue_rankings_and_rejects_short_payloads() {
        assert_eq!(
            parse_queue_ranking(&[0x34, 0x12, 0, 0, 0, 0]).unwrap(),
            0x1234
        );
        assert!(parse_queue_ranking(&[0x34]).is_err());
    }

    #[test]
    fn parses_legacy_hashset_answers() {
        let mut payload = 2_u16.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0x11; 16]);
        payload.extend_from_slice(&[0x22; 16]);
        assert_eq!(
            parse_hashset_answer(&payload).unwrap(),
            vec![[0x11; 16], [0x22; 16]]
        );

        let mut truncated = payload.clone();
        truncated.pop();
        assert!(parse_hashset_answer(&truncated).is_err());

        let mut trailing = payload.clone();
        trailing.push(0);
        assert!(parse_hashset_answer(&trailing).is_err());
    }

    #[test]
    fn parses_hashset_answers_with_a_leading_file_hash() {
        let file_hash = [0x33; 16];
        let mut payload = file_hash.to_vec();
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&[0x44; 16]);
        assert_eq!(parse_hashset_answer(&payload).unwrap(), vec![[0x44; 16]]);

        // A peer with no completed parts answers with a zero count.
        let mut empty = file_hash.to_vec();
        empty.extend_from_slice(&0_u16.to_le_bytes());
        assert!(parse_hashset_answer(&empty).unwrap().is_empty());

        let mut truncated = payload.clone();
        truncated.pop();
        assert!(parse_hashset_answer(&truncated).is_err());
    }

    #[test]
    fn request_parts_encode_three_ranges() {
        let ranges = [(0_u32, 184_320_u32), (184_320, 368_640), (0, 0)];
        let packet = request_parts_32(HASH, ranges);
        assert_eq!(packet.opcode, crate::wire::opcode::REQUEST_PARTS);
        let mut expected = Vec::from(HASH);
        for (start, _) in ranges {
            expected.extend_from_slice(&start.to_le_bytes());
        }
        for (_, end) in ranges {
            expected.extend_from_slice(&end.to_le_bytes());
        }
        assert_eq!(packet.payload, expected);

        let ranges64 = [(5_000_000_000_u64, 5_000_184_320_u64), (0, 0), (0, 0)];
        let packet64 = request_parts_64(HASH, ranges64);
        assert_eq!(packet64.opcode, crate::wire::opcode::REQUEST_PARTS_I64);
        let mut expected64 = Vec::from(HASH);
        for (start, _) in ranges64 {
            expected64.extend_from_slice(&start.to_le_bytes());
        }
        for (_, end) in ranges64 {
            expected64.extend_from_slice(&end.to_le_bytes());
        }
        assert_eq!(packet64.payload, expected64);
    }

    #[test]
    fn parses_zlib_compressed_parts() {
        use std::io::Write;

        let data = vec![0xAB; 1000];
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&data).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut payload = Vec::from(HASH);
        payload.extend_from_slice(&100_u32.to_le_bytes());
        payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        payload.extend_from_slice(&compressed);
        let part = parse_compressed_part_32(&payload).unwrap();
        assert_eq!((part.start, part.end), (100, 1100));
        assert_eq!(part.data, data);

        let mut payload = Vec::from(HASH);
        payload.extend_from_slice(&5_000_000_000_u64.to_le_bytes());
        payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        payload.extend_from_slice(&compressed);
        let part = parse_compressed_part_64(&payload).unwrap();
        assert_eq!((part.start, part.end), (5_000_000_000, 5_000_001_000));
        assert_eq!(part.data, data);

        let mut wrong_size = Vec::from(HASH);
        wrong_size.extend_from_slice(&0_u32.to_le_bytes());
        wrong_size.extend_from_slice(&1_u32.to_le_bytes());
        wrong_size.extend_from_slice(&compressed);
        assert!(parse_compressed_part_32(&wrong_size).is_err());

        let mut corrupt = Vec::from(HASH);
        corrupt.extend_from_slice(&0_u32.to_le_bytes());
        corrupt.extend_from_slice(&(data.len() as u32).to_le_bytes());
        corrupt.extend_from_slice(b"not zlib");
        assert!(parse_compressed_part_32(&corrupt).is_err());
    }

    #[test]
    fn parses_32_and_64_bit_sending_parts() {
        let data = vec![0xAA; 10];
        let mut payload = Vec::from(HASH);
        payload.extend_from_slice(&100_u32.to_le_bytes());
        payload.extend_from_slice(&110_u32.to_le_bytes());
        payload.extend_from_slice(&data);
        let part = parse_sending_part_32(&payload).unwrap();
        assert_eq!(part.hash, HASH);
        assert_eq!((part.start, part.end), (100, 110));
        assert_eq!(part.data, data);

        let mut truncated = payload.clone();
        truncated.pop();
        assert!(parse_sending_part_32(&truncated).is_err());

        let start = 5_000_000_000_u64;
        let end = start + 10;
        let mut payload64 = Vec::from(HASH);
        payload64.extend_from_slice(&start.to_le_bytes());
        payload64.extend_from_slice(&end.to_le_bytes());
        payload64.extend_from_slice(&data);
        let part64 = parse_sending_part_64(&payload64).unwrap();
        assert_eq!((part64.start, part64.end), (start, end));
        assert_eq!(part64.data, data);
        assert!(parse_sending_part_64(&payload64[..payload64.len() - 1]).is_err());
    }

    #[test]
    fn parses_file_status_bitmaps() {
        let mut payload = Vec::from(HASH);
        payload.extend_from_slice(&10_u16.to_le_bytes());
        payload.extend_from_slice(&[0b1010_1010, 0b0000_0011]);
        let status = parse_file_status(&payload).unwrap();
        assert_eq!(status.hash, HASH);
        assert_eq!(status.part_count, 10);
        assert_eq!(status.parts, vec![0b1010_1010, 0b0000_0011]);

        let mut truncated = payload.clone();
        truncated.pop();
        assert!(parse_file_status(&truncated).is_err());
    }

    fn hex16(value: &str) -> [u8; 16] {
        hex::decode(value).unwrap().try_into().unwrap()
    }

    fn hex20(value: &str) -> [u8; 20] {
        hex::decode(value).unwrap().try_into().unwrap()
    }

    #[test]
    fn hashset2_request_encodes_the_file_identifier_and_options() {
        let file = FileIdentifier {
            hash: [0x11; 16],
            size: Some(9_728_001),
            aich: Some([0x22; 20]),
        };
        let packet = hashset_request2(&file, 0x03);
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EMULE);
        assert_eq!(packet.opcode, crate::wire::opcode::HASHSET_REQUEST2);

        let mut expected = vec![0x07];
        expected.extend_from_slice(&[0x11; 16]);
        expected.extend_from_slice(&9_728_001_u64.to_le_bytes());
        expected.extend_from_slice(&[0x22; 20]);
        expected.push(0x03);
        assert_eq!(packet.payload, expected);
    }

    #[test]
    fn parses_the_reference_aich_only_hashset2_answer() {
        let payload = hex::decode(concat!(
            "07",
            "07149b89efa248c03d7e2c5e734d2d88",
            "0170940000000000",
            "36a67f10dad352f8acbbdec10dec658db444c065",
            "02",
            "36a67f10dad352f8acbbdec10dec658db444c065",
            "0200",
            "6621b0c57ea19cbfda1d8c48b0c02821ce472c1a",
            "b48f491783e98de10682f2d4455dfce5bdc3c233"
        ))
        .unwrap();

        let answer = parse_hashset_answer2(&payload).unwrap();
        assert_eq!(answer.file.hash, hex16("07149b89efa248c03d7e2c5e734d2d88"));
        assert_eq!(answer.file.size, Some(9_728_001));
        assert_eq!(
            answer.file.aich,
            Some(hex20("36a67f10dad352f8acbbdec10dec658db444c065"))
        );
        assert_eq!(answer.options, 0x02);
        assert!(answer.md4.is_none());
        let aich = answer.aich.unwrap();
        assert_eq!(
            aich.master,
            hex20("36a67f10dad352f8acbbdec10dec658db444c065")
        );
        assert_eq!(
            aich.part_hashes,
            vec![
                hex20("6621b0c57ea19cbfda1d8c48b0c02821ce472c1a"),
                hex20("b48f491783e98de10682f2d4455dfce5bdc3c233")
            ]
        );
    }

    #[test]
    fn parses_both_hash_sets_in_order() {
        let mut payload = vec![0x07];
        payload.extend_from_slice(&[0x33; 16]);
        payload.extend_from_slice(&123_u64.to_le_bytes());
        payload.extend_from_slice(&[0x44; 20]);
        payload.push(0x03);
        payload.extend_from_slice(&[0x33; 16]);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&[0x55; 16]);
        payload.extend_from_slice(&[0x44; 20]);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&[0x66; 20]);

        let answer = parse_hashset_answer2(&payload).unwrap();
        let md4 = answer.md4.unwrap();
        assert_eq!(md4.hash, [0x33; 16]);
        assert_eq!(md4.hashes, vec![[0x55; 16]]);
        let aich = answer.aich.unwrap();
        assert_eq!(aich.master, [0x44; 20]);
        assert_eq!(aich.part_hashes, vec![[0x66; 20]]);
    }

    #[test]
    fn rejects_malformed_hashset2_answers() {
        let mut reserved = vec![0x0F];
        reserved.extend_from_slice(&[0; 40]);
        assert!(matches!(
            parse_hashset_answer2(&reserved),
            Err(MessageError::InvalidFileIdentifier(_))
        ));
        assert!(parse_hashset_answer2(&[0x07, 0x00]).is_err());

        let mut mismatched = vec![0x07];
        mismatched.extend_from_slice(&[0x33; 16]);
        mismatched.extend_from_slice(&123_u64.to_le_bytes());
        mismatched.extend_from_slice(&[0x44; 20]);
        mismatched.push(0x01);
        mismatched.extend_from_slice(&[0x99; 16]);
        assert!(parse_hashset_answer2(&mismatched).is_err());

        let mut trailing = vec![0x07];
        trailing.extend_from_slice(&[0x33; 16]);
        trailing.push(0);
        assert!(parse_hashset_answer2(&trailing).is_err());
    }

    #[test]
    fn aich_request_encodes_hash_part_and_master() {
        let packet = aich_request(HASH, 3, [0x22; 20]);
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, crate::wire::opcode::AICH_REQUEST);
        let mut expected = Vec::from(HASH);
        expected.extend_from_slice(&3_u16.to_le_bytes());
        expected.extend_from_slice(&[0x22; 20]);
        assert_eq!(packet.payload, expected);
        assert_eq!(packet.payload.len(), 38);
    }

    #[test]
    fn parses_aich_failure_and_normal_recovery() {
        let hash = [0x11; 16];
        assert_eq!(
            parse_aich_answer(&hash, false).unwrap(),
            AichAnswerParse::Failure(hash)
        );

        let master = [0x22; 20];
        let mut payload = Vec::from(hash);
        payload.extend_from_slice(&3_u16.to_le_bytes());
        payload.extend_from_slice(&master);
        payload.extend_from_slice(&2_u16.to_le_bytes());
        payload.extend_from_slice(&2_u16.to_le_bytes());
        payload.extend_from_slice(&[0xAA; 20]);
        payload.extend_from_slice(&3_u16.to_le_bytes());
        payload.extend_from_slice(&[0xBB; 20]);
        payload.extend_from_slice(&0_u16.to_le_bytes());

        let AichAnswerParse::Success(answer) = parse_aich_answer(&payload, false).unwrap() else {
            panic!("expected recovery data");
        };
        assert_eq!(answer.hash, hash);
        assert_eq!(answer.part, 3);
        assert_eq!(answer.master, master);
        assert_eq!(
            answer.recovery,
            vec![
                AichRecoveryEntry {
                    identifier: 2,
                    hash: [0xAA; 20]
                },
                AichRecoveryEntry {
                    identifier: 3,
                    hash: [0xBB; 20]
                }
            ]
        );
    }

    fn append_source_exchange_entry(
        payload: &mut Vec<u8>,
        version: u8,
        entry: &SourceExchangeEntry,
    ) {
        payload.extend_from_slice(&entry.client_id.to_le_bytes());
        payload.extend_from_slice(&entry.port.to_le_bytes());
        payload.extend_from_slice(&entry.server_ip.to_le_bytes());
        payload.extend_from_slice(&entry.server_port.to_le_bytes());
        if version >= 2 {
            payload.extend_from_slice(entry.user_hash.as_ref().expect("version 2+ user hash"));
        }
        if version >= 4 {
            payload.push(entry.crypt_options.expect("version 4 crypt options"));
        }
    }

    #[test]
    fn source_exchange2_request_encodes_hash_version_and_options() {
        let packet = request_sources2(HASH);
        assert_eq!(packet.protocol, crate::wire::PROTOCOL_EMULE);
        assert_eq!(packet.opcode, crate::wire::opcode::REQUESTS_SOURCES2);
        let mut expected = Vec::from(HASH);
        expected.push(SOURCE_EXCHANGE2_REQUEST_VERSION);
        expected.extend_from_slice(&0_u16.to_le_bytes());
        assert_eq!(packet.payload, expected);
    }

    #[test]
    fn parses_source_exchange2_answers_for_each_version() {
        let hash = [0x11; 16];
        let entry = SourceExchangeEntry {
            client_id: u32::from_le_bytes([10, 0, 0, 1]),
            port: 4662,
            server_ip: u32::from_le_bytes([192, 168, 0, 1]),
            server_port: 4661,
            user_hash: Some([0x22; 16]),
            crypt_options: Some(0x05),
        };

        let mut payload = vec![4];
        payload.extend_from_slice(&hash);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        append_source_exchange_entry(&mut payload, 4, &entry);
        let answer = parse_sources_answer2(&payload).unwrap();
        assert_eq!(answer.version, 4);
        assert_eq!(answer.hash, hash);
        assert_eq!(answer.sources, vec![entry]);
        assert_eq!(
            answer.sources[0].socket_addr(),
            Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 4662))
        );
        assert_eq!(answer.sources[0].user_hash, Some([0x22; 16]));
        assert_eq!(answer.sources[0].crypt_options, Some(0x05));

        let version2 = SourceExchangeEntry {
            crypt_options: None,
            ..entry
        };
        let mut payload = vec![2];
        payload.extend_from_slice(&hash);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        append_source_exchange_entry(&mut payload, 2, &version2);
        assert_eq!(
            parse_sources_answer2(&payload).unwrap().sources,
            vec![version2]
        );

        let version1 = SourceExchangeEntry {
            user_hash: None,
            ..version2
        };
        let mut payload = vec![1];
        payload.extend_from_slice(&hash);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        append_source_exchange_entry(&mut payload, 1, &version1);
        assert_eq!(
            parse_sources_answer2(&payload).unwrap().sources,
            vec![version1]
        );
    }

    #[test]
    fn classifies_low_id_source_exchange_entries() {
        let low = SourceExchangeEntry {
            client_id: 0x00AB_CDEF,
            port: 4662,
            server_ip: 0,
            server_port: 0,
            user_hash: None,
            crypt_options: None,
        };
        assert!(low.is_low_id());
        assert_eq!(low.socket_addr(), None);

        let high = SourceExchangeEntry {
            client_id: u32::from_le_bytes([127, 0, 0, 1]),
            ..low
        };
        assert!(!high.is_low_id());
        assert_eq!(
            high.socket_addr(),
            Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4662))
        );
    }

    #[test]
    fn rejects_malformed_source_exchange2_answers() {
        let hash = [0x11; 16];
        for version in [0_u8, 5] {
            let mut payload = vec![version];
            payload.extend_from_slice(&hash);
            payload.extend_from_slice(&0_u16.to_le_bytes());
            assert!(matches!(
                parse_sources_answer2(&payload),
                Err(MessageError::Unsupported("source exchange version"))
            ));
        }

        let mut truncated = vec![1];
        truncated.extend_from_slice(&hash);
        truncated.extend_from_slice(&1_u16.to_le_bytes());
        assert!(matches!(
            parse_sources_answer2(&truncated),
            Err(MessageError::Truncated(_))
        ));

        let mut trailing = vec![1];
        trailing.extend_from_slice(&hash);
        trailing.extend_from_slice(&0_u16.to_le_bytes());
        trailing.push(0xFF);
        assert!(matches!(
            parse_sources_answer2(&trailing),
            Err(MessageError::Trailing(1))
        ));
    }

    #[test]
    fn parses_aich_large_recovery_and_rejects_malformed() {
        let hash = [0x11; 16];
        let master = [0x22; 20];
        let mut payload = Vec::from(hash);
        payload.extend_from_slice(&3_u16.to_le_bytes());
        payload.extend_from_slice(&master);
        payload.extend_from_slice(&0_u16.to_le_bytes());
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&4_u32.to_le_bytes());
        payload.extend_from_slice(&[0xAA; 20]);

        let AichAnswerParse::Success(answer) = parse_aich_answer(&payload, true).unwrap() else {
            panic!("expected recovery data");
        };
        assert_eq!(
            answer.recovery,
            vec![AichRecoveryEntry {
                identifier: 4,
                hash: [0xAA; 20]
            }]
        );

        let mut root_entry = Vec::from(hash);
        root_entry.extend_from_slice(&3_u16.to_le_bytes());
        root_entry.extend_from_slice(&master);
        root_entry.extend_from_slice(&1_u16.to_le_bytes());
        root_entry.extend_from_slice(&1_u16.to_le_bytes());
        root_entry.extend_from_slice(&[0xAA; 20]);
        root_entry.extend_from_slice(&0_u16.to_le_bytes());
        assert!(parse_aich_answer(&root_entry, false).is_err());

        assert!(parse_aich_answer(&payload[..payload.len() - 1], true).is_err());
    }

    #[test]
    fn advertises_and_parses_crypt_layer_capabilities() {
        let tags = default_emule_tags();
        let misc = tags
            .iter()
            .find(|tag| tag.name == TagName::Id(emule_tag_id::MISCOPTIONS2))
            .expect("MISCOPTIONS2 tag");
        assert!(matches!(
            &misc.value,
            TagValue::U32(value) if *value == DEFAULT_MISCOPTIONS2
        ));
        let options = parse_crypt_options(&tags);
        assert!(options.supports);
        assert!(options.requests);
        assert!(!options.requires);

        let requires = vec![Tag {
            name: TagName::Id(emule_tag_id::MISCOPTIONS2),
            value: TagValue::U32(misc_options2::REQUIRES_CRYPT_LAYER),
        }];
        assert_eq!(
            parse_crypt_options(&requires),
            CryptOptions {
                supports: false,
                requests: false,
                requires: true,
            }
        );
        assert_eq!(parse_crypt_options(&[]), CryptOptions::default());
    }

    #[test]
    fn source_exchange_entries_expose_the_server_for_low_ids() {
        let entry = SourceExchangeEntry {
            client_id: 0x0012_3456,
            port: 0,
            server_ip: u32::from_le_bytes([10, 0, 0, 1]),
            server_port: 4661,
            user_hash: None,
            crypt_options: None,
        };
        assert!(entry.is_low_id());
        assert_eq!(
            entry.server_socket_addr(),
            Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 4661))
        );

        let unknown = SourceExchangeEntry {
            server_ip: 0,
            ..entry
        };
        assert_eq!(unknown.server_socket_addr(), None);
    }

    #[test]
    fn builds_and_parses_server_callback_packets() {
        let packet = callback_request(0x0012_3456);
        assert_eq!(packet.protocol, PROTOCOL_EDONKEY);
        assert_eq!(packet.opcode, opcode::CALLBACK_REQUEST);
        assert_eq!(packet.payload, 0x0012_3456_u32.to_le_bytes());

        let mut payload = vec![10, 0, 0, 1];
        payload.extend_from_slice(&4662_u16.to_le_bytes());
        let requested = parse_callback_requested(&payload).unwrap();
        assert_eq!(
            requested.address,
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 4662)
        );
        assert!(parse_callback_requested(&payload[..5]).is_err());

        // eMule documents OP_CALLBACK_FAIL without a payload; some servers
        // echo the target client ID.
        assert!(parse_callback_failed(&[]).is_ok());
        assert!(parse_callback_failed(&0x0012_3456_u32.to_le_bytes()).is_ok());
        assert!(parse_callback_failed(&[0; 3]).is_err());
    }
}
