//! ED2K server TCP session: login and source queries.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use thiserror::Error;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::protocol::{
    LoginRequest, MessageError, SourceEntry, callback_request, default_login_tags,
    get_sources_request, parse_callback_failed, parse_found_sources, parse_id_change,
};
use crate::wire::{PROTOCOL_EDONKEY, Packet, WireError, opcode};

/// Settings for one server connection.
#[derive(Clone, Debug)]
pub struct ServerSessionConfig {
    /// Random per-process client hash.
    pub user_hash: [u8; 16],
    /// Client ID from a previous login, or zero.
    pub client_id: u32,
    /// Advertised TCP listen port; zero for this outbound-only client.
    pub tcp_port: u16,
    /// Client name sent in login tags.
    pub client_name: String,
    /// Timeout for establishing the TCP connection.
    pub connect_timeout: Duration,
    /// Timeout for each packet read or write.
    pub io_timeout: Duration,
}

/// Result of a successful server login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginOutcome {
    /// Client ID assigned by the server.
    pub client_id: u32,
}

/// Outcome of asking a server to deliver an `OP_CALLBACKREQUEST`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallbackOutcome {
    /// The server accepted the request; the LowID peer may connect back.
    Forwarded,
    /// The server reported that the request could not be delivered.
    Failed,
}

/// An active TCP session with one eD2K server.
pub struct ServerSession {
    stream: crate::crypt::CryptStream,
    config: ServerSessionConfig,
}

impl ServerSession {
    /// Connects to `address` without sending a login yet.
    pub async fn connect(
        address: impl Into<SocketAddr>,
        config: ServerSessionConfig,
    ) -> Result<Self, ServerError> {
        Self::connect_with_proxy(address, config, None, &[]).await
    }

    /// Connects to `address`, optionally through `proxy`.
    pub async fn connect_with_proxy(
        address: impl Into<SocketAddr>,
        config: ServerSessionConfig,
        proxy: Option<&Url>,
        no_proxy: &[String],
    ) -> Result<Self, ServerError> {
        Self::connect_inner(address.into(), config, proxy, no_proxy, false).await
    }

    /// Connects and performs the server-connection DH obfuscation handshake.
    pub async fn connect_with_proxy_obfuscated(
        address: impl Into<SocketAddr>,
        config: ServerSessionConfig,
        proxy: Option<&Url>,
        no_proxy: &[String],
    ) -> Result<Self, ServerError> {
        Self::connect_inner(address.into(), config, proxy, no_proxy, true).await
    }

    async fn connect_inner(
        address: SocketAddr,
        config: ServerSessionConfig,
        proxy: Option<&Url>,
        no_proxy: &[String],
        obfuscated: bool,
    ) -> Result<Self, ServerError> {
        let stream = if proxy.is_none() {
            timeout(config.connect_timeout, TcpStream::connect(address))
                .await
                .map_err(|_| ServerError::Timeout("connecting to the server"))??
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
            .map_err(|_| ServerError::Timeout("connecting to the server"))?
            .map_err(|error| ServerError::Connect(error.to_string()))?
        };
        let _ = stream.set_nodelay(true);
        let mut stream = crate::crypt::CryptStream::new(stream);
        if obfuscated {
            timeout(config.connect_timeout, stream.enable_server_connection())
                .await
                .map_err(|_| ServerError::Timeout("negotiating server obfuscation"))?
                .map_err(|error| ServerError::Connect(error.to_string()))?;
        }
        Ok(Self { stream, config })
    }

    /// Sends the login request and waits for the assigned client ID.
    ///
    /// Server messages, status reports and identity packets received before
    /// the ID change are ignored.
    pub async fn login(&mut self) -> Result<LoginOutcome, ServerError> {
        let request = LoginRequest {
            user_hash: self.config.user_hash,
            client_id: self.config.client_id,
            tcp_port: self.config.tcp_port,
            tags: default_login_tags(&self.config.client_name),
        };
        self.send(&request.encode()?).await?;
        loop {
            let packet = self.read().await?;
            if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::ID_CHANGE {
                return Ok(LoginOutcome {
                    client_id: parse_id_change(&packet.payload)?.client_id,
                });
            }
        }
    }

    /// Queries the server for sources of one file.
    ///
    /// Unrelated packets are ignored while waiting for a matching
    /// `OP_FOUNDSOURCES` reply.
    pub async fn query_sources(
        &mut self,
        hash: [u8; 16],
        size: u64,
    ) -> Result<Vec<SourceEntry>, ServerError> {
        self.send(&get_sources_request(hash, size)).await?;
        loop {
            let packet = self.read().await?;
            if packet.protocol != PROTOCOL_EDONKEY {
                continue;
            }
            match packet.opcode {
                opcode::FOUND_SOURCES => {
                    let found = parse_found_sources(&packet.payload)?;
                    if found.hash == hash {
                        return Ok(found.sources);
                    }
                }
                opcode::FOUND_SOURCES_OBFUSCATED => {
                    tracing::warn!("ignoring obfuscated source reply");
                }
                _ => {}
            }
        }
    }

    /// Asks the server to tell `client_id` to connect to our advertised TCP
    /// port, waiting up to `wait` for an immediate failure.
    ///
    /// `OP_CALLBACKREQUESTED` is sent to the LowID peer, not to us, so silence
    /// means the request was forwarded. The callback connection then arrives
    /// on the listener whose port was advertised at login.
    pub async fn request_callback(
        &mut self,
        client_id: u32,
        wait: Duration,
    ) -> Result<CallbackOutcome, ServerError> {
        self.send(&callback_request(client_id)).await?;
        let failure = async {
            loop {
                let packet = self.read().await?;
                if packet.protocol == PROTOCOL_EDONKEY && packet.opcode == opcode::CALLBACK_FAILED {
                    parse_callback_failed(&packet.payload)?;
                    return Ok::<_, ServerError>(CallbackOutcome::Failed);
                }
            }
        };
        match timeout(wait, failure).await {
            Ok(result) => result,
            Err(_) => Ok(CallbackOutcome::Forwarded),
        }
    }

    async fn send(&mut self, packet: &Packet) -> Result<(), ServerError> {
        timeout(self.config.io_timeout, self.stream.write_packet(packet))
            .await
            .map_err(|_| ServerError::Timeout("writing to the server"))?
            .map_err(ServerError::Wire)
    }

    async fn read(&mut self) -> Result<Packet, ServerError> {
        timeout(self.config.io_timeout, self.stream.read_packet())
            .await
            .map_err(|_| ServerError::Timeout("reading from the server"))?
            .map_err(ServerError::Wire)
    }
}

/// Generates a random 16-byte client hash for one process.
pub fn random_user_hash() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}

/// Errors produced by a server session.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ServerError {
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
    /// A direct or proxied connection could not be established.
    #[error("connection error: {0}")]
    Connect(String),
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::{SocketAddr, SocketAddrV4};
    use std::time::Duration;

    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::wire::{self, PROTOCOL_EDONKEY, Packet};

    const HASH: [u8; 16] = [0xAB; 16];

    fn config(user_hash: [u8; 16]) -> ServerSessionConfig {
        ServerSessionConfig {
            user_hash,
            client_id: 0,
            tcp_port: 0,
            client_name: "shaul-test".to_string(),
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(2),
        }
    }

    async fn spawn_server<F, Fut>(handler: F) -> (SocketAddrV4, tokio::task::JoinHandle<()>)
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

    fn id_change(client_id: u32) -> Packet {
        Packet::new(
            PROTOCOL_EDONKEY,
            crate::wire::opcode::ID_CHANGE,
            client_id.to_le_bytes().to_vec(),
        )
    }

    fn found_sources(hash: [u8; 16], sources: &[(u32, u16)]) -> Packet {
        let mut payload = Vec::from(hash);
        payload.push(sources.len() as u8);
        for (client_id, port) in sources {
            payload.extend_from_slice(&client_id.to_le_bytes());
            payload.extend_from_slice(&port.to_le_bytes());
        }
        Packet::new(
            PROTOCOL_EDONKEY,
            crate::wire::opcode::FOUND_SOURCES,
            payload,
        )
    }

    async fn spawn_connect_proxy(target: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = client.read(&mut chunk).await.unwrap();
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request.starts_with(&format!("CONNECT {target} ")),
                "{request}"
            );
            let mut upstream = TcpStream::connect(target).await.unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let _ = copy_bidirectional(&mut client, &mut upstream).await;
        });
        (address, handle)
    }

    #[tokio::test]
    async fn logs_in_through_an_http_connect_proxy() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.opcode, crate::wire::opcode::LOGIN_REQUEST);
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
        })
        .await;
        let (proxy, proxy_handle) = spawn_connect_proxy(SocketAddr::V4(address)).await;
        let proxy_url = Url::parse(&format!("http://{proxy}")).unwrap();
        let mut session =
            ServerSession::connect_with_proxy(address, config([7; 16]), Some(&proxy_url), &[])
                .await
                .unwrap();
        let outcome = session.login().await.unwrap();
        assert_eq!(outcome.client_id, 0x0102_0304);
        drop(session);
        mock.await.unwrap();
        proxy_handle.await.unwrap();
    }

    #[tokio::test]
    async fn logs_in_and_queries_sources() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.protocol, PROTOCOL_EDONKEY);
            assert_eq!(login.opcode, crate::wire::opcode::LOGIN_REQUEST);
            assert_eq!(&login.payload[..16], &[7_u8; 16]);
            assert_eq!(&login.payload[16..20], &0_u32.to_le_bytes());
            assert_eq!(&login.payload[20..22], &0_u16.to_le_bytes());
            let tag_count = u32::from_le_bytes(login.payload[22..26].try_into().unwrap());
            assert_eq!(tag_count, 3);
            let tags = crate::tags::parse_tags(&login.payload[26..]).unwrap();
            assert!(tags.contains(&crate::tags::Tag {
                name: crate::tags::TagName::Id(0x01),
                value: crate::tags::TagValue::String("shaul-test".to_string()),
            }));

            let mut id = 0x0102_0304_u32.to_le_bytes().to_vec();
            id.push(0xFF);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, crate::wire::opcode::ID_CHANGE, id),
            )
            .await
            .unwrap();

            let query = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(query.opcode, crate::wire::opcode::GET_SOURCES);
            let mut expected = Vec::from(HASH);
            expected.extend_from_slice(&1234_u32.to_le_bytes());
            assert_eq!(query.payload, expected);

            wire::write_packet(&mut stream, &found_sources(HASH, &[(0x0102_0304, 4662)]))
                .await
                .unwrap();
        })
        .await;

        let mut session = ServerSession::connect(address, config([7; 16]))
            .await
            .unwrap();
        let outcome = session.login().await.unwrap();
        assert_eq!(outcome.client_id, 0x0102_0304);
        let sources = session.query_sources(HASH, 1234).await.unwrap();
        assert_eq!(
            sources,
            vec![SourceEntry {
                client_id: 0x0102_0304,
                port: 4662
            }]
        );
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn logs_in_over_an_ipv6_server_connection() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.opcode, crate::wire::opcode::LOGIN_REQUEST);
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
        });

        let mut session = ServerSession::connect(address, config([7_u8; 16]))
            .await
            .unwrap();
        let outcome = session.login().await.unwrap();
        assert_eq!(outcome.client_id, 0x0102_0304);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn logs_in_over_an_obfuscated_server_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (address, handle) = spawn_server(|mut stream| async move {
            let mut marker = [0_u8; 1];
            stream.read_exact(&mut marker).await.unwrap();
            let mut client_public = [0_u8; 96];
            stream.read_exact(&mut client_public).await.unwrap();
            let mut padding_len = [0_u8; 1];
            stream.read_exact(&mut padding_len).await.unwrap();
            let mut padding = vec![0_u8; usize::from(padding_len[0])];
            stream.read_exact(&mut padding).await.unwrap();

            let private = num_bigint::BigUint::from(0xdead_beef_u64);
            let public = crate::crypt::dh_public_key(&private);
            stream.write_all(&public).await.unwrap();
            let shared = crate::crypt::dh_shared_key(&client_public, &private);
            let (client_send, client_receive) = crate::crypt::server_connection_keys(&shared);
            let mut receive = crate::crypt::Rc4::new(&client_send, 1024);
            let mut send = crate::crypt::Rc4::new(&client_receive, 1024);

            let mut negotiation = Vec::new();
            negotiation.extend_from_slice(&crate::crypt::MAGIC_SYNC.to_le_bytes());
            negotiation.extend_from_slice(&[0, 0, 0]);
            send.apply(&mut negotiation);
            stream.write_all(&negotiation).await.unwrap();
            stream.flush().await.unwrap();

            let mut response = [0_u8; 6];
            stream.read_exact(&mut response).await.unwrap();
            receive.apply(&mut response);
            assert_eq!(
                u32::from_le_bytes(response[0..4].try_into().unwrap()),
                crate::crypt::MAGIC_SYNC
            );
            let mut response_padding = vec![0_u8; usize::from(response[5])];
            stream.read_exact(&mut response_padding).await.unwrap();
            receive.apply(&mut response_padding);

            let mut header = [0_u8; 5];
            stream.read_exact(&mut header).await.unwrap();
            receive.apply(&mut header);
            assert_eq!(header[0], PROTOCOL_EDONKEY);
            let size = u32::from_le_bytes(header[1..5].try_into().unwrap()) as usize;
            let mut body = vec![0_u8; size];
            stream.read_exact(&mut body).await.unwrap();
            receive.apply(&mut body);
            assert_eq!(body[0], crate::wire::opcode::LOGIN_REQUEST);

            let mut frame = wire::encode(&id_change(0x0102_0304)).unwrap();
            send.apply(&mut frame);
            stream.write_all(&frame).await.unwrap();
            stream.flush().await.unwrap();
        })
        .await;

        let mut session =
            ServerSession::connect_with_proxy_obfuscated(address, config([7_u8; 16]), None, &[])
                .await
                .unwrap();
        let outcome = session.login().await.unwrap();
        assert_eq!(outcome.client_id, 0x0102_0304);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn advertises_the_callback_port_at_login() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.opcode, crate::wire::opcode::LOGIN_REQUEST);
            assert_eq!(
                u16::from_le_bytes(login.payload[20..22].try_into().unwrap()),
                4662
            );
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
        })
        .await;

        let mut config = config([7; 16]);
        config.tcp_port = 4662;
        let mut session = ServerSession::connect(address, config).await.unwrap();
        session.login().await.unwrap();
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn requests_a_server_callback_and_reports_failure() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let _login = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
            let callback = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(callback.protocol, PROTOCOL_EDONKEY);
            assert_eq!(callback.opcode, crate::wire::opcode::CALLBACK_REQUEST);
            assert_eq!(callback.payload, 0x0012_3456_u32.to_le_bytes().to_vec());
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    crate::wire::opcode::CALLBACK_FAILED,
                    Vec::new(),
                ),
            )
            .await
            .unwrap();
        })
        .await;

        let mut session = ServerSession::connect(address, config([7; 16]))
            .await
            .unwrap();
        session.login().await.unwrap();
        let outcome = session
            .request_callback(0x0012_3456, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(outcome, CallbackOutcome::Failed);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_server_leaves_the_callback_forwarded() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let _login = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
            let _callback = wire::read_packet(&mut stream).await.unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
        })
        .await;

        let mut session = ServerSession::connect(address, config([7; 16]))
            .await
            .unwrap();
        session.login().await.unwrap();
        let outcome = session
            .request_callback(0x0012_3456, Duration::from_millis(100))
            .await
            .unwrap();
        assert_eq!(outcome, CallbackOutcome::Forwarded);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn login_ignores_server_messages_before_the_id_change() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let _login = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    crate::wire::opcode::SERVER_MESSAGE,
                    b"welcome".to_vec(),
                ),
            )
            .await
            .unwrap();
            wire::write_packet(&mut stream, &id_change(42))
                .await
                .unwrap();
        })
        .await;

        let mut session = ServerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        assert_eq!(session.login().await.unwrap().client_id, 42);
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn query_ignores_other_packets_and_accepts_empty_results() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let _login = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(&mut stream, &id_change(1))
                .await
                .unwrap();
            let _query = wire::read_packet(&mut stream).await.unwrap();
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    crate::wire::opcode::SERVER_STATUS,
                    vec![0; 8],
                ),
            )
            .await
            .unwrap();
            wire::write_packet(&mut stream, &found_sources(HASH, &[]))
                .await
                .unwrap();
        })
        .await;

        let mut session = ServerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        session.login().await.unwrap();
        assert!(session.query_sources(HASH, 0).await.unwrap().is_empty());
        drop(session);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn fails_when_the_server_closes_before_login_completes() {
        let (address, mock) = spawn_server(|mut stream| async move {
            let _login = wire::read_packet(&mut stream).await.unwrap();
            drop(stream);
        })
        .await;

        let mut session = ServerSession::connect(address, config([1; 16]))
            .await
            .unwrap();
        assert!(session.login().await.is_err());
        mock.await.unwrap();
    }

    #[test]
    fn random_user_hashes_differ_between_sessions() {
        assert_ne!(random_user_hash(), random_user_hash());
    }
}
