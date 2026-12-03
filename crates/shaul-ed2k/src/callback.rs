//! Inbound TCP listener for ED2K LowID server callbacks.
//!
//! A LowID peer cannot accept incoming connections. To download from one, the
//! client asks its server to forward `OP_CALLBACKREQUESTED` to the peer, which
//! then dials the address and port advertised at login. This module owns that
//! listener and matches the dialling peer by the client ID in its hello.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use thiserror::Error;
use tokio::net::TcpListener;
use tokio::time::timeout;

use crate::peer::{PeerSession, PeerSessionConfig};

/// A listener that accepts callback connections from LowID peers.
pub struct CallbackListener {
    listener: TcpListener,
}

impl CallbackListener {
    /// Binds all IPv4 interfaces on `port`; zero picks an ephemeral port.
    pub async fn bind(port: u16) -> Result<Self, CallbackError> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
        Ok(Self { listener })
    }

    /// Port to advertise in `OP_LOGINREQUEST` and `OP_HELLO`.
    pub fn port(&self) -> u16 {
        self.listener
            .local_addr()
            .map(|address| address.port())
            .unwrap_or(0)
    }

    /// Waits for a peer whose hello carries `expected_client_id`.
    ///
    /// Connections that fail the handshake or report another client ID are
    /// dropped until the deadline. A peer that reports client ID zero is
    /// accepted because some clients have not learned their ID yet.
    pub async fn accept_matching(
        &self,
        expected_client_id: u32,
        wait: Duration,
        config: PeerSessionConfig,
    ) -> Result<PeerSession, CallbackError> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(CallbackError::Timeout);
            }
            let (stream, _) = match timeout(remaining, self.listener.accept()).await {
                Ok(Ok(accepted)) => accepted,
                Ok(Err(error)) => return Err(CallbackError::Io(error)),
                Err(_) => return Err(CallbackError::Timeout),
            };
            let mut session = PeerSession::accept(stream, config.clone());
            match timeout(remaining, session.handshake_inbound()).await {
                Ok(Ok(hello)) if hello.client_id == expected_client_id || hello.client_id == 0 => {
                    return Ok(session);
                }
                Ok(Ok(hello)) => tracing::debug!(
                    expected = %expected_client_id,
                    actual = %hello.client_id,
                    "ignoring a callback connection from another client"
                ),
                Ok(Err(error)) => {
                    tracing::debug!(%error, "ignoring a failed callback handshake");
                }
                Err(_) => {}
            }
        }
    }
}

/// Errors produced while waiting for a callback connection.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CallbackError {
    /// The listener could not be created or accept a connection.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    /// No matching peer connected before the deadline.
    #[error("timed out waiting for the ED2K callback connection")]
    Timeout,
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tokio::net::TcpStream;

    use super::*;
    use crate::protocol::{Hello, build_hello};
    use crate::wire;

    fn peer_config() -> PeerSessionConfig {
        PeerSessionConfig {
            user_hash: [9; 16],
            client_id: 0x0102_0304,
            tcp_port: 45555,
            client_name: "shaul-test".to_string(),
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(2),
            queue_timeout: Duration::from_secs(2),
        }
    }

    async fn dial_callback(port: u16, client_id: u32) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let hello = Hello {
            user_hash: [5; 16],
            client_id,
            tcp_port: 4662,
            tags: vec![],
            server_ip: Ipv4Addr::LOCALHOST,
            server_port: 4661,
        };
        wire::write_packet(&mut stream, &build_hello(&hello).unwrap())
            .await
            .unwrap();
        let info = wire::read_packet(&mut stream).await.unwrap();
        assert_eq!(info.protocol, crate::wire::PROTOCOL_EMULE);
        let answer = wire::read_packet(&mut stream).await.unwrap();
        assert_eq!(answer.protocol, crate::wire::PROTOCOL_EDONKEY);
        assert_eq!(answer.opcode, crate::wire::opcode::HELLO_ANSWER);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn accepts_a_matching_callback_client() {
        let listener = CallbackListener::bind(0).await.unwrap();
        assert_ne!(listener.port(), 0);
        let dial = tokio::spawn(dial_callback(listener.port(), 0x0012_3456));
        let session = listener
            .accept_matching(0x0012_3456, Duration::from_secs(2), peer_config())
            .await
            .unwrap();
        drop(session);
        dial.await.unwrap();
    }

    #[tokio::test]
    async fn skips_connections_from_other_clients() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let first = tokio::spawn(dial_callback(listener.port(), 0x0011_1111));
        let second = tokio::spawn(dial_callback(listener.port(), 0x0012_3456));
        let session = listener
            .accept_matching(0x0012_3456, Duration::from_secs(3), peer_config())
            .await
            .unwrap();
        drop(session);
        let _ = first.await;
        second.await.unwrap();
    }

    #[tokio::test]
    async fn times_out_without_a_connection() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let error = match listener
            .accept_matching(0x0012_3456, Duration::from_millis(100), peer_config())
            .await
        {
            Ok(_) => panic!("expected the callback wait to time out"),
            Err(error) => error,
        };
        assert!(matches!(error, CallbackError::Timeout));
    }
}
