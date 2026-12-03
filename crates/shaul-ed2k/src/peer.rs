//! ED2K peer TCP session for downloading file ranges.

use std::io;
use std::net::SocketAddr;

use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

use thiserror::Error;
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::crypt::CryptStream;
use crate::hash::BLOCK_SIZE;
use crate::protocol::{
    AichAnswerParse, CryptOptions, EmuleInfo, FileIdentifier, HashsetAnswer2, Hello, HelloAnswer,
    MessageError, SOURCE_EXCHANGE2_MIN_VERSION, SourceExchangeAnswer, aich_request,
    build_emule_info, build_hello, build_hello_answer, default_emule_tags, default_hello_tags,
    emule_tag_id, file_req_ans_no_file, hashset_request, hashset_request2, parse_aich_answer,
    parse_compressed_part_32, parse_compressed_part_64, parse_crypt_options, parse_emule_info,
    parse_hashset_answer, parse_hashset_answer2, parse_hello, parse_hello_answer,
    parse_sending_part_32, parse_sending_part_64, parse_sources_answer2, request_parts_32,
    request_parts_64, request_sources2, start_upload_request,
};
use crate::tags::{TagName, TagValue};
use crate::wire::{PROTOCOL_EDONKEY, PROTOCOL_EMULE, Packet, WireError, opcode};

/// eMule protocol version byte sent in `OP_EMULEINFO`.
const CLIENT_VERSION_BYTE: u8 = 1;

/// Settings for one peer connection.
#[derive(Clone, Debug)]
pub struct PeerSessionConfig {
    /// Random per-process client hash.
    pub user_hash: [u8; 16],
    /// Client ID assigned by the server, or zero.
    pub client_id: u32,
    /// Advertised TCP listen port; zero for this outbound-only client.
    pub tcp_port: u16,
    /// Client name sent in hello tags.
    pub client_name: String,
    /// Timeout for establishing the TCP connection.
    pub connect_timeout: Duration,
    /// Timeout for each packet read or write.
    pub io_timeout: Duration,
    /// Maximum time spent waiting in a peer's upload queue.
    pub queue_timeout: Duration,
}

/// Answers kept between drains. Peers cannot grow the queue without bound.
pub(crate) const MAX_PENDING_SOURCE_ANSWERS: usize = 64;

/// Shared receiver for source-exchange answers read from peer sessions.
#[derive(Clone, Default)]
pub struct SourceSink {
    answers: Arc<Mutex<Vec<SourceExchangeAnswer>>>,
}

impl SourceSink {
    /// Takes all answers collected since the last call.
    pub fn take(&self) -> Vec<SourceExchangeAnswer> {
        let mut answers = self
            .answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *answers)
    }

    pub(crate) fn push(&self, answer: SourceExchangeAnswer) {
        let mut answers = self
            .answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if answers.len() >= MAX_PENDING_SOURCE_ANSWERS {
            tracing::debug!("dropping ED2K source-exchange answer: queue is full");
            return;
        }
        answers.push(answer);
    }
}

#[derive(Clone)]
struct SourceExchangeState {
    hash: [u8; 16],
    sink: SourceSink,
    requested: bool,
}

/// An active TCP session with one peer.
pub struct PeerSession {
    stream: CryptStream,
    config: PeerSessionConfig,
    peer_source_exchange_version: Option<u32>,
    peer_crypt_options: CryptOptions,
    source_exchange: Option<SourceExchangeState>,
}

impl PeerSession {
    /// Connects to `address` without sending a hello yet.
    pub async fn connect(
        address: impl Into<SocketAddr>,
        config: PeerSessionConfig,
    ) -> Result<Self, PeerError> {
        Self::connect_with_proxy(address, config, None, &[]).await
    }

    /// Connects to `address`, optionally through `proxy`, without sending a
    /// hello yet.
    pub async fn connect_with_proxy(
        address: impl Into<SocketAddr>,
        config: PeerSessionConfig,
        proxy: Option<&Url>,
        no_proxy: &[String],
    ) -> Result<Self, PeerError> {
        let address = address.into();
        let stream = if proxy.is_none() {
            timeout(config.connect_timeout, TcpStream::connect(address))
                .await
                .map_err(|_| PeerError::Timeout("connecting to the peer"))??
        } else {
            timeout(
                config.connect_timeout,
                shaul_core::net::connect_tcp(
                    &address.ip().to_string(),
                    address.port(),
                    proxy,
                    no_proxy,
                    config.connect_timeout,
                ),
            )
            .await
            .map_err(|_| PeerError::Timeout("connecting to the peer"))?
            .map_err(|error| PeerError::Connect(error.to_string()))?
        };
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream: CryptStream::new(stream),
            config,
            peer_source_exchange_version: None,
            peer_crypt_options: CryptOptions::default(),
            source_exchange: None,
        })
    }

    /// CryptLayer capabilities reported by the peer.
    pub fn peer_crypt_options(&self) -> CryptOptions {
        self.peer_crypt_options
    }

    /// Performs eMule's client-to-client obfuscation handshake before the ED2K
    /// hello.
    ///
    /// Call this after connecting and before [`PeerSession::handshake`]. The
    /// target hash is the peer's user hash, normally learned from SX2.
    pub async fn enable_obfuscation(
        &mut self,
        target_user_hash: [u8; 16],
    ) -> Result<(), PeerError> {
        timeout(
            self.config.connect_timeout,
            self.stream.enable_outgoing(target_user_hash),
        )
        .await
        .map_err(|_| PeerError::Timeout("performing the obfuscation handshake"))??;
        Ok(())
    }

    /// Wraps a TCP stream accepted by a callback listener.
    ///
    /// The called-back peer is the dialer, so the first packet it sends is
    /// `OP_HELLO`; use [`PeerSession::handshake_inbound`] on that connection.
    pub fn accept(stream: TcpStream, config: PeerSessionConfig) -> Self {
        let _ = stream.set_nodelay(true);
        Self {
            stream: CryptStream::new(stream),
            config,
            peer_source_exchange_version: None,
            peer_crypt_options: CryptOptions::default(),
            source_exchange: None,
        }
    }

    /// Completes an inbound handshake: detects optional CryptLayer
    /// obfuscation, reads the peer's hello, then answers with `OP_EMULEINFO`
    /// and `OP_HELLOANSWER`.
    pub async fn handshake_inbound(&mut self) -> Result<Hello, PeerError> {
        self.stream.accept_obfuscated(self.config.user_hash).await?;
        let hello = loop {
            let packet = self.read().await?;
            if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::HELLO {
                break parse_hello(&packet.payload)?;
            }
        };
        let info = EmuleInfo {
            client_version: CLIENT_VERSION_BYTE,
            protocol_version: 1,
            tags: default_emule_tags(),
        };
        self.send(&build_emule_info(&info, false)?).await?;
        let answer = HelloAnswer {
            user_hash: self.config.user_hash,
            client_id: self.config.client_id,
            tcp_port: self.config.tcp_port,
            tags: default_hello_tags(&self.config.client_name),
            server_ip: std::net::Ipv4Addr::UNSPECIFIED,
            server_port: 0,
        };
        self.send(&build_hello_answer(&answer)?).await?;
        Ok(hello)
    }

    /// Enables automatic SX2 requests for `hash` once the peer advertises
    /// source-exchange version 3 or later.
    ///
    /// Answers read on this session are pushed to `sink`. The request is sent
    /// when the peer's `OP_EMULEINFOANSWER` arrives, so call this before the
    /// session reads messages that follow the handshake.
    pub fn enable_source_exchange(&mut self, hash: [u8; 16], sink: SourceSink) {
        self.source_exchange = Some(SourceExchangeState {
            hash,
            sink,
            requested: false,
        });
    }

    /// Returns `true` when the peer advertised source-exchange version 3 or
    /// later, which implies SX2 support.
    pub fn supports_source_exchange2(&self) -> bool {
        self.peer_source_exchange_version
            .is_some_and(|version| version >= SOURCE_EXCHANGE2_MIN_VERSION)
    }

    /// Sends an SX2 request and waits for an answer for `hash`.
    pub async fn request_sources2(
        &mut self,
        hash: [u8; 16],
    ) -> Result<SourceExchangeAnswer, PeerError> {
        self.send(&request_sources2(hash)).await?;
        loop {
            let packet = self.read_next().await?;
            if packet.protocol == PROTOCOL_EMULE && packet.opcode == opcode::ANSWERS_SOURCES2 {
                let answer = parse_sources_answer2(&packet.payload)?;
                if answer.hash == hash {
                    return Ok(answer);
                }
            }
        }
    }

    /// Performs the eDonkey/eMule handshake and returns the peer's answer.
    pub async fn handshake(&mut self) -> Result<HelloAnswer, PeerError> {
        let hello = Hello {
            user_hash: self.config.user_hash,
            client_id: self.config.client_id,
            tcp_port: self.config.tcp_port,
            tags: default_hello_tags(&self.config.client_name),
            server_ip: std::net::Ipv4Addr::UNSPECIFIED,
            server_port: 0,
        };
        self.send(&build_hello(&hello)?).await?;

        let answer = loop {
            let packet = self.read_next().await?;
            if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::HELLO_ANSWER {
                break parse_hello_answer(&packet.payload)?;
            }
        };

        let info = EmuleInfo {
            client_version: CLIENT_VERSION_BYTE,
            protocol_version: 1,
            tags: default_emule_tags(),
        };
        self.send(&build_emule_info(&info, false)?).await?;
        Ok(answer)
    }

    /// Requests an upload slot and waits until the peer accepts or rejects it.
    pub async fn wait_for_upload_slot(&mut self, hash: [u8; 16]) -> Result<(), PeerError> {
        self.send(&start_upload_request(hash)).await?;
        match timeout(self.config.queue_timeout, async {
            loop {
                // A queued peer often stays silent for minutes, so a read
                // timeout is idle time rather than a failed session.
                let Some(packet) = self.read_next_or_idle().await? else {
                    continue;
                };
                if packet.protocol != PROTOCOL_EDONKEY {
                    continue;
                }
                match packet.opcode {
                    opcode::ACCEPT_UPLOAD_REQ => return Ok(()),
                    opcode::FILE_REQ_ANS_NO_FILE => return Err(PeerError::NoFile),
                    _ => {}
                }
            }
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(PeerError::QueueTimeout),
        }
    }

    /// Requests and returns the legacy MD4 part hash set.
    pub async fn fetch_hashset(&mut self, hash: [u8; 16]) -> Result<Vec<[u8; 16]>, PeerError> {
        self.send(&hashset_request(hash)).await?;
        loop {
            let packet = self.read_next().await?;
            if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::HASHSET_ANSWER {
                return Ok(parse_hashset_answer(&packet.payload)?);
            }
        }
    }

    /// Requests an eMule hash-set answer (MD4 and/or AICH part hashes).
    pub async fn fetch_hashset2(
        &mut self,
        file: &FileIdentifier,
        options: u8,
    ) -> Result<HashsetAnswer2, PeerError> {
        self.send(&hashset_request2(file, options)).await?;
        loop {
            let packet = self.read_next().await?;
            if packet.protocol == PROTOCOL_EMULE && packet.opcode == opcode::HASHSET_ANSWER2 {
                return Ok(parse_hashset_answer2(&packet.payload)?);
            }
        }
    }

    /// Requests AICH recovery data for one part.
    pub async fn request_aich_recovery(
        &mut self,
        hash: [u8; 16],
        part: u16,
        master: [u8; 20],
        large_file: bool,
    ) -> Result<AichAnswerParse, PeerError> {
        self.send(&aich_request(hash, part, master)).await?;
        loop {
            let packet = self.read_next().await?;
            if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::AICH_ANSWER {
                return Ok(parse_aich_answer(&packet.payload, large_file)?);
            }
        }
    }

    /// Downloads one contiguous range, returning its bytes in order.
    ///
    /// Ranges are limited to one ED2K block (184,320 bytes). Upload requests
    /// received while waiting are refused with `OP_FILEREQANSNOFIL`.
    pub async fn download_range(
        &mut self,
        hash: [u8; 16],
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, PeerError> {
        if end <= start {
            return Err(PeerError::UnexpectedRange { start, end });
        }
        let length = end - start;
        if length > BLOCK_SIZE {
            return Err(PeerError::RangeTooLarge(length));
        }

        let request = if end > u64::from(u32::MAX) {
            request_parts_64(hash, [(start, end), (0, 0), (0, 0)])
        } else {
            request_parts_32(hash, [(start as u32, end as u32), (0, 0), (0, 0)])
        };
        self.send(&request).await?;

        let mut buffer = vec![0_u8; length as usize];
        let mut received = start;
        while received < end {
            let packet = self.read_next().await?;
            if packet.protocol != PROTOCOL_EDONKEY {
                continue;
            }
            let part = match packet.opcode {
                opcode::SENDING_PART => parse_sending_part_32(&packet.payload)?,
                opcode::SENDING_PART_I64 => parse_sending_part_64(&packet.payload)?,
                opcode::COMPRESSED_PART => parse_compressed_part_32(&packet.payload)?,
                opcode::COMPRESSED_PART_I64 => parse_compressed_part_64(&packet.payload)?,
                opcode::FILE_REQ_ANS_NO_FILE => return Err(PeerError::NoFile),
                opcode::CANCEL_TRANSFER | opcode::OUT_OF_PART_REQS => {
                    return Err(PeerError::ExchangeRefused(packet.opcode));
                }
                _ => continue,
            };
            if part.hash != hash {
                continue;
            }
            if part.start != received || part.end > end {
                return Err(PeerError::UnexpectedRange {
                    start: part.start,
                    end: part.end,
                });
            }
            let offset = (part.start - start) as usize;
            buffer[offset..offset + part.data.len()].copy_from_slice(&part.data);
            received = part.end;
        }
        Ok(buffer)
    }

    async fn send(&mut self, packet: &Packet) -> Result<(), PeerError> {
        timeout(self.config.io_timeout, self.stream.write_packet(packet))
            .await
            .map_err(|_| PeerError::Timeout("writing to the peer"))??;
        Ok(())
    }

    async fn read(&mut self) -> Result<Packet, PeerError> {
        timeout(self.config.io_timeout, self.stream.read_packet())
            .await
            .map_err(|_| PeerError::Timeout("reading from the peer"))?
            .map_err(PeerError::Wire)
    }

    /// Reads the next non-upload-request packet.
    ///
    /// Incoming file and hash-set requests are answered with
    /// `OP_FILEREQANSNOFIL`, because this client never uploads. eMule
    /// capability tags and SX2 answers are observed in passing.
    async fn read_next(&mut self) -> Result<Packet, PeerError> {
        loop {
            let packet = self.read().await?;
            if self.discard_upload_request(&packet).await? {
                continue;
            }
            self.observe_packet(&packet).await?;
            return Ok(packet);
        }
    }

    /// Reads the next packet, reporting a silent peer as `None` instead of an
    /// I/O timeout so queue waits can continue until their own deadline.
    async fn read_next_or_idle(&mut self) -> Result<Option<Packet>, PeerError> {
        loop {
            let packet = match self.read().await {
                Ok(packet) => packet,
                Err(PeerError::Timeout(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            if self.discard_upload_request(&packet).await? {
                continue;
            }
            self.observe_packet(&packet).await?;
            return Ok(Some(packet));
        }
    }

    /// Refuses a peer-initiated upload request, because this client never
    /// uploads. Returns whether the packet was such a request.
    async fn discard_upload_request(&mut self, packet: &Packet) -> Result<bool, PeerError> {
        let Some(hash) = upload_request_hash(packet) else {
            return Ok(false);
        };
        self.send(&file_req_ans_no_file(hash)).await?;
        Ok(true)
    }

    async fn observe_packet(&mut self, packet: &Packet) -> Result<(), PeerError> {
        if packet.protocol != PROTOCOL_EMULE {
            return Ok(());
        }
        match packet.opcode {
            opcode::EMULE_INFO_ANSWER => {
                self.observe_emule_info(&packet.payload).await?;
            }
            opcode::ANSWERS_SOURCES2 => {
                if let Some(state) = &self.source_exchange
                    && let Ok(answer) = parse_sources_answer2(&packet.payload)
                {
                    state.sink.push(answer);
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn observe_emule_info(&mut self, payload: &[u8]) -> Result<(), PeerError> {
        let Ok(info) = parse_emule_info(payload) else {
            return Ok(());
        };
        for tag in &info.tags {
            if tag.name == TagName::Id(emule_tag_id::SOURCE_EXCHANGE)
                && let TagValue::U32(version) = tag.value
            {
                self.peer_source_exchange_version = Some(version);
            }
        }
        self.peer_crypt_options = parse_crypt_options(&info.tags);
        if self.peer_crypt_options.requires && !self.stream.is_encrypted() {
            return Err(PeerError::CryptRequired);
        }

        let supported = self.supports_source_exchange2();
        let Some(state) = self.source_exchange.as_mut() else {
            return Ok(());
        };
        if !supported || state.requested {
            return Ok(());
        }
        state.requested = true;
        let hash = state.hash;
        self.send(&request_sources2(hash)).await?;
        Ok(())
    }
}

fn upload_request_hash(packet: &Packet) -> Option<[u8; 16]> {
    let is_upload_request = matches!(
        (packet.protocol, packet.opcode),
        (
            PROTOCOL_EDONKEY,
            opcode::REQUEST_FILENAME
                | opcode::SET_REQ_FILE_ID
                | opcode::HASHSET_REQUEST
                | opcode::START_UPLOAD_REQ
        ) | (PROTOCOL_EMULE, opcode::HASHSET_REQUEST2)
    );
    is_upload_request
        .then(|| {
            packet
                .payload
                .get(..16)
                .and_then(|bytes| bytes.try_into().ok())
        })
        .flatten()
}

/// Errors produced by a peer session.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PeerError {
    /// An I/O operation failed.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    /// The peer sent a malformed packet.
    #[error("wire error: {0}")]
    Wire(#[from] WireError),
    /// A message payload was malformed.
    #[error("message error: {0}")]
    Message(#[from] MessageError),
    /// The operation did not complete within its timeout.
    #[error("timed out while {0}")]
    Timeout(&'static str),
    /// The peer did not offer an upload slot in time.
    #[error("timed out waiting in the peer queue")]
    QueueTimeout,
    /// The peer does not have the requested file.
    #[error("the peer does not have the requested file")]
    NoFile,
    /// The peer refused or cancelled the transfer.
    #[error("the peer refused the transfer (opcode 0x{0:02X})")]
    ExchangeRefused(u8),
    /// The peer sent zlib-compressed data.
    #[error("compressed peer data is not supported")]
    CompressedPartUnsupported,
    /// A direct or proxied connection could not be established.
    #[error("connection error: {0}")]
    Connect(String),
    /// The peer requires CryptLayer obfuscation on a plain connection.
    #[error("the peer requires crypt layer obfuscation")]
    CryptRequired,
    /// The peer sent data outside the requested range.
    #[error("unexpected part range {start}..{end}")]
    UnexpectedRange {
        /// Received range start.
        start: u64,
        /// Received range end.
        end: u64,
    },
    /// The requested range exceeds one ED2K block.
    #[error("requested range is too large: {0} bytes")]
    RangeTooLarge(u64),
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::time::Duration;

    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::protocol::{
        EmuleInfo, Hello, HelloAnswer, build_emule_info, build_hello, build_hello_answer,
        file_req_ans_no_file, parse_emule_info, parse_hello_answer, start_upload_request,
    };
    use crate::wire::{self, PROTOCOL_EDONKEY, PROTOCOL_EMULE, Packet, opcode};

    const HASH: [u8; 16] = [0xAB; 16];

    #[test]
    fn source_sink_drops_answers_beyond_the_queue_cap() {
        let sink = SourceSink::default();
        for _ in 0..(MAX_PENDING_SOURCE_ANSWERS + 5) {
            sink.push(SourceExchangeAnswer {
                version: 4,
                hash: HASH,
                sources: Vec::new(),
            });
        }
        assert_eq!(sink.take().len(), MAX_PENDING_SOURCE_ANSWERS);
    }

    fn config(user_hash: [u8; 16]) -> PeerSessionConfig {
        PeerSessionConfig {
            user_hash,
            client_id: 7,
            tcp_port: 0,
            client_name: "shaul-test".to_string(),
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(2),
            queue_timeout: Duration::from_secs(2),
        }
    }

    fn hello_answer() -> HelloAnswer {
        HelloAnswer {
            user_hash: [3; 16],
            client_id: 0x0102_0304,
            tcp_port: 4662,
            tags: vec![],
            server_ip: Ipv4Addr::new(5, 6, 7, 8),
            server_port: 4661,
        }
    }

    fn emule_answer() -> Packet {
        build_emule_info(
            &EmuleInfo {
                client_version: 1,
                protocol_version: 1,
                tags: vec![],
            },
            true,
        )
        .unwrap()
    }

    async fn spawn_peer<F, Fut>(handler: F) -> (SocketAddrV4, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handler(stream).await;
        });
        (address, handle)
    }

    #[tokio::test]
    async fn connects_to_an_ipv6_peer() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.opcode, opcode::EMULE_INFO);
        });

        let mut session = PeerSession::connect(address, config([9_u8; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn handshakes_refuses_uploads_queues_and_downloads() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.protocol, PROTOCOL_EDONKEY);
            assert_eq!(hello.opcode, opcode::HELLO);
            assert_eq!(hello.payload[0], 0x10);
            assert_eq!(&hello.payload[1..17], &[9_u8; 16]);

            // A peer asking us for an upload must be refused with no-file.
            let unwanted = [0x77_u8; 16];
            wire::write_packet(&mut stream, &start_upload_request(unwanted))
                .await
                .unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let refusal = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(refusal.opcode, opcode::FILE_REQ_ANS_NO_FILE);
            assert_eq!(refusal.protocol, PROTOCOL_EDONKEY);
            assert_eq!(refusal.payload, unwanted.to_vec());

            let info_packet = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info_packet.protocol, PROTOCOL_EMULE);
            assert_eq!(info_packet.opcode, opcode::EMULE_INFO);
            let info = parse_emule_info(&info_packet.payload).unwrap();
            assert!(info.tags.contains(&crate::tags::Tag {
                name: crate::tags::TagName::Id(crate::protocol::emule_tag_id::SOURCE_EXCHANGE),
                value: crate::tags::TagValue::U32(3),
            }));
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            assert_eq!(start.payload, HASH.to_vec());
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::QUEUE_RANKING, vec![3, 0, 0, 0]),
            )
            .await
            .unwrap();
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let hashset_request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hashset_request.opcode, opcode::HASHSET_REQUEST);
            assert_eq!(hashset_request.payload, HASH.to_vec());
            let mut hashset = 1_u16.to_le_bytes().to_vec();
            hashset.extend_from_slice(&[0x11; 16]);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::HASHSET_ANSWER, hashset),
            )
            .await
            .unwrap();

            let parts_request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(parts_request.opcode, opcode::REQUEST_PARTS);
            let start_offset =
                u32::from_le_bytes(parts_request.payload[16..20].try_into().unwrap());
            let end_offset = u32::from_le_bytes(parts_request.payload[28..32].try_into().unwrap());
            assert_eq!((start_offset, end_offset), (100, 110));
            for (from, to) in [(100_u32, 105_u32), (105, 110)] {
                let mut payload = Vec::from(HASH);
                payload.extend_from_slice(&from.to_le_bytes());
                payload.extend_from_slice(&to.to_le_bytes());
                payload.extend_from_slice(&vec![0xAA; (to - from) as usize]);
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                )
                .await
                .unwrap();
            }
        })
        .await;

        let mut session = PeerSession::connect(address, config([9; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        assert_eq!(session.fetch_hashset(HASH).await.unwrap(), vec![[0x11; 16]]);
        assert_eq!(
            session.download_range(HASH, 100, 110).await.unwrap(),
            vec![0xAA; 10]
        );
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn answers_an_inbound_callback_hello_and_downloads() {
        let data = b"inbound callback data".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock_data = data.clone();
        let mock = tokio::spawn(async move {
            // The called-back LowID peer dials us and speaks first.
            let mut stream = TcpStream::connect(address).await.unwrap();
            let hello = Hello {
                user_hash: [4; 16],
                client_id: 0x0012_3456,
                tcp_port: 4662,
                tags: vec![],
                server_ip: Ipv4Addr::LOCALHOST,
                server_port: 4661,
            };
            wire::write_packet(&mut stream, &build_hello(&hello).unwrap())
                .await
                .unwrap();
            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.protocol, PROTOCOL_EMULE);
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            let answer = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(answer.protocol, PROTOCOL_EDONKEY);
            assert_eq!(answer.opcode, opcode::HELLO_ANSWER);
            let parsed = parse_hello_answer(&answer.payload).unwrap();
            assert_eq!(parsed.tcp_port, 45555);
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.opcode, opcode::REQUEST_PARTS);
            let start_offset = u32::from_le_bytes(request.payload[16..20].try_into().unwrap());
            let end_offset = u32::from_le_bytes(request.payload[28..32].try_into().unwrap());
            assert_eq!(
                (start_offset as usize, end_offset as usize),
                (0, mock_data.len())
            );
            let mut payload = Vec::from(HASH);
            payload.extend_from_slice(&start_offset.to_le_bytes());
            payload.extend_from_slice(&end_offset.to_le_bytes());
            payload.extend_from_slice(&mock_data);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
            )
            .await
            .unwrap();
        });

        let (stream, _) = listener.accept().await.unwrap();
        let mut config = config([9; 16]);
        config.tcp_port = 45555;
        let mut session = PeerSession::accept(stream, config);
        let hello = session.handshake_inbound().await.unwrap();
        assert_eq!(hello.client_id, 0x0012_3456);
        assert_eq!(hello.user_hash, [4; 16]);
        session.wait_for_upload_slot(HASH).await.unwrap();
        let part = session
            .download_range(HASH, 0, data.len() as u64)
            .await
            .unwrap();
        assert_eq!(part, data);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_a_peer_requiring_obfuscation_on_a_plain_stream() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            let requires = build_emule_info(
                &EmuleInfo {
                    client_version: 1,
                    protocol_version: 1,
                    tags: vec![crate::tags::Tag {
                        name: crate::tags::TagName::Id(crate::protocol::emule_tag_id::MISCOPTIONS2),
                        value: crate::tags::TagValue::U32(
                            crate::protocol::misc_options2::REQUIRES_CRYPT_LAYER,
                        ),
                    }],
                },
                true,
            )
            .unwrap();
            wire::write_packet(&mut stream, &requires).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        let error = session.wait_for_upload_slot(HASH).await.unwrap_err();
        assert!(matches!(error, PeerError::CryptRequired));
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn initiates_an_obfuscated_peer_handshake() {
        let target_hash = [0x42; 16];
        let (address, mock) = spawn_peer(move |stream| async move {
            let mut stream = CryptStream::new(stream);
            assert!(stream.accept_obfuscated(target_hash).await.unwrap());
            let hello = stream.read_packet().await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            stream
                .write_packet(&build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let info = stream.read_packet().await.unwrap();
            assert_eq!(info.protocol, PROTOCOL_EMULE);
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            stream.write_packet(&emule_answer()).await.unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([9; 16]))
            .await
            .unwrap();
        session.enable_obfuscation(target_hash).await.unwrap();
        assert!(session.stream.is_encrypted());
        session.handshake().await.unwrap();
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn accepts_an_obfuscated_inbound_peer_handshake() {
        let own_hash = [7; 16];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let stream = TcpStream::connect(address).await.unwrap();
            let mut stream = CryptStream::new(stream);
            stream.enable_outgoing(own_hash).await.unwrap();
            let hello = Hello {
                user_hash: [4; 16],
                client_id: 0x0012_3456,
                tcp_port: 4662,
                tags: vec![],
                server_ip: Ipv4Addr::LOCALHOST,
                server_port: 4661,
            };
            stream
                .write_packet(&build_hello(&hello).unwrap())
                .await
                .unwrap();
            let info = stream.read_packet().await.unwrap();
            assert_eq!(info.protocol, PROTOCOL_EMULE);
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            let answer = stream.read_packet().await.unwrap();
            assert_eq!(answer.opcode, opcode::HELLO_ANSWER);
            assert_eq!(parse_hello_answer(&answer.payload).unwrap().tcp_port, 45555);
        });

        let (stream, _) = listener.accept().await.unwrap();
        let mut config = config(own_hash);
        config.tcp_port = 45555;
        let mut session = PeerSession::accept(stream, config);
        let hello = session.handshake_inbound().await.unwrap();
        assert_eq!(hello.client_id, 0x0012_3456);
        assert!(session.stream.is_encrypted());
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn fetches_aich_hashsets_with_hashset2() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.protocol, PROTOCOL_EMULE);
            assert_eq!(request.opcode, opcode::HASHSET_REQUEST2);

            let mut answer = vec![0x07];
            answer.extend_from_slice(&[0x11; 16]);
            answer.extend_from_slice(&123_u64.to_le_bytes());
            answer.extend_from_slice(&[0x22; 20]);
            answer.push(0x03);
            answer.extend_from_slice(&[0x11; 16]);
            answer.extend_from_slice(&1_u16.to_le_bytes());
            answer.extend_from_slice(&[0x33; 16]);
            answer.extend_from_slice(&[0x22; 20]);
            answer.extend_from_slice(&1_u16.to_le_bytes());
            answer.extend_from_slice(&[0x44; 20]);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EMULE, opcode::HASHSET_ANSWER2, answer),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        let file = FileIdentifier {
            hash: [0x11; 16],
            size: Some(123),
            aich: Some([0x22; 20]),
        };
        let answer = session.fetch_hashset2(&file, 0x03).await.unwrap();
        assert_eq!(answer.file, file);
        assert_eq!(answer.options, 0x03);
        assert_eq!(answer.md4.unwrap().hashes, vec![[0x33; 16]]);
        assert_eq!(answer.aich.unwrap().part_hashes, vec![[0x44; 20]]);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn requests_aich_recovery_data() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.protocol, PROTOCOL_EDONKEY);
            assert_eq!(request.opcode, opcode::AICH_REQUEST);
            assert_eq!(request.payload.len(), 38);

            let mut answer = Vec::from(HASH);
            answer.extend_from_slice(&2_u16.to_le_bytes());
            answer.extend_from_slice(&[0x22; 20]);
            answer.extend_from_slice(&1_u16.to_le_bytes());
            answer.extend_from_slice(&2_u16.to_le_bytes());
            answer.extend_from_slice(&[0xAA; 20]);
            answer.extend_from_slice(&0_u16.to_le_bytes());
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::AICH_ANSWER, answer),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        let parsed = session
            .request_aich_recovery(HASH, 2, [0x22; 20], false)
            .await
            .unwrap();
        let AichAnswerParse::Success(answer) = parsed else {
            panic!("expected AICH recovery data");
        };
        assert_eq!(answer.part, 2);
        assert_eq!(answer.recovery.len(), 1);
        assert_eq!(answer.recovery[0].identifier, 2);
        assert_eq!(answer.recovery[0].hash, [0xAA; 20]);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn decodes_compressed_parts_from_a_peer() {
        use std::io::Write as _;

        let data = b"compressed part payload".to_vec();
        let peer_data = data.clone();
        let (address, mock) = spawn_peer(move |mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();
            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.opcode, opcode::REQUEST_PARTS);

            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&peer_data).unwrap();
            let compressed = encoder.finish().unwrap();
            let mut answer = Vec::from(HASH);
            answer.extend_from_slice(&0_u32.to_le_bytes());
            answer.extend_from_slice(&(peer_data.len() as u32).to_le_bytes());
            answer.extend_from_slice(&compressed);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::COMPRESSED_PART, answer),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        let part = session
            .download_range(HASH, 0, data.len() as u64)
            .await
            .unwrap();
        assert_eq!(part, data);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn keeps_waiting_for_an_upload_slot_through_idle_reads() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::QUEUE_RANKING, vec![1, 0, 0, 0]),
            )
            .await
            .unwrap();
            // The peer is silent while we sit in its queue, longer than the
            // per-read I/O timeout but well within the queue timeout.
            tokio::time::sleep(Duration::from_millis(700)).await;
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();
        })
        .await;

        let mut config = config([1; 16]);
        config.io_timeout = Duration::from_millis(300);
        config.queue_timeout = Duration::from_secs(5);
        let mut session = PeerSession::connect(address, config).await.unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn reports_a_queue_timeout_when_the_peer_stays_silent() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            // Hold the connection open in silence, like a peer that keeps us
            // queued.
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;

        let mut config = config([1; 16]);
        config.io_timeout = Duration::from_millis(100);
        config.queue_timeout = Duration::from_millis(400);
        let mut session = PeerSession::connect(address, config).await.unwrap();
        session.handshake().await.unwrap();
        let error = session.wait_for_upload_slot(HASH).await.unwrap_err();
        assert!(matches!(error, PeerError::QueueTimeout));
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn reports_a_missing_file_after_starting_an_upload() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(&mut stream, &file_req_ans_no_file(HASH))
                .await
                .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        let error = session.wait_for_upload_slot(HASH).await.unwrap_err();
        assert!(matches!(error, PeerError::NoFile));
        drop(session);
        mock.await.unwrap();
    }

    fn source_exchange_answer(hash: [u8; 16], source: SocketAddrV4) -> Packet {
        let mut payload = vec![4];
        payload.extend_from_slice(&hash);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&source.ip().octets());
        payload.extend_from_slice(&source.port().to_le_bytes());
        payload.extend_from_slice(&0_u32.to_le_bytes());
        payload.extend_from_slice(&0_u16.to_le_bytes());
        payload.extend_from_slice(&[0x44; 16]);
        payload.push(0);
        Packet::new(PROTOCOL_EMULE, opcode::ANSWERS_SOURCES2, payload)
    }

    fn source_exchange_info_answer() -> Packet {
        build_emule_info(
            &EmuleInfo {
                client_version: 1,
                protocol_version: 1,
                tags: vec![crate::tags::Tag {
                    name: crate::tags::TagName::Id(crate::protocol::emule_tag_id::SOURCE_EXCHANGE),
                    value: crate::tags::TagValue::U32(3),
                }],
            },
            true,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn requests_source_exchange2_after_learning_peer_capabilities() {
        let discovered = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 4662);
        let (address, mock) = spawn_peer(move |mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &source_exchange_info_answer())
                .await
                .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);

            // The request is sent as soon as the capability tag arrives.
            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.protocol, PROTOCOL_EMULE);
            assert_eq!(request.opcode, opcode::REQUESTS_SOURCES2);
            let mut expected = Vec::from(HASH);
            expected.push(4);
            expected.extend_from_slice(&0_u16.to_le_bytes());
            assert_eq!(request.payload, expected);

            wire::write_packet(&mut stream, &source_exchange_answer(HASH, discovered))
                .await
                .unwrap();
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            // This client never answers source requests with a source list.
            while let Ok(packet) = wire::read_packet(&mut stream).await {
                assert_ne!(packet.opcode, opcode::ANSWERS_SOURCES2);
            }
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        let sink = SourceSink::default();
        session.enable_source_exchange(HASH, sink.clone());
        session.wait_for_upload_slot(HASH).await.unwrap();
        assert!(session.supports_source_exchange2());

        let answers = sink.take();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].hash, HASH);
        assert_eq!(answers[0].sources.len(), 1);
        assert_eq!(answers[0].sources[0].socket_addr(), Some(discovered));

        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn refuses_hashset2_requests_with_no_file() {
        let (address, mock) = spawn_peer(|mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);

            let mut request = Vec::from(HASH);
            request.push(0x01);
            request.extend_from_slice(&[0x03, 0x00]);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EMULE, opcode::HASHSET_REQUEST2, request),
            )
            .await
            .unwrap();

            let refusal = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(refusal.protocol, PROTOCOL_EDONKEY);
            assert_eq!(refusal.opcode, opcode::FILE_REQ_ANS_NO_FILE);
            assert_eq!(refusal.payload, HASH.to_vec());

            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_ranges_above_four_gib_with_i64_opcodes() {
        let offset = u64::from(u32::MAX) + 4096;
        let (address, mock) = spawn_peer(move |mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.protocol, PROTOCOL_EDONKEY);
            assert_eq!(request.opcode, opcode::REQUEST_PARTS_I64);
            let requested_start = u64::from_le_bytes(request.payload[16..24].try_into().unwrap());
            let requested_end = u64::from_le_bytes(request.payload[40..48].try_into().unwrap());
            assert_eq!((requested_start, requested_end), (offset, offset + 10));

            let mut payload = Vec::from(HASH);
            payload.extend_from_slice(&offset.to_le_bytes());
            payload.extend_from_slice(&(offset + 10).to_le_bytes());
            payload.extend_from_slice(&[0xBB; 10]);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART_I64, payload),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        session.wait_for_upload_slot(HASH).await.unwrap();
        assert_eq!(
            session
                .download_range(HASH, offset, offset + 10)
                .await
                .unwrap(),
            vec![0xBB; 10]
        );
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn request_sources2_waits_for_the_matching_hash() {
        let discovered = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 3), 4662);
        let (address, mock) = spawn_peer(move |mut stream| async move {
            let _hello = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &build_hello_answer(&hello_answer()).unwrap())
                .await
                .unwrap();
            let _info = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &emule_answer())
                .await
                .unwrap();

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.opcode, opcode::REQUESTS_SOURCES2);
            wire::write_packet(&mut stream, &source_exchange_answer([0x77; 16], discovered))
                .await
                .unwrap();
            wire::write_packet(&mut stream, &source_exchange_answer(HASH, discovered))
                .await
                .unwrap();
        })
        .await;

        let mut session = PeerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.handshake().await.unwrap();
        let answer = session.request_sources2(HASH).await.unwrap();
        assert_eq!(answer.hash, HASH);
        assert_eq!(answer.sources[0].socket_addr(), Some(discovered));
        drop(session);
        mock.await.unwrap();
    }
}
