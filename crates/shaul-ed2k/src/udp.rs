//! eDonkey server UDP source queries.
//!
//! Servers listen for UDP on their TCP port plus four. A source query is a
//! single datagram `<0xE3><opcode><hash 16>[<size 4>]`; the server answers
//! with `<0xE3><0x9B><hash 16><count 1><client ID 4><port 2>...`, possibly
//! repeating the framed packet inside one datagram.
//!
//! This is not Kad: Kad is the separate Kademlia DHT on its own UDP port.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::protocol::SourceEntry;
use crate::wire::PROTOCOL_EDONKEY;

/// Servers answer source queries on their TCP port plus this offset.
pub const SERVER_UDP_PORT_OFFSET: u16 = 4;

/// `OP_GLOBGETSOURCES`: `<HASH 16>`.
const OP_GLOBGETSOURCES: u8 = 0x9A;
/// `OP_GLOBGETSOURCES2`: `<HASH 16><FILESIZE 4>`.
const OP_GLOBGETSOURCES2: u8 = 0x94;
/// `OP_GLOBFOUNDSOURCES`.
const OP_GLOBFOUNDSOURCES: u8 = 0x9B;

const MAX_DATAGRAM: usize = 64 * 1024;

/// Asks one server for the sources of `hash` over UDP.
///
/// Returns an empty list when the server does not answer before `wait`.
pub async fn query_sources_udp(
    server: impl Into<SocketAddr>,
    hash: [u8; 16],
    size: u64,
    wait: Duration,
) -> std::io::Result<Vec<SourceEntry>> {
    let server = server.into();
    let udp_port = server
        .port()
        .checked_add(SERVER_UDP_PORT_OFFSET)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ED2K server UDP port overflows",
            )
        })?;
    let target = SocketAddr::new(server.ip(), udp_port);
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).await?;
    let mut request = vec![PROTOCOL_EDONKEY];
    if size <= u64::from(u32::MAX) {
        request.push(OP_GLOBGETSOURCES2);
        request.extend_from_slice(&hash);
        request.extend_from_slice(&(size as u32).to_le_bytes());
    } else {
        request.push(OP_GLOBGETSOURCES);
        request.extend_from_slice(&hash);
    }
    socket.send_to(&request, target).await?;

    let mut sources = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut buffer = vec![0_u8; MAX_DATAGRAM];
        let (length, from) = match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok(received)) => received,
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        };
        if from.ip() != target.ip() {
            continue;
        }
        let datagram = &buffer[..length];
        if datagram.len() < 2
            || datagram[0] != PROTOCOL_EDONKEY
            || datagram[1] != OP_GLOBFOUNDSOURCES
        {
            continue;
        }
        let found = parse_found_sources_payload(&datagram[2..], &hash);
        if !found.is_empty() {
            sources.extend(found);
            break;
        }
    }
    Ok(sources)
}

/// Parses one or more `OP_GLOBFOUNDSOURCES` payloads from a datagram body.
fn parse_found_sources_payload(payload: &[u8], expected: &[u8; 16]) -> Vec<SourceEntry> {
    let mut sources = Vec::new();
    let mut cursor = 0;
    while cursor + 17 <= payload.len() {
        let file_hash: [u8; 16] = payload[cursor..cursor + 16].try_into().expect("16 bytes");
        let count = usize::from(payload[cursor + 16]);
        let needed = 17 + count.saturating_mul(6);
        if cursor + needed > payload.len() {
            break;
        }
        let mut offset = cursor + 17;
        if file_hash == *expected {
            for _ in 0..count {
                let client_id =
                    u32::from_le_bytes(payload[offset..offset + 4].try_into().expect("4 bytes"));
                let port = u16::from_le_bytes(
                    payload[offset + 4..offset + 6].try_into().expect("2 bytes"),
                );
                sources.push(SourceEntry { client_id, port });
                offset += 6;
            }
        }
        cursor += needed;
        // A datagram may chain several framed packets.
        if cursor + 2 <= payload.len()
            && payload[cursor] == PROTOCOL_EDONKEY
            && payload[cursor + 1] == OP_GLOBFOUNDSOURCES
        {
            cursor += 2;
        } else {
            break;
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddrV4;

    use super::*;

    const HASH: [u8; 16] = [0xAB; 16];

    #[tokio::test]
    async fn queries_sources_over_udp() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = listener.local_addr().unwrap().port();
        let server = SocketAddrV4::new(
            std::net::Ipv4Addr::LOCALHOST,
            udp_port - SERVER_UDP_PORT_OFFSET,
        );
        let responder = tokio::spawn(async move {
            let mut buffer = [0_u8; 64];
            let (length, from) = listener.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[0], PROTOCOL_EDONKEY);
            assert_eq!(buffer[1], OP_GLOBGETSOURCES2);
            assert_eq!(&buffer[2..18], &HASH);
            assert_eq!(u32::from_le_bytes(buffer[18..22].try_into().unwrap()), 1234);
            let _ = length;
            let mut response = vec![PROTOCOL_EDONKEY, OP_GLOBFOUNDSOURCES];
            response.extend_from_slice(&HASH);
            response.push(1);
            response.extend_from_slice(&[10, 0, 0, 1]);
            response.extend_from_slice(&4662_u16.to_le_bytes());
            listener.send_to(&response, from).await.unwrap();
        });

        let sources = query_sources_udp(server, HASH, 1234, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            sources,
            vec![SourceEntry {
                client_id: 0x0100_000A,
                port: 4662,
            }]
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn queries_sources_over_ipv6_udp() {
        let Ok(listener) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let udp_port = listener.local_addr().unwrap().port();
        let server = SocketAddr::from((
            std::net::Ipv6Addr::LOCALHOST,
            udp_port - SERVER_UDP_PORT_OFFSET,
        ));
        let responder = tokio::spawn(async move {
            let mut buffer = [0_u8; 64];
            let (_, from) = listener.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[0], PROTOCOL_EDONKEY);
            assert_eq!(buffer[1], OP_GLOBGETSOURCES2);
            assert_eq!(&buffer[2..18], &HASH);
            let mut response = vec![PROTOCOL_EDONKEY, OP_GLOBFOUNDSOURCES];
            response.extend_from_slice(&HASH);
            response.push(1);
            response.extend_from_slice(&[10, 0, 0, 1]);
            response.extend_from_slice(&4662_u16.to_le_bytes());
            listener.send_to(&response, from).await.unwrap();
        });

        let sources = query_sources_udp(server, HASH, 1234, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(sources.len(), 1);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn times_out_without_a_reply() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = listener.local_addr().unwrap().port();
        let server = SocketAddrV4::new(
            std::net::Ipv4Addr::LOCALHOST,
            udp_port - SERVER_UDP_PORT_OFFSET,
        );
        let sources = query_sources_udp(server, HASH, 1, Duration::from_millis(100))
            .await
            .unwrap();
        assert!(sources.is_empty());
    }

    #[test]
    fn parses_chained_source_payloads() {
        let mut payload = Vec::from(HASH);
        payload.push(1);
        payload.extend_from_slice(&[1, 2, 3, 4]);
        payload.extend_from_slice(&4662_u16.to_le_bytes());
        payload.extend_from_slice(&[0xE3, 0x9B]);
        payload.extend_from_slice(&HASH);
        payload.push(1);
        payload.extend_from_slice(&[5, 6, 7, 8]);
        payload.extend_from_slice(&5000_u16.to_le_bytes());

        let sources = parse_found_sources_payload(&payload, &HASH);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].port, 4662);
        assert_eq!(sources[1].port, 5000);
    }
}
