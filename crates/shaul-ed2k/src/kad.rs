//! Kad (Kademlia DHT) packet code and a query-only Kad client.
//!
//! shaul only reads from Kad: it bootstraps, walks the routing table towards a
//! file hash, and asks the closest nodes for sources. It never publishes
//! sources, keywords or notes, and it never answers Kad requests.
//!
//! Wire format (Kad2):
//!
//! ```text
//! packet   := 0xE4 opcode payload | 0xE5 opcode zlib(payload)
//! contact  := <id 16><ip 4><udp port 2><tcp port 2><kad version 1>
//! ```
//!
//! All integers are little-endian. IP addresses are eMule host-order `uint32`
//! values, so the four octets appear in reverse dotted order. Outgoing
//! requests to Kad2 nodes are obfuscated with `MD5(target node ID || random)`
//! and RC4; responses are parsed in plain or compressed form.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::crypt::Rc4;

/// First byte of every Kad UDP packet.
pub const KADEMLIA_HEADER: u8 = 0xE4;
/// First byte of a zlib-compressed Kad UDP packet.
pub const OP_KADEMLIAPACKEDPROT: u8 = 0xE5;

/// `KADEMLIA2_BOOTSTRAP_REQ`; payload is empty.
pub const OP_BOOTSTRAP_REQ: u8 = 0x01;
/// `KADEMLIA2_BOOTSTRAP_RES`.
pub const OP_BOOTSTRAP_RES: u8 = 0x09;
/// `KADEMLIA2_REQ`: node/value lookup.
pub const OP_FIND_VALUE_REQ: u8 = 0x21;
/// `KADEMLIA2_RES`: node lookup answer.
pub const OP_FIND_VALUE_RES: u8 = 0x29;
/// `KADEMLIA2_SEARCH_SOURCE_REQ`: ask a node for file sources.
pub const OP_SEARCH_SOURCE_REQ: u8 = 0x34;
/// `KADEMLIA2_SEARCH_RES`: file source answer.
pub const OP_SEARCH_SOURCE_RES: u8 = 0x3B;

/// Requested contact count for a find-value lookup (`KADEMLIA_FIND_VALUE`).
const FIND_VALUE_CONTACT_COUNT: u8 = 0x02;
/// Requested contact count when a lookup asks for more candidates
/// (`KADEMLIA_FIND_VALUE_MORE`).
const FIND_VALUE_MORE_CONTACT_COUNT: u8 = 0x0B;

/// Minimum Kad version that speaks the Kad2 opcodes used here.
pub const MIN_KAD_VERSION: u8 = 2;
/// Minimum Kad version that accepts Kad2 UDP obfuscation.
pub const KAD_OBFUSCATION_MIN_VERSION: u8 = 6;

/// Sync value of an obfuscated Kad2 UDP packet.
const MAGIC_UDP_SYNC: u32 = 0x395F_2EC1;
/// Kad UDP passes `bSkipDiscard = true` to `RC4CreateKey`, so no keystream
/// bytes are discarded (unlike the TCP CryptLayer handshake).
const UDP_KEY_DISCARD: usize = 0;

const TAG_SOURCEUPORT: u8 = 0xFC;
const TAG_SOURCEPORT: u8 = 0xFD;
const TAG_SOURCEIP: u8 = 0xFE;
const TAG_SOURCETYPE: u8 = 0xFF;

const TAGTYPE_HASH: u8 = 0x01;
const TAGTYPE_STRING: u8 = 0x02;
const TAGTYPE_UINT32: u8 = 0x03;
const TAGTYPE_FLOAT32: u8 = 0x04;
const TAGTYPE_UINT16: u8 = 0x08;
const TAGTYPE_UINT8: u8 = 0x09;
const TAGTYPE_BSOB: u8 = 0x0A;
const TAGTYPE_UINT64: u8 = 0x0B;

const MAX_DATAGRAM: usize = 64 * 1024;
const MAX_LOOKUP_ROUNDS: usize = 30;
const LOOKUP_BATCH: usize = 32;
const SOURCE_LOOKUP_NODES: usize = 32;
/// Number of responsive nodes asked for more candidates per round.
const MORE_PER_ROUND: usize = 4;
const MAX_SOURCES: usize = 256;
/// Upper bound for one lookup round; dead nodes should not stall the walk.
const LOOKUP_ROUND_TIMEOUT: Duration = Duration::from_secs(1);
/// eMule only asks nodes within this distance of the file key for sources
/// (`SEARCHTOLERANCE`, compared against the high 32 bits of the XOR distance).
const SEARCH_TOLERANCE: u32 = 16_777_216;

/// A Kad node: its 128-bit ID, UDP endpoint, TCP port and protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KadContact {
    /// 128-bit Kad node ID.
    pub id: [u8; 16],
    /// UDP endpoint used for Kad packets.
    pub addr: SocketAddrV4,
    /// TCP port used for ED2K transfers.
    pub tcp_port: u16,
    /// Kad protocol version; Kad2 opcodes require at least 2.
    pub version: u8,
}

impl KadContact {
    /// Returns the XOR distance to `other` as four 32-bit words, most
    /// significant word first. Kad IDs are compared as little-endian words,
    /// matching eMule's `CUInt128` ordering.
    pub fn distance_to(&self, other: &[u8; 16]) -> [u32; 4] {
        let mut distance = [0_u32; 4];
        for (index, word) in distance.iter_mut().enumerate() {
            let start = index * 4;
            let left = u32::from_le_bytes(self.id[start..start + 4].try_into().expect("4 bytes"));
            let right = u32::from_le_bytes(other[start..start + 4].try_into().expect("4 bytes"));
            *word = left ^ right;
        }
        distance
    }
}

/// Whether an address is publicly routable enough to be a Kad contact.
/// Loopback is kept so hermetic tests can use local mock nodes.
fn is_allowed_ip(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let carrier_nat = octets[0] == 100 && (octets[1] & 0xC0) == 64;
    !ip.is_unspecified()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !carrier_nat
        && octets[0] != 0
        && octets[0] < 240
}

/// A source returned by a Kad source search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KadSource {
    /// Peer IPv4 address.
    pub ip: Ipv4Addr,
    /// Kad UDP port advertised by the peer; zero when absent.
    pub udp_port: u16,
    /// ED2K TCP port to dial.
    pub tcp_port: u16,
}

impl KadSource {
    /// Returns the TCP address of the source.
    pub fn tcp_addr(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.ip, self.tcp_port)
    }
}

/// Kad client with a UDP socket and a learned contact list.
pub struct KadClient {
    socket: UdpSocket,
    contacts: Vec<KadContact>,
    timeout: Duration,
}

impl KadClient {
    /// Binds an ephemeral IPv4 UDP socket. `timeout` bounds each request round.
    pub async fn bind(timeout: Duration) -> io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        Ok(Self {
            socket,
            contacts: Vec::new(),
            timeout,
        })
    }

    /// Returns the learned contacts, in insertion order.
    pub fn contacts(&self) -> &[KadContact] {
        &self.contacts
    }

    /// Adds contacts, ignoring duplicates by node ID.
    pub fn add_contacts<I>(&mut self, contacts: I)
    where
        I: IntoIterator<Item = KadContact>,
    {
        let mut seen: HashSet<[u8; 16]> = self.contacts.iter().map(|c| c.id).collect();
        for contact in contacts {
            if contact.version >= MIN_KAD_VERSION
                && contact.addr.port() != 0
                && is_allowed_ip(*contact.addr.ip())
                && seen.insert(contact.id)
            {
                self.contacts.push(contact);
            }
        }
    }

    /// Sends a bootstrap request to each seed and learns the returned contacts.
    ///
    /// Returns the newly learned contacts, including the seeds' own entries.
    pub async fn bootstrap(&mut self, seeds: &[SocketAddrV4]) -> io::Result<Vec<KadContact>> {
        let requests: Vec<(SocketAddrV4, Vec<u8>)> = seeds
            .iter()
            .map(|seed| (*seed, bootstrap_request().to_vec()))
            .collect();
        self.bootstrap_requests(&requests).await
    }

    /// Bootstraps from contacts whose node IDs and Kad versions are known.
    ///
    /// Kad2 UDP obfuscation is used for contacts that support it.
    pub async fn bootstrap_contacts(
        &mut self,
        contacts: &[KadContact],
    ) -> io::Result<Vec<KadContact>> {
        let requests: Vec<(SocketAddrV4, Vec<u8>)> = contacts
            .iter()
            .map(|contact| {
                (
                    contact.addr,
                    encode_for_contact(contact, bootstrap_request().to_vec()),
                )
            })
            .collect();
        self.bootstrap_requests(&requests).await
    }

    async fn bootstrap_requests(
        &mut self,
        requests: &[(SocketAddrV4, Vec<u8>)],
    ) -> io::Result<Vec<KadContact>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let mut pending: HashSet<SocketAddrV4> = HashSet::new();
        for (seed, request) in requests {
            pending.insert(*seed);
            let _ = self.socket.send_to(request, *seed).await;
        }

        let known: HashSet<[u8; 16]> = self.contacts.iter().map(|contact| contact.id).collect();
        let deadline = Instant::now() + self.timeout;
        let mut learned = Vec::new();
        while !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut buffer = vec![0_u8; MAX_DATAGRAM];
            let (length, from) = match timeout(remaining, self.socket.recv_from(&mut buffer)).await
            {
                Ok(Ok(received)) => received,
                Ok(Err(error)) if is_transient_udp_error(&error) => continue,
                Ok(Err(error)) => return Err(error),
                Err(_) => break,
            };
            let SocketAddr::V4(from) = from else {
                continue;
            };
            if !pending.contains(&from) || kad_opcode(&buffer[..length]) != Some(OP_BOOTSTRAP_RES) {
                continue;
            }
            pending.remove(&from);
            if let Ok(contacts) = parse_bootstrap_response(&buffer[..length], from) {
                learned.extend(contacts);
            }
        }

        self.add_contacts(learned);
        Ok(self
            .contacts
            .iter()
            .copied()
            .filter(|contact| !known.contains(&contact.id))
            .collect())
    }

    /// Walks the DHT towards `target` and returns the contacts that answered,
    /// closest first. When nothing answered, the closest known contacts are
    /// returned instead.
    pub async fn lookup(
        &mut self,
        target: [u8; 16],
        max_queries: usize,
    ) -> io::Result<Vec<KadContact>> {
        let mut queried: HashSet<[u8; 16]> = HashSet::new();
        let mut responsive: Vec<KadContact> = Vec::new();
        let mut more_asked: HashSet<[u8; 16]> = HashSet::new();
        let mut budget = max_queries;
        for _ in 0..MAX_LOOKUP_ROUNDS {
            if budget == 0 {
                break;
            }
            let mut batch: Vec<KadContact> = self
                .contacts
                .iter()
                .copied()
                .filter(|contact| {
                    contact.version >= MIN_KAD_VERSION
                        && contact.addr.port() != 0
                        && !queried.contains(&contact.id)
                })
                .collect();
            sort_by_distance(&mut batch, &target);
            batch.truncate(LOOKUP_BATCH.min(budget));
            if batch.is_empty() {
                break;
            }

            let mut pending: HashSet<SocketAddrV4> = HashSet::new();
            for contact in &batch {
                queried.insert(contact.id);
                pending.insert(contact.addr);
                let request = encode_for_contact(contact, find_value_request(target, contact.id));
                let _ = self.socket.send_to(&request, contact.addr).await;
            }
            // When the closest candidates are dead, ask nodes that already
            // answered for a larger set of contacts closer to the target.
            let more_nodes: Vec<KadContact> = responsive
                .iter()
                .filter(|node| !more_asked.contains(&node.id))
                .take(MORE_PER_ROUND)
                .copied()
                .collect();
            for node in &more_nodes {
                more_asked.insert(node.id);
                pending.insert(node.addr);
                let request = encode_for_contact(node, find_value_request_more(target, node.id));
                let _ = self.socket.send_to(&request, node.addr).await;
            }
            budget -= batch.len();

            let deadline = Instant::now() + self.timeout.min(LOOKUP_ROUND_TIMEOUT);
            while !pending.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let mut buffer = vec![0_u8; MAX_DATAGRAM];
                let (length, from) =
                    match timeout(remaining, self.socket.recv_from(&mut buffer)).await {
                        Ok(Ok(received)) => received,
                        Ok(Err(error)) if is_transient_udp_error(&error) => continue,
                        Ok(Err(error)) => return Err(error),
                        Err(_) => break,
                    };
                let SocketAddr::V4(from) = from else {
                    continue;
                };
                if !pending.contains(&from)
                    || kad_opcode(&buffer[..length]) != Some(OP_FIND_VALUE_RES)
                {
                    continue;
                }
                pending.remove(&from);
                let parsed = parse_find_value_response(&buffer[..length], &target);
                if let Ok(contacts) = parsed {
                    if let Some(node) = batch.iter().find(|node| node.addr == from) {
                        responsive.push(*node);
                    }
                    self.add_contacts(contacts);
                }
            }
        }

        // Only nodes that answered are worth another request. Fall back to
        // the known list when the whole lookup went unanswered.
        let mut closest = if responsive.is_empty() {
            self.contacts.clone()
        } else {
            responsive
        };
        sort_by_distance(&mut closest, &target);
        Ok(closest)
    }

    /// Looks up `hash` in the DHT and returns the sources the closest nodes
    /// reported.
    pub async fn find_sources(&mut self, hash: [u8; 16], size: u64) -> io::Result<Vec<KadSource>> {
        let target = kad_target(hash);
        let nodes = self
            .lookup(target, LOOKUP_BATCH * MAX_LOOKUP_ROUNDS)
            .await?;
        let selected: Vec<KadContact> = nodes
            .into_iter()
            .filter(|contact| {
                contact.version >= MIN_KAD_VERSION
                    && contact.addr.port() != 0
                    && contact.distance_to(&target)[0] <= SEARCH_TOLERANCE
            })
            .take(SOURCE_LOOKUP_NODES)
            .collect();
        if selected.is_empty() {
            return Ok(Vec::new());
        }

        let request = search_source_request(hash, size);
        let mut queried: HashSet<SocketAddrV4> = HashSet::new();
        for node in &selected {
            queried.insert(node.addr);
            let request = encode_for_contact(node, request.clone());
            let _ = self.socket.send_to(&request, node.addr).await;
        }
        let deadline = Instant::now() + self.timeout;
        let mut sources = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut buffer = vec![0_u8; MAX_DATAGRAM];
            let (length, from) = match timeout(remaining, self.socket.recv_from(&mut buffer)).await
            {
                Ok(Ok(received)) => received,
                Ok(Err(error)) if is_transient_udp_error(&error) => continue,
                Ok(Err(error)) => return Err(error),
                Err(_) => break,
            };
            let SocketAddr::V4(from) = from else {
                continue;
            };
            if !queried.contains(&from) {
                continue;
            }
            let parsed = parse_search_source_response(&buffer[..length], &hash);
            if let Ok(found) = parsed {
                for source in found {
                    if seen.insert((source.ip, source.tcp_port)) {
                        sources.push(source);
                        if sources.len() >= MAX_SOURCES {
                            return Ok(sources);
                        }
                    }
                }
            }
        }
        Ok(sources)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// ICMP port-unreachable reports surface as connection errors on a UDP
/// socket (notably `WSAECONNRESET` on Windows). They describe one dead peer,
/// not a broken client, so a query should keep waiting for other replies.
fn is_transient_udp_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(payload.len() + 2);
    packet.push(KADEMLIA_HEADER);
    packet.push(opcode);
    packet.extend_from_slice(payload);
    packet
}

/// Applies Kad2 UDP obfuscation when the contact supports it.
fn encode_for_contact(contact: &KadContact, packet: Vec<u8>) -> Vec<u8> {
    if contact.version >= KAD_OBFUSCATION_MIN_VERSION {
        obfuscate_packet(&packet, &contact.id)
    } else {
        packet
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let source = *uuid::Uuid::new_v4().as_bytes();
    let mut bytes = [0_u8; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = source[index % source.len()];
    }
    bytes
}

/// Obfuscates a Kad packet for `target_id` with eMule's Kad2 UDP layer.
///
/// Layout: `<marker 1><random key part 2><encrypted sync 4><encrypted pad
/// length 1><encrypted verify keys 8><encrypted packet>`. The RC4 key is
/// `MD5(target node ID || random key part)`; Kad UDP does not discard an RC4
/// prefix.
pub fn obfuscate_packet(packet: &[u8], target_id: &[u8; 16]) -> Vec<u8> {
    let random = random_bytes::<2>();
    let mut key_data = [0_u8; 18];
    key_data[..16].copy_from_slice(target_id);
    key_data[16..].copy_from_slice(&random);
    let digest = Md5::digest(key_data);
    let mut cipher = Rc4::new(digest.as_slice(), UDP_KEY_DISCARD);

    let mut marker = random_bytes::<1>()[0] & 0xFC;
    while marker == 0xE4 || marker == 0xD4 {
        marker = random_bytes::<1>()[0] & 0xFC;
    }

    let mut output = Vec::with_capacity(packet.len() + 16);
    output.push(marker);
    output.extend_from_slice(&random);

    let mut sync = MAGIC_UDP_SYNC.to_le_bytes();
    cipher.apply(&mut sync);
    output.extend_from_slice(&sync);

    let mut padding = [0_u8; 1];
    cipher.apply(&mut padding);
    output.push(padding[0]);

    // Verify keys precede the payload in both the buffer and the keystream.
    let mut verify_keys = [0_u8; 8];
    cipher.apply(&mut verify_keys);
    output.extend_from_slice(&verify_keys);

    let mut payload = packet.to_vec();
    cipher.apply(&mut payload);
    output.extend_from_slice(&payload);
    output
}

fn kad_opcode(datagram: &[u8]) -> Option<u8> {
    if datagram.len() < 2 {
        return None;
    }
    match datagram[0] {
        KADEMLIA_HEADER | OP_KADEMLIAPACKEDPROT => Some(datagram[1]),
        _ => None,
    }
}

fn packet_payload<'a>(datagram: &'a [u8], opcode: u8) -> io::Result<Cow<'a, [u8]>> {
    if datagram.len() < 2 {
        return Err(invalid("Kad packet is too short"));
    }
    if datagram[0] == KADEMLIA_HEADER && datagram[1] == opcode {
        return Ok(Cow::Borrowed(&datagram[2..]));
    }
    if datagram[0] == OP_KADEMLIAPACKEDPROT && datagram[1] == opcode {
        let mut decoder = flate2::read::ZlibDecoder::new(&datagram[2..]);
        let mut payload = Vec::new();
        decoder
            .by_ref()
            .take(crate::wire::MAX_DECOMPRESSED_SIZE as u64 + 1)
            .read_to_end(&mut payload)
            .map_err(|_| invalid("invalid compressed Kad packet"))?;
        if payload.len() > crate::wire::MAX_DECOMPRESSED_SIZE {
            return Err(invalid("decompressed Kad packet is too large"));
        }
        return Ok(Cow::Owned(payload));
    }
    Err(invalid("unexpected Kad packet"))
}

struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn take(&mut self, length: usize) -> io::Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| invalid("Kad field length overflows"))?;
        if end > self.data.len() {
            return Err(invalid("Kad packet is truncated"));
        }
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut bytes = [0_u8; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn is_empty(&self) -> bool {
        self.offset == self.data.len()
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }
}

fn read_contact(reader: &mut Reader<'_>) -> io::Result<KadContact> {
    let id = reader.array::<16>()?;
    // Kad stores the IPv4 address as eMule's host-order uint32, which puts the
    // four octets on the wire in reverse dotted order.
    let octets = reader.array::<4>()?;
    let ip = Ipv4Addr::new(octets[3], octets[2], octets[1], octets[0]);
    let udp_port = reader.u16()?;
    let tcp_port = reader.u16()?;
    let version = reader.u8()?;
    Ok(KadContact {
        id,
        addr: SocketAddrV4::new(ip, udp_port),
        tcp_port,
        version,
    })
}

// Values of other tag types are decoded only to keep the cursor in sync.
#[allow(dead_code)]
enum KadTagValue {
    Uint(u64),
    Float(f32),
    Hash([u8; 16]),
    String(Vec<u8>),
    Bsob(Vec<u8>),
}

struct KadTag {
    name: Vec<u8>,
    value: KadTagValue,
}

fn read_tag(reader: &mut Reader<'_>) -> io::Result<KadTag> {
    let tag_type = reader.u8()?;
    let name_length = usize::from(reader.u16()?);
    let name = reader.take(name_length)?.to_vec();
    let value = match tag_type {
        TAGTYPE_HASH => KadTagValue::Hash(reader.array::<16>()?),
        TAGTYPE_STRING => {
            let length = usize::from(reader.u16()?);
            KadTagValue::String(reader.take(length)?.to_vec())
        }
        TAGTYPE_UINT32 => KadTagValue::Uint(u64::from(reader.u32()?)),
        TAGTYPE_FLOAT32 => KadTagValue::Float(f32::from_le_bytes(reader.array::<4>()?)),
        TAGTYPE_UINT16 => KadTagValue::Uint(u64::from(reader.u16()?)),
        TAGTYPE_UINT8 => KadTagValue::Uint(u64::from(reader.u8()?)),
        TAGTYPE_BSOB => {
            let length = usize::from(reader.u8()?);
            KadTagValue::Bsob(reader.take(length)?.to_vec())
        }
        TAGTYPE_UINT64 => KadTagValue::Uint(reader.u64()?),
        _ => return Err(invalid("unsupported Kad tag type")),
    };
    Ok(KadTag { name, value })
}

fn read_tag_list(reader: &mut Reader<'_>) -> io::Result<Vec<KadTag>> {
    let count = reader.u8()?;
    let mut tags = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        tags.push(read_tag(reader)?);
    }
    Ok(tags)
}

fn sort_by_distance(contacts: &mut [KadContact], target: &[u8; 16]) {
    contacts.sort_by_key(|contact| contact.distance_to(target));
}

/// Encodes an empty `KADEMLIA2_BOOTSTRAP_REQ`.
pub fn bootstrap_request() -> [u8; 2] {
    [KADEMLIA_HEADER, OP_BOOTSTRAP_REQ]
}

/// Parses a `KADEMLIA2_BOOTSTRAP_RES` and returns the sender plus its contacts.
///
/// `from` is the UDP address the datagram arrived from; the response itself
/// carries the sender's node ID, TCP port and version but not its UDP port.
pub fn parse_bootstrap_response(
    datagram: &[u8],
    from: SocketAddrV4,
) -> io::Result<Vec<KadContact>> {
    let payload = packet_payload(datagram, OP_BOOTSTRAP_RES)?;
    let mut reader = Reader::new(&payload);
    let self_id = reader.array::<16>()?;
    let self_tcp_port = reader.u16()?;
    let self_version = reader.u8()?;
    let count = reader.u16()?;

    let mut contacts = Vec::new();
    if self_version >= MIN_KAD_VERSION {
        contacts.push(KadContact {
            id: self_id,
            addr: from,
            tcp_port: self_tcp_port,
            version: self_version,
        });
    }
    for _ in 0..count {
        let contact = read_contact(&mut reader)?;
        if contact.version >= MIN_KAD_VERSION && contact.addr.port() != 0 {
            contacts.push(contact);
        }
    }
    Ok(contacts)
}

/// Encodes a `KADEMLIA2_REQ` find-value lookup for `target`.
pub fn find_value_request(target: [u8; 16], recipient: [u8; 16]) -> Vec<u8> {
    find_value_request_counted(target, recipient, FIND_VALUE_CONTACT_COUNT)
}

/// Encodes a `KADEMLIA2_REQ` asking a node for its closest contacts
/// (`KADEMLIA_FIND_VALUE_MORE`).
pub fn find_value_request_more(target: [u8; 16], recipient: [u8; 16]) -> Vec<u8> {
    find_value_request_counted(target, recipient, FIND_VALUE_MORE_CONTACT_COUNT)
}

fn find_value_request_counted(target: [u8; 16], recipient: [u8; 16], count: u8) -> Vec<u8> {
    let mut payload = Vec::with_capacity(33);
    payload.push(count);
    payload.extend_from_slice(&target);
    payload.extend_from_slice(&recipient);
    frame(OP_FIND_VALUE_REQ, &payload)
}

/// Parses a `KADEMLIA2_RES`, rejecting responses for a different target.
pub fn parse_find_value_response(
    datagram: &[u8],
    target: &[u8; 16],
) -> io::Result<Vec<KadContact>> {
    let payload = packet_payload(datagram, OP_FIND_VALUE_RES)?;
    let mut reader = Reader::new(&payload);
    let answered_target = reader.array::<16>()?;
    if answered_target != *target {
        return Err(invalid("Kad response is for another target"));
    }
    let count = reader.u8()?;
    let mut contacts = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let contact = read_contact(&mut reader)?;
        if contact.version >= MIN_KAD_VERSION && contact.addr.port() != 0 {
            contacts.push(contact);
        }
    }
    if !reader.is_empty() {
        return Err(invalid("Kad response has trailing bytes"));
    }
    Ok(contacts)
}

/// Converts an ED2K file hash into the Kad lookup target for that file.
///
/// eMule builds `CUInt128(GetFileHash())` with its big-endian constructor,
/// while Kad packets carry the internal little-endian words. Each 32-bit word
/// of the hash is therefore byte-reversed on the wire.
pub fn kad_target(hash: [u8; 16]) -> [u8; 16] {
    let mut target = [0_u8; 16];
    for (index, word) in hash.as_chunks::<4>().0.iter().enumerate() {
        target[index * 4] = word[3];
        target[index * 4 + 1] = word[2];
        target[index * 4 + 2] = word[1];
        target[index * 4 + 3] = word[0];
    }
    target
}

/// Encodes a `KADEMLIA2_SEARCH_SOURCE_REQ` for `hash`.
pub fn search_source_request(hash: [u8; 16], size: u64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(26);
    payload.extend_from_slice(&kad_target(hash));
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.extend_from_slice(&size.to_le_bytes());
    frame(OP_SEARCH_SOURCE_REQ, &payload)
}

/// Parses a `KADEMLIA2_SEARCH_RES`, rejecting responses for a different hash.
pub fn parse_search_source_response(
    datagram: &[u8],
    hash: &[u8; 16],
) -> io::Result<Vec<KadSource>> {
    let payload = packet_payload(datagram, OP_SEARCH_SOURCE_RES)?;
    let mut reader = Reader::new(&payload);
    let _responder = reader.array::<16>()?;
    let answered_target = reader.array::<16>()?;
    if answered_target != kad_target(*hash) {
        return Err(invalid("Kad source response is for another file"));
    }
    let count = reader.u16()?;

    let mut sources = Vec::new();
    for _ in 0..count {
        let _answer_id = reader.array::<16>()?;
        let tags = read_tag_list(&mut reader)?;
        if let Some(source) = source_from_tags(&tags) {
            sources.push(source);
        }
    }
    Ok(sources)
}

fn source_from_tags(tags: &[KadTag]) -> Option<KadSource> {
    let mut source_type = None;
    let mut ip = None;
    let mut tcp_port = 0;
    let mut udp_port = 0;
    for tag in tags {
        let KadTagValue::Uint(value) = &tag.value else {
            continue;
        };
        let value = *value;
        match tag.name.as_slice() {
            [TAG_SOURCETYPE] => source_type = Some(value as u8),
            [TAG_SOURCEIP] => {
                let octets = (value as u32).to_le_bytes();
                ip = Some(Ipv4Addr::new(octets[3], octets[2], octets[1], octets[0]));
            }
            [TAG_SOURCEPORT] => tcp_port = value as u16,
            [TAG_SOURCEUPORT] => udp_port = value as u16,
            _ => {}
        }
    }
    let ip = ip?;
    if !matches!(source_type, Some(1 | 3 | 4 | 5 | 6)) || !is_allowed_ip(ip) || tcp_port == 0 {
        return None;
    }
    Some(KadSource {
        ip,
        udp_port,
        tcp_port,
    })
}

/// Reads an eMule `nodes.dat` contact list.
///
/// Supports the versioned v1 and v2 formats and the v3 bootstrap edition.
/// Legacy v0 files carry no per-contact Kad version and are rejected.
pub fn read_nodes_dat(path: &Path) -> io::Result<Vec<KadContact>> {
    let bytes = std::fs::read(path)?;
    let mut reader = Reader::new(&bytes);
    let first = reader.u32()?;
    if first != 0 {
        return Err(invalid("nodes.dat version 0 is not supported"));
    }
    let version = reader.u32()?;
    let (record_size, wide) = match version {
        1 => (25, false),
        2 => (34, true),
        3 => {
            if reader.u32()? != 1 {
                return Err(invalid("unsupported nodes.dat bootstrap edition"));
            }
            (25, false)
        }
        _ => return Err(invalid("unsupported nodes.dat version")),
    };
    let count = reader.u32()?;

    let mut contacts = Vec::new();
    for _ in 0..count {
        if reader.remaining() < record_size {
            return Err(invalid("nodes.dat is truncated"));
        }
        let contact = read_nodes_dat_contact(&mut reader, wide)?;
        if contact.version >= MIN_KAD_VERSION && contact.addr.port() != 0 {
            contacts.push(contact);
        }
    }
    Ok(contacts)
}

/// Reads one `nodes.dat` record. Unlike Kad UDP packets, the file stores IP
/// addresses in host byte order, so the four bytes are reversed.
fn read_nodes_dat_contact(reader: &mut Reader<'_>, wide: bool) -> io::Result<KadContact> {
    let id = reader.array::<16>()?;
    let octets = reader.array::<4>()?;
    let ip = Ipv4Addr::new(octets[3], octets[2], octets[1], octets[0]);
    let udp_port = reader.u16()?;
    let tcp_port = reader.u16()?;
    let version = reader.u8()?;
    if wide {
        // KadUDPKey (4-byte key and 4-byte bound IP) plus the verified flag.
        reader.take(9)?;
    }
    Ok(KadContact {
        id,
        addr: SocketAddrV4::new(ip, udp_port),
        tcp_port,
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const TARGET: [u8; 16] = [0x42; 16];

    fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![KADEMLIA_HEADER, opcode];
        packet.extend_from_slice(payload);
        packet
    }

    fn push_contact(payload: &mut Vec<u8>, id: [u8; 16], ip: [u8; 4], udp: u16, tcp: u16) {
        payload.extend_from_slice(&id);
        // Kad packets carry the address in reverse dotted order.
        payload.extend_from_slice(&[ip[3], ip[2], ip[1], ip[0]]);
        payload.extend_from_slice(&udp.to_le_bytes());
        payload.extend_from_slice(&tcp.to_le_bytes());
        // Version 5 keeps outgoing requests plain so mock nodes can assert
        // their exact bytes; obfuscation is covered by its own test.
        payload.push(5);
    }

    fn push_tag(payload: &mut Vec<u8>, tag_type: u8, name: u8, value: &[u8]) {
        payload.push(tag_type);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.push(name);
        payload.extend_from_slice(value);
    }

    fn bootstrap_payload(
        self_id: [u8; 16],
        tcp_port: u16,
        contacts: &[([u8; 16], [u8; 4], u16, u16)],
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&self_id);
        payload.extend_from_slice(&tcp_port.to_le_bytes());
        payload.push(8);
        payload.extend_from_slice(&(contacts.len() as u16).to_le_bytes());
        for (id, ip, udp, tcp) in contacts {
            push_contact(&mut payload, *id, *ip, *udp, *tcp);
        }
        payload
    }

    fn find_value_payload(target: [u8; 16], contacts: &[([u8; 16], [u8; 4], u16, u16)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&target);
        payload.push(contacts.len() as u8);
        for (id, ip, udp, tcp) in contacts {
            push_contact(&mut payload, *id, *ip, *udp, *tcp);
        }
        payload
    }

    fn source_payload(target: [u8; 16], source_ip: [u8; 4], tcp: u16, udp: u16) -> Vec<u8> {
        let mut tags = Vec::new();
        tags.push(4);
        push_tag(&mut tags, TAGTYPE_UINT8, TAG_SOURCETYPE, &[1]);
        push_tag(
            &mut tags,
            TAGTYPE_UINT16,
            TAG_SOURCEPORT,
            &tcp.to_le_bytes(),
        );
        push_tag(
            &mut tags,
            TAGTYPE_UINT16,
            TAG_SOURCEUPORT,
            &udp.to_le_bytes(),
        );
        push_tag(
            &mut tags,
            TAGTYPE_UINT32,
            TAG_SOURCEIP,
            &[source_ip[3], source_ip[2], source_ip[1], source_ip[0]],
        );

        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x77; 16]);
        payload.extend_from_slice(&target);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&[0x88; 16]);
        payload.extend_from_slice(&tags);
        payload
    }

    async fn udp_pair() -> (UdpSocket, SocketAddrV4) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(addr) = socket.local_addr().unwrap() else {
            unreachable!();
        };
        (socket, addr)
    }

    fn contact(id: [u8; 16], addr: SocketAddrV4) -> KadContact {
        KadContact {
            id,
            addr,
            tcp_port: 4662,
            version: 5,
        }
    }

    #[test]
    fn converts_a_file_hash_to_a_kad_target() {
        let mut hash = [0_u8; 16];
        for (index, byte) in hash.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let target = kad_target(hash);
        assert_eq!(&target[0..4], &[3, 2, 1, 0]);
        assert_eq!(&target[4..8], &[7, 6, 5, 4]);
        assert_eq!(&target[12..16], &[15, 14, 13, 12]);
    }

    #[test]
    fn distance_orders_little_endian_words_like_emule() {
        let target = [0_u8; 16];
        let mut near = [0_u8; 16];
        near[0] = 1; // word 0 = 0x00000001
        let mut far = [0_u8; 16];
        far[3] = 1; // word 0 = 0x01000000

        let near = KadContact {
            id: near,
            addr: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4000),
            tcp_port: 4662,
            version: 8,
        };
        let far = KadContact {
            id: far,
            addr: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4001),
            tcp_port: 4662,
            version: 8,
        };
        assert!(near.distance_to(&target) < far.distance_to(&target));
    }

    #[test]
    fn encodes_a_bootstrap_request() {
        assert_eq!(bootstrap_request(), [KADEMLIA_HEADER, OP_BOOTSTRAP_REQ]);
    }

    #[test]
    fn parses_a_bootstrap_response() {
        let from = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 4000);
        let self_id = [0x11; 16];
        let peer_id = [0x22; 16];
        let packet = frame(
            OP_BOOTSTRAP_RES,
            &bootstrap_payload(self_id, 4662, &[(peer_id, [198, 51, 100, 7], 5000, 5001)]),
        );

        let contacts = parse_bootstrap_response(&packet, from).unwrap();
        assert_eq!(contacts.len(), 2);
        assert_eq!(contacts[0].id, self_id);
        assert_eq!(contacts[0].addr, from);
        assert_eq!(contacts[0].tcp_port, 4662);
        assert_eq!(contacts[1].id, peer_id);
        assert_eq!(
            contacts[1].addr,
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 5000)
        );
        assert_eq!(contacts[1].tcp_port, 5001);
    }

    #[test]
    fn obfuscates_a_packet_for_the_target_node() {
        let target_id = [0x22; 16];
        let packet = find_value_request(TARGET, target_id);
        let encrypted = obfuscate_packet(&packet, &target_id);
        assert_eq!(encrypted[0] & 0x03, 0, "Kad node-ID key marker");
        assert_ne!(&encrypted[8..12], &packet[..4]);

        let random = u16::from_le_bytes([encrypted[1], encrypted[2]]);
        let mut key_data = [0_u8; 18];
        key_data[..16].copy_from_slice(&target_id);
        key_data[16..].copy_from_slice(&random.to_le_bytes());
        let mut cipher = crate::crypt::Rc4::new(&Md5::digest(key_data), UDP_KEY_DISCARD);

        let mut sync = [0_u8; 4];
        sync.copy_from_slice(&encrypted[3..7]);
        cipher.apply(&mut sync);
        assert_eq!(sync, 0x395F_2EC1_u32.to_le_bytes());

        let mut padding = [encrypted[7]];
        cipher.apply(&mut padding);
        assert_eq!(padding[0], 0);

        let mut keys = [0_u8; 8];
        keys.copy_from_slice(&encrypted[8..16]);
        cipher.apply(&mut keys);
        assert_eq!(keys, [0_u8; 8]);

        let mut decrypted = encrypted[16..].to_vec();
        cipher.apply(&mut decrypted);
        assert_eq!(decrypted, packet);
    }

    #[test]
    fn encodes_a_request_for_more_contacts() {
        let recipient = [0x22; 16];
        let request = find_value_request_more(TARGET, recipient);
        assert_eq!(request[1], OP_FIND_VALUE_REQ);
        assert_eq!(request[2], FIND_VALUE_MORE_CONTACT_COUNT);
        assert_eq!(&request[3..19], &TARGET);
        assert_eq!(&request[19..35], &recipient);
    }

    #[test]
    fn encodes_a_find_value_request() {
        let recipient = [0x22; 16];
        assert_eq!(
            find_value_request(TARGET, recipient),
            frame(OP_FIND_VALUE_REQ, &{
                let mut payload = vec![FIND_VALUE_CONTACT_COUNT];
                payload.extend_from_slice(&TARGET);
                payload.extend_from_slice(&recipient);
                payload
            })
        );
    }

    #[test]
    fn parses_a_find_value_response() {
        let packet = frame(
            OP_FIND_VALUE_RES,
            &find_value_payload(TARGET, &[([0x33; 16], [203, 0, 113, 5], 4000, 4662)]),
        );
        let contacts = parse_find_value_response(&packet, &TARGET).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0].addr,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 5), 4000)
        );
        assert_eq!(contacts[0].tcp_port, 4662);
    }

    #[test]
    fn rejects_a_find_value_response_for_another_target() {
        let packet = frame(OP_FIND_VALUE_RES, &find_value_payload([0x01; 16], &[]));
        assert!(parse_find_value_response(&packet, &TARGET).is_err());
    }

    fn compress(opcode: u8, payload: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).unwrap();
        let body = encoder.finish().unwrap();
        let mut packet = vec![OP_KADEMLIAPACKEDPROT, opcode];
        packet.extend_from_slice(&body);
        packet
    }

    #[test]
    fn parses_a_compressed_find_value_response() {
        let packet = compress(
            OP_FIND_VALUE_RES,
            &find_value_payload(TARGET, &[([0x33; 16], [203, 0, 113, 5], 4000, 4662)]),
        );
        let contacts = parse_find_value_response(&packet, &TARGET).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0].addr,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 5), 4000)
        );
    }

    #[test]
    fn parses_a_compressed_search_source_response() {
        let packet = compress(
            OP_SEARCH_SOURCE_RES,
            &source_payload(kad_target(TARGET), [203, 0, 113, 9], 4662, 4672),
        );
        let sources = parse_search_source_response(&packet, &TARGET).unwrap();
        assert_eq!(
            sources,
            vec![KadSource {
                ip: Ipv4Addr::new(203, 0, 113, 9),
                udp_port: 4672,
                tcp_port: 4662,
            }]
        );
    }

    #[test]
    fn parses_a_search_source_response() {
        let packet = frame(
            OP_SEARCH_SOURCE_RES,
            &source_payload(kad_target(TARGET), [203, 0, 113, 9], 4662, 4672),
        );
        let sources = parse_search_source_response(&packet, &TARGET).unwrap();
        assert_eq!(
            sources,
            vec![KadSource {
                ip: Ipv4Addr::new(203, 0, 113, 9),
                udp_port: 4672,
                tcp_port: 4662,
            }]
        );
    }

    // `nodes.dat` stores IP addresses in host byte order, so the four bytes
    // are the reverse of their dotted-decimal form.
    fn nodes_dat_record(id: [u8; 16], ip: [u8; 4], version: u8) -> Vec<u8> {
        let mut record = Vec::new();
        record.extend_from_slice(&id);
        record.extend_from_slice(&[ip[3], ip[2], ip[1], ip[0]]);
        record.extend_from_slice(&4000_u16.to_le_bytes());
        record.extend_from_slice(&4662_u16.to_le_bytes());
        record.push(version);
        record
    }

    fn write_nodes_dat(bytes: &[u8]) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("nodes.dat"), bytes).unwrap();
        directory
    }

    #[test]
    fn reads_a_version_1_nodes_dat_file() {
        let mut bytes = 0_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&nodes_dat_record([0x11; 16], [192, 0, 2, 1], 8));
        bytes.extend_from_slice(&nodes_dat_record([0x22; 16], [192, 0, 2, 2], 8));
        let directory = write_nodes_dat(&bytes);
        let path = directory.path().join("nodes.dat");

        let contacts = read_nodes_dat(&path).unwrap();
        assert_eq!(contacts.len(), 2);
        assert_eq!(contacts[0].id, [0x11; 16]);
        assert_eq!(
            contacts[0].addr,
            SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 4000)
        );
        assert_eq!(contacts[1].tcp_port, 4662);
    }

    #[test]
    fn reads_a_version_2_nodes_dat_file() {
        let mut bytes = 0_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        let mut record = nodes_dat_record([0x33; 16], [203, 0, 113, 7], 8);
        record.extend_from_slice(&[0_u8; 9]); // KadUDPKey + verified flag
        bytes.extend_from_slice(&record);
        let directory = write_nodes_dat(&bytes);
        let path = directory.path().join("nodes.dat");

        let contacts = read_nodes_dat(&path).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].id, [0x33; 16]);
        assert_eq!(
            contacts[0].addr,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 4000)
        );
    }

    #[test]
    fn reads_a_version_3_bootstrap_nodes_dat_file() {
        let mut bytes = 0_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes()); // bootstrap edition
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&nodes_dat_record([0x44; 16], [198, 51, 100, 9], 8));
        let directory = write_nodes_dat(&bytes);
        let path = directory.path().join("nodes.dat");

        let contacts = read_nodes_dat(&path).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0].addr,
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 4000)
        );
    }

    #[test]
    fn rejects_legacy_version_0_nodes_dat() {
        let mut bytes = 1_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&nodes_dat_record([0x55; 16], [192, 0, 2, 3], 0));
        let directory = write_nodes_dat(&bytes);
        let path = directory.path().join("nodes.dat");
        assert!(read_nodes_dat(&path).is_err());
    }

    #[tokio::test]
    async fn bootstraps_from_a_seed_and_learns_contacts() {
        let (seed_socket, seed_addr) = udp_pair().await;
        let responder = tokio::spawn(async move {
            let mut buffer = vec![0_u8; 128];
            let (length, from) = seed_socket.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..length], &[KADEMLIA_HEADER, OP_BOOTSTRAP_REQ]);
            let reply = frame(
                OP_BOOTSTRAP_RES,
                &bootstrap_payload(
                    [0x11; 16],
                    4662,
                    &[([0x33; 16], [198, 51, 100, 7], 5000, 5001)],
                ),
            );
            seed_socket.send_to(&reply, from).await.unwrap();
        });

        let mut client = KadClient::bind(Duration::from_millis(300)).await.unwrap();
        let learned = client.bootstrap(&[seed_addr]).await.unwrap();
        responder.await.unwrap();

        assert_eq!(learned.len(), 2);
        assert!(learned.iter().any(|contact| {
            contact.id == [0x33; 16]
                && contact.addr == SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 5000)
        }));
        assert_eq!(client.contacts().len(), 2);
    }

    #[tokio::test]
    async fn lookup_follows_contacts_closer_to_the_target() {
        let (far_socket, far_addr) = udp_pair().await;
        let (near_socket, near_addr) = udp_pair().await;
        let far_id = [0xF0; 16];
        let near_id = [0x01; 16];

        let far = tokio::spawn(async move {
            let mut buffer = vec![0_u8; 128];
            let (length, from) = far_socket.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], OP_FIND_VALUE_REQ);
            assert_eq!(buffer[2], FIND_VALUE_CONTACT_COUNT);
            assert_eq!(&buffer[3..19], &TARGET);
            assert_eq!(&buffer[19..35], &far_id);
            let _ = length;
            let reply = frame(
                OP_FIND_VALUE_RES,
                &find_value_payload(
                    TARGET,
                    &[(
                        near_id,
                        near_addr.ip().octets(),
                        near_addr.port(),
                        near_addr.port(),
                    )],
                ),
            );
            far_socket.send_to(&reply, from).await.unwrap();
        });
        let near = tokio::spawn(async move {
            let mut buffer = vec![0_u8; 128];
            let (length, from) = near_socket.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], OP_FIND_VALUE_REQ);
            assert_eq!(&buffer[19..35], &near_id);
            let _ = length;
            let reply = frame(OP_FIND_VALUE_RES, &find_value_payload(TARGET, &[]));
            near_socket.send_to(&reply, from).await.unwrap();
        });

        let mut client = KadClient::bind(Duration::from_millis(300)).await.unwrap();
        client.add_contacts([contact(far_id, far_addr)]);
        let closest = client.lookup(TARGET, 8).await.unwrap();
        far.await.unwrap();
        near.await.unwrap();

        assert_eq!(closest[0].id, near_id);
        assert!(closest.iter().any(|contact| contact.id == far_id));
    }

    #[tokio::test]
    async fn finds_sources_from_the_closest_nodes() {
        let (node_socket, node_addr) = udp_pair().await;
        let target = kad_target(TARGET);
        // Keep the target within eMule's source-search tolerance.
        let mut node_id = [0x01; 16];
        node_id[..4].copy_from_slice(&target[..4]);
        let source_ip = [203, 0, 113, 9];
        let node = tokio::spawn(async move {
            let mut buffer = vec![0_u8; 512];
            let (length, from) = node_socket.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], OP_FIND_VALUE_REQ);
            assert_eq!(&buffer[3..19], &target);
            let _ = length;
            node_socket
                .send_to(
                    &frame(OP_FIND_VALUE_RES, &find_value_payload(target, &[])),
                    from,
                )
                .await
                .unwrap();

            let (length, from) = node_socket.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], OP_SEARCH_SOURCE_REQ);
            assert_eq!(&buffer[2..18], &target);
            assert_eq!(u16::from_le_bytes(buffer[18..20].try_into().unwrap()), 0);
            assert_eq!(
                u64::from_le_bytes(buffer[20..28].try_into().unwrap()),
                123_456_789
            );
            assert_eq!(length, 28);
            node_socket
                .send_to(
                    &frame(
                        OP_SEARCH_SOURCE_RES,
                        &source_payload(target, source_ip, 4662, 4672),
                    ),
                    from,
                )
                .await
                .unwrap();
        });

        let mut client = KadClient::bind(Duration::from_millis(300)).await.unwrap();
        client.add_contacts([contact(node_id, node_addr)]);
        let sources = client.find_sources(TARGET, 123_456_789).await.unwrap();
        node.await.unwrap();

        assert_eq!(
            sources,
            vec![KadSource {
                ip: Ipv4Addr::new(203, 0, 113, 9),
                udp_port: 4672,
                tcp_port: 4662,
            }]
        );
    }
}
