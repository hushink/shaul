//! ED2K TCP packet framing and opcode constants.

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Protocol byte for the base eDonkey protocol.
pub const PROTOCOL_EDONKEY: u8 = 0xE3;
/// Protocol byte for eMule protocol extensions.
pub const PROTOCOL_EMULE: u8 = 0xC5;
/// Protocol byte for zlib-compressed payloads. Accepted when reading; this
/// crate never sends compressed packets.
pub const PROTOCOL_COMPRESSED: u8 = 0xD4;

/// Upper bound accepted for one packet body (opcode plus payload).
pub const MAX_PACKET_SIZE: u32 = 16 * 1024 * 1024;

/// Upper bound accepted for a decompressed `0xD4` payload.
pub const MAX_DECOMPRESSED_SIZE: usize = 1024 * 1024;

/// A framed ED2K TCP packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Protocol byte: [`PROTOCOL_EDONKEY`] or [`PROTOCOL_EMULE`].
    pub protocol: u8,
    /// Message opcode; its meaning depends on the protocol and direction.
    pub opcode: u8,
    /// Payload bytes following the opcode.
    pub payload: Vec<u8>,
}

impl Packet {
    /// Builds a packet from its protocol, opcode and payload.
    pub fn new(protocol: u8, opcode: u8, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            protocol,
            opcode,
            payload: payload.into(),
        }
    }
}

/// Errors produced while framing or encoding ED2K packets.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WireError {
    /// An underlying stream operation failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The six-byte packet header ended early.
    #[error("truncated packet header")]
    TruncatedHeader,
    /// The packet body ended early.
    #[error("truncated packet body")]
    TruncatedPacket,
    /// The declared body size was zero.
    #[error("invalid packet size: {0}")]
    InvalidSize(u32),
    /// The declared body size did not match the frame length.
    #[error("packet length mismatch: header size {size}, frame length {actual}")]
    LengthMismatch {
        /// Body size declared in the header.
        size: u32,
        /// Total frame length supplied.
        actual: usize,
    },
    /// The packet body exceeded the configured limit.
    #[error("packet is too large: {0}")]
    PacketTooLarge(u32),
    /// The protocol byte is neither eDonkey nor eMule.
    #[error("unsupported protocol: 0x{0:02X}")]
    UnsupportedProtocol(u8),
    /// The packet uses zlib compression, which this crate does not send.
    #[error("compressed packets are not supported for sending")]
    CompressedUnsupported,
    /// A compressed packet could not be decompressed.
    #[error("packet decompression failed: {0}")]
    Decompression(String),
}

/// Encodes one packet, including the six-byte TCP header.
pub fn encode(packet: &Packet) -> Result<Vec<u8>, WireError> {
    validate_protocol(packet.protocol)?;
    let size = 1_u64 + packet.payload.len() as u64;
    if size > u64::from(MAX_PACKET_SIZE) {
        return Err(WireError::PacketTooLarge(
            u32::try_from(size).unwrap_or(u32::MAX),
        ));
    }
    let size = size as u32;
    let mut encoded = Vec::with_capacity(6 + size as usize);
    encoded.push(packet.protocol);
    encoded.extend_from_slice(&size.to_le_bytes());
    encoded.push(packet.opcode);
    encoded.extend_from_slice(&packet.payload);
    Ok(encoded)
}

/// Decodes one complete TCP frame.
pub fn decode(frame: &[u8]) -> Result<Packet, WireError> {
    if frame.len() < 5 {
        return Err(WireError::TruncatedHeader);
    }
    let protocol = frame[0];
    if protocol != PROTOCOL_COMPRESSED {
        validate_protocol(protocol)?;
    }
    let size = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
    if size == 0 {
        return Err(WireError::InvalidSize(0));
    }
    if size > MAX_PACKET_SIZE {
        return Err(WireError::PacketTooLarge(size));
    }
    // The size field counts the opcode plus the payload; the fixed prefix is
    // protocol plus the size field.
    if frame.len() != 5 + size as usize {
        return Err(WireError::LengthMismatch {
            size,
            actual: frame.len(),
        });
    }
    let opcode = frame[5];
    if protocol == PROTOCOL_COMPRESSED {
        return Ok(Packet {
            protocol: PROTOCOL_EMULE,
            opcode,
            payload: decompress(&frame[6..])?,
        });
    }
    Ok(Packet {
        protocol,
        opcode,
        payload: frame[6..].to_vec(),
    })
}

/// Reads one packet using the default size limit.
pub async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Packet, WireError> {
    read_packet_limited(reader, MAX_PACKET_SIZE).await
}

/// Reads one packet, rejecting bodies larger than `max` before allocating.
pub async fn read_packet_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: u32,
) -> Result<Packet, WireError> {
    let mut header = [0_u8; 5];
    read_exact_header(reader, &mut header).await?;

    let protocol = header[0];
    if protocol != PROTOCOL_COMPRESSED {
        validate_protocol(protocol)?;
    }

    let size = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    if size == 0 {
        return Err(WireError::InvalidSize(0));
    }
    if size > max {
        return Err(WireError::PacketTooLarge(size));
    }

    let mut body = vec![0_u8; size as usize];
    reader.read_exact(&mut body).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            WireError::TruncatedPacket
        } else {
            WireError::Io(error)
        }
    })?;

    let opcode = body[0];
    if protocol == PROTOCOL_COMPRESSED {
        return Ok(Packet {
            protocol: PROTOCOL_EMULE,
            opcode,
            payload: decompress(&body[1..])?,
        });
    }
    Ok(Packet {
        protocol,
        opcode,
        payload: body[1..].to_vec(),
    })
}

fn decompress(payload: &[u8]) -> Result<Vec<u8>, WireError> {
    use std::io::Read;

    let mut decoder = flate2::read::ZlibDecoder::new(payload);
    let mut output = Vec::new();
    decoder
        .by_ref()
        .take(MAX_DECOMPRESSED_SIZE as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|error| WireError::Decompression(error.to_string()))?;
    if output.len() > MAX_DECOMPRESSED_SIZE {
        return Err(WireError::PacketTooLarge(output.len() as u32));
    }
    Ok(output)
}

/// Writes one packet to an asynchronous stream.
pub async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet: &Packet,
) -> Result<(), WireError> {
    let encoded = encode(packet)?;
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_exact_header<R: AsyncRead + Unpin>(
    reader: &mut R,
    header: &mut [u8; 5],
) -> Result<(), WireError> {
    reader.read_exact(header).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            WireError::TruncatedHeader
        } else {
            WireError::Io(error)
        }
    })?;
    Ok(())
}

fn validate_protocol(protocol: u8) -> Result<(), WireError> {
    match protocol {
        PROTOCOL_EDONKEY | PROTOCOL_EMULE => Ok(()),
        PROTOCOL_COMPRESSED => Err(WireError::CompressedUnsupported),
        other => Err(WireError::UnsupportedProtocol(other)),
    }
}

/// Opcodes used by the ED2K server and peer protocols.
///
/// Opcode values are context-dependent: for example `0x01` is a server login
/// on the eDonkey protocol and a peer hello on the peer protocol.
pub mod opcode {
    /// Client to server: login request.
    pub const LOGIN_REQUEST: u8 = 0x01;
    /// Client to server: publish shared files (never sent by this crate).
    pub const OFFER_FILES: u8 = 0x15;
    /// Client to server: query sources for one file.
    pub const GET_SOURCES: u8 = 0x19;
    /// Client to server: ask the server to make a LowID peer connect back.
    pub const CALLBACK_REQUEST: u8 = 0x1C;
    /// Server to client: the requester a callback should connect to.
    pub const CALLBACK_REQUESTED: u8 = 0x35;
    /// Server to client: a requested callback could not be delivered.
    pub const CALLBACK_FAILED: u8 = 0x36;
    /// Server to client: server status counters.
    pub const SERVER_STATUS: u8 = 0x34;
    /// Server to client: text message.
    pub const SERVER_MESSAGE: u8 = 0x38;
    /// Server to client: assigned client ID.
    pub const ID_CHANGE: u8 = 0x40;
    /// Server to client: server identity.
    pub const SERVER_IDENT: u8 = 0x41;
    /// Server to client: sources for a file.
    pub const FOUND_SOURCES: u8 = 0x42;
    /// Server to client: obfuscated sources for a file.
    pub const FOUND_SOURCES_OBFUSCATED: u8 = 0x44;

    /// Peer: hello.
    pub const HELLO: u8 = 0x01;
    /// Peer: hello answer.
    pub const HELLO_ANSWER: u8 = 0x4C;
    /// Peer: eMule client information (eMule protocol).
    pub const EMULE_INFO: u8 = 0x01;
    /// Peer: eMule client information answer (eMule protocol).
    pub const EMULE_INFO_ANSWER: u8 = 0x02;
    /// Peer: request a file name.
    pub const REQUEST_FILENAME: u8 = 0x58;
    /// Peer: file name answer.
    pub const REQUEST_FILENAME_ANSWER: u8 = 0x59;
    /// Peer: request the file status bitmap.
    pub const SET_REQ_FILE_ID: u8 = 0x4F;
    /// Peer: file status bitmap answer.
    pub const FILE_STATUS: u8 = 0x50;
    /// Peer: file is not shared or not available.
    pub const FILE_REQ_ANS_NO_FILE: u8 = 0x48;
    /// Peer: legacy hash-set request.
    pub const HASHSET_REQUEST: u8 = 0x51;
    /// Peer: legacy hash-set answer.
    pub const HASHSET_ANSWER: u8 = 0x52;
    /// Peer: hash-set request with file identifier.
    pub const HASHSET_REQUEST2: u8 = 0xB1;
    /// Peer: hash-set answer with file identifier.
    pub const HASHSET_ANSWER2: u8 = 0xB2;
    /// Peer: ask to start an upload.
    pub const START_UPLOAD_REQ: u8 = 0x54;
    /// Peer: upload accepted.
    pub const ACCEPT_UPLOAD_REQ: u8 = 0x55;
    /// Peer: queue ranking.
    pub const QUEUE_RANKING: u8 = 0x60;
    /// Peer: request up to three byte ranges.
    pub const REQUEST_PARTS: u8 = 0x47;
    /// Peer: data for a requested range.
    pub const SENDING_PART: u8 = 0x46;
    /// Peer: zlib-compressed data. Not supported by this crate.
    pub const COMPRESSED_PART: u8 = 0x40;
    /// Peer: 64-bit zlib-compressed data. Not supported by this crate.
    pub const COMPRESSED_PART_I64: u8 = 0xA1;
    /// Peer: 64-bit request up to three byte ranges.
    pub const REQUEST_PARTS_I64: u8 = 0xA3;
    /// Peer: 64-bit data for a requested range.
    pub const SENDING_PART_I64: u8 = 0xA2;
    /// Peer: cancel a transfer.
    pub const CANCEL_TRANSFER: u8 = 0x56;
    /// Peer: too many part requests.
    pub const OUT_OF_PART_REQS: u8 = 0x57;
    /// Peer: source exchange request, version 2 (eMule protocol).
    pub const REQUESTS_SOURCES2: u8 = 0x83;
    /// Peer: source exchange answer, version 2 (eMule protocol).
    pub const ANSWERS_SOURCES2: u8 = 0x84;
    /// Peer: request AICH recovery data for one part.
    pub const AICH_REQUEST: u8 = 0x9B;
    /// Peer: AICH recovery data answer.
    pub const AICH_ANSWER: u8 = 0x9C;
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;

    fn packet() -> Packet {
        Packet::new(
            PROTOCOL_EDONKEY,
            opcode::ID_CHANGE,
            vec![0x01, 0x02, 0x03, 0x04],
        )
    }

    #[test]
    fn encodes_with_a_little_endian_size() {
        let encoded = encode(&packet()).unwrap();
        assert_eq!(
            encoded,
            vec![0xE3, 0x05, 0x00, 0x00, 0x00, 0x40, 0x01, 0x02, 0x03, 0x04]
        );
    }

    #[test]
    fn decodes_a_complete_frame() {
        let encoded = encode(&packet()).unwrap();
        assert_eq!(decode(&encoded).unwrap(), packet());
    }

    #[test]
    fn round_trips_an_empty_payload() {
        let empty = Packet::new(PROTOCOL_EMULE, opcode::EMULE_INFO, Vec::new());
        assert_eq!(decode(&encode(&empty).unwrap()).unwrap(), empty);
    }

    #[test]
    fn rejects_unsupported_protocols_and_invalid_compression() {
        assert!(matches!(
            decode(&[PROTOCOL_COMPRESSED, 1, 0, 0, 0, 0x01]),
            Err(WireError::Decompression(_))
        ));
        assert!(matches!(
            decode(&[0xAA, 1, 0, 0, 0, 0x01]),
            Err(WireError::UnsupportedProtocol(0xAA))
        ));
        let compressed = Packet::new(PROTOCOL_COMPRESSED, 0x01, Vec::new());
        assert!(matches!(
            encode(&compressed),
            Err(WireError::CompressedUnsupported)
        ));
    }

    fn compressed_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        use std::io::Write;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).unwrap();
        let compressed = encoder.finish().unwrap();
        let size = u32::try_from(1 + compressed.len()).unwrap();
        let mut frame = vec![PROTOCOL_COMPRESSED];
        frame.extend_from_slice(&size.to_le_bytes());
        frame.push(opcode);
        frame.extend_from_slice(&compressed);
        frame
    }

    #[test]
    fn decodes_compressed_frames() {
        let payload = b"source exchange answer".repeat(20);
        let frame = compressed_frame(opcode::ANSWERS_SOURCES2, &payload);
        let decoded = decode(&frame).unwrap();
        assert_eq!(decoded.protocol, PROTOCOL_EMULE);
        assert_eq!(decoded.opcode, opcode::ANSWERS_SOURCES2);
        assert_eq!(decoded.payload, payload);
    }

    #[tokio::test]
    async fn reads_compressed_packets_over_a_stream() {
        let (mut client, mut server) = duplex(1024);
        let payload = b"compressed hello".to_vec();
        let frame = compressed_frame(opcode::ANSWERS_SOURCES2, &payload);
        tokio::io::AsyncWriteExt::write_all(&mut client, &frame)
            .await
            .unwrap();
        let decoded = read_packet(&mut server).await.unwrap();
        assert_eq!(decoded.protocol, PROTOCOL_EMULE);
        assert_eq!(decoded.opcode, opcode::ANSWERS_SOURCES2);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn rejects_oversized_decompressed_payloads() {
        let payload = vec![0_u8; MAX_DECOMPRESSED_SIZE + 1];
        let frame = compressed_frame(opcode::ANSWERS_SOURCES2, &payload);
        assert!(matches!(decode(&frame), Err(WireError::PacketTooLarge(_))));
    }

    #[test]
    fn rejects_invalid_sizes_and_length_mismatches() {
        assert!(matches!(
            decode(&[PROTOCOL_EDONKEY, 1, 0]),
            Err(WireError::TruncatedHeader)
        ));
        assert!(matches!(
            decode(&[PROTOCOL_EDONKEY, 0, 0, 0, 0]),
            Err(WireError::InvalidSize(0))
        ));
        assert!(matches!(
            decode(&[PROTOCOL_EDONKEY, 2, 0, 0, 0, 0x01]),
            Err(WireError::LengthMismatch { .. })
        ));
        let mut oversized = vec![PROTOCOL_EDONKEY];
        oversized.extend((MAX_PACKET_SIZE + 1).to_le_bytes());
        oversized.push(0x01);
        assert!(matches!(
            decode(&oversized),
            Err(WireError::PacketTooLarge(_))
        ));
        assert!(matches!(
            encode(&Packet::new(
                PROTOCOL_EDONKEY,
                0x01,
                vec![0; MAX_PACKET_SIZE as usize]
            )),
            Err(WireError::PacketTooLarge(_))
        ));
    }

    #[tokio::test]
    async fn reads_and_writes_packets_over_a_stream() {
        let (mut client, mut server) = duplex(1024);
        let expected = packet();
        let write = expected.clone();
        let writer = tokio::spawn(async move {
            write_packet(&mut client, &write).await.unwrap();
        });
        let actual = read_packet(&mut server).await.unwrap();
        writer.await.unwrap();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn reads_back_to_back_packets() {
        let (mut client, mut server) = duplex(1024);
        let first = Packet::new(PROTOCOL_EDONKEY, opcode::LOGIN_REQUEST, vec![1]);
        let second = Packet::new(PROTOCOL_EMULE, opcode::EMULE_INFO_ANSWER, vec![2]);
        let mut bytes = encode(&first).unwrap();
        bytes.extend(encode(&second).unwrap());
        tokio::io::AsyncWriteExt::write_all(&mut client, &bytes)
            .await
            .unwrap();
        assert_eq!(read_packet(&mut server).await.unwrap(), first);
        assert_eq!(read_packet(&mut server).await.unwrap(), second);
    }

    #[tokio::test]
    async fn enforces_the_size_limit_before_allocating() {
        let (mut client, mut server) = duplex(1024);
        let mut header = vec![PROTOCOL_EDONKEY];
        header.extend(11_u32.to_le_bytes());
        header.push(0x01);
        tokio::io::AsyncWriteExt::write_all(&mut client, &header)
            .await
            .unwrap();
        let error = read_packet_limited(&mut server, 10).await.unwrap_err();
        assert!(matches!(error, WireError::PacketTooLarge(11)));
    }

    #[tokio::test]
    async fn reports_truncated_streams() {
        let (mut client, mut server) = duplex(1024);
        tokio::io::AsyncWriteExt::write_all(&mut client, &[PROTOCOL_EDONKEY, 1, 0])
            .await
            .unwrap();
        drop(client);
        let error = read_packet(&mut server).await.unwrap_err();
        assert!(matches!(error, WireError::TruncatedHeader));

        let (mut client, mut server) = duplex(1024);
        tokio::io::AsyncWriteExt::write_all(
            &mut client,
            &[PROTOCOL_EDONKEY, 4, 0, 0, 0, 0x01, 0x02],
        )
        .await
        .unwrap();
        drop(client);
        let error = read_packet(&mut server).await.unwrap_err();
        assert!(matches!(error, WireError::TruncatedPacket));
    }
}
