//! Raw TCP connection helpers for protocols that do not use the HTTP client.
//!
//! Supports direct connections, HTTP CONNECT proxies and SOCKS5 proxies with
//! optional username/password authentication. HTTPS proxies and SOCKS4 are not
//! supported for raw TCP.

use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::{Error, Result};

const CONNECT_RESPONSE_LIMIT: usize = 16 * 1024;

/// Connects to `host:port`, optionally through `proxy`.
///
/// `no_proxy` entries may be `*`, a host, a `.suffix`, or `host:port`.
pub async fn connect_tcp(
    host: &str,
    port: u16,
    proxy: Option<&Url>,
    no_proxy: &[String],
    connect_timeout: Duration,
) -> Result<TcpStream> {
    let Some(proxy) = proxy.filter(|_| !proxy_bypassed(host, port, no_proxy)) else {
        return timeout(connect_timeout, TcpStream::connect((host, port)))
            .await
            .map_err(|_| Error::Backend(format!("timed out connecting to {host}:{port}")))?
            .map_err(Error::Io);
    };
    timeout(connect_timeout, connect_via_proxy(host, port, proxy))
        .await
        .map_err(|_| Error::Backend(format!("timed out connecting to {host}:{port} via proxy")))?
}

/// Whether `host:port` matches a `no_proxy` entry.
pub fn proxy_bypassed(host: &str, port: u16, no_proxy: &[String]) -> bool {
    let host = host.trim_matches(['[', ']']);
    no_proxy.iter().any(|entry| {
        let entry = entry.trim();
        if entry.is_empty() {
            return false;
        }
        if entry == "*" {
            return true;
        }
        if let Some((entry_host, entry_port)) = entry.rsplit_once(':')
            && entry_port.parse::<u16>() == Ok(port)
            && host_matches(host, entry_host)
        {
            return true;
        }
        host_matches(host, entry)
    })
}

fn host_matches(host: &str, pattern: &str) -> bool {
    let pattern = pattern.trim_start_matches('.').to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

async fn connect_via_proxy(host: &str, port: u16, proxy: &Url) -> Result<TcpStream> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| Error::Config(format!("proxy URL has no host: {proxy}")))?;
    let proxy_port = proxy.port_or_known_default().ok_or_else(|| {
        Error::Config(format!(
            "proxy URL has no port and no known default: {proxy}"
        ))
    })?;
    if !matches!(proxy.scheme(), "http" | "socks5" | "socks5h") {
        return Err(Error::Config(format!(
            "raw TCP proxy supports http:// and socks5://, got {}://",
            proxy.scheme()
        )));
    }
    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(Error::Io)?;
    match proxy.scheme() {
        "http" => {
            http_connect(&mut stream, host, port, proxy).await?;
        }
        _ => {
            socks5_connect(&mut stream, host, port, proxy).await?;
        }
    }
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn http_connect(stream: &mut TcpStream, host: &str, port: u16, proxy: &Url) -> Result<()> {
    let target = format!("{host}:{port}");
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !proxy.username().is_empty() {
        let credentials = format!(
            "{}:{}",
            proxy.username(),
            proxy.password().unwrap_or_default()
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(Error::Io)?;
    stream.flush().await.map_err(Error::Io)?;

    // Read exactly one byte at a time: a chunked read can consume the first
    // bytes the tunneled server sends (for example an FTP greeting) if the
    // proxy coalesces them with the CONNECT response, and those bytes would
    // be lost. CONNECT responses are small, so the extra syscalls are cheap.
    let mut response = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        let read = stream.read(&mut byte).await.map_err(Error::Io)?;
        if read == 0 {
            return Err(Error::Backend(
                "proxy closed the connection during CONNECT".to_string(),
            ));
        }
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            break;
        }
        if response.len() > CONNECT_RESPONSE_LIMIT {
            return Err(Error::Backend(
                "proxy CONNECT response is too large".to_string(),
            ));
        }
    }
    let response = String::from_utf8_lossy(&response);
    let status = response.lines().next().unwrap_or_default();
    if !status.contains(" 200 ") {
        return Err(Error::Backend(format!("proxy CONNECT failed: {status}")));
    }
    Ok(())
}

async fn socks5_connect(stream: &mut TcpStream, host: &str, port: u16, proxy: &Url) -> Result<()> {
    let username = proxy.username();
    let password = proxy.password().unwrap_or_default();
    let use_auth = !username.is_empty();

    if use_auth {
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(Error::Io)?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(Error::Io)?;
    }
    let mut choice = [0_u8; 2];
    stream.read_exact(&mut choice).await.map_err(Error::Io)?;
    if choice[0] != 0x05 {
        return Err(Error::Backend(
            "SOCKS proxy returned a bad version".to_string(),
        ));
    }
    match choice[1] {
        0x00 => {}
        0x02 if use_auth => socks5_authenticate(stream, username, password).await?,
        0xff => {
            return Err(Error::Backend(
                "SOCKS proxy rejected all authentication methods".to_string(),
            ));
        }
        method => {
            return Err(Error::Backend(format!(
                "SOCKS proxy selected unsupported method {method:#04x}"
            )));
        }
    }

    let mut request = vec![0x05, 0x01, 0x00];
    if let Ok(address) = host.parse::<std::net::Ipv4Addr>() {
        request.push(0x01);
        request.extend_from_slice(&address.octets());
    } else if host.len() <= 255 {
        request.push(0x03);
        request.push(host.len() as u8);
        request.extend_from_slice(host.as_bytes());
    } else {
        return Err(Error::Config(
            "SOCKS target hostname is too long".to_string(),
        ));
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.map_err(Error::Io)?;

    let mut reply = [0_u8; 4];
    stream.read_exact(&mut reply).await.map_err(Error::Io)?;
    if reply[0] != 0x05 {
        return Err(Error::Backend(
            "SOCKS proxy returned a bad version".to_string(),
        ));
    }
    if reply[1] != 0x00 {
        return Err(Error::Backend(format!(
            "SOCKS proxy CONNECT failed with code {:#04x}",
            reply[1]
        )));
    }
    let address_len = match reply[3] {
        0x01 => 4,
        0x03 => {
            let mut length = [0_u8; 1];
            stream.read_exact(&mut length).await.map_err(Error::Io)?;
            usize::from(length[0])
        }
        0x04 => 16,
        other => {
            return Err(Error::Backend(format!(
                "SOCKS proxy used unsupported address type {other:#04x}"
            )));
        }
    };
    let mut discard = vec![0_u8; address_len + 2];
    stream.read_exact(&mut discard).await.map_err(Error::Io)?;
    Ok(())
}

async fn socks5_authenticate(stream: &mut TcpStream, username: &str, password: &str) -> Result<()> {
    let username = username.as_bytes();
    let password = password.as_bytes();
    if username.len() > 255 || password.len() > 255 {
        return Err(Error::Config(
            "SOCKS username or password is too long".to_string(),
        ));
    }
    let mut request = vec![0x01, username.len() as u8];
    request.extend_from_slice(username);
    request.push(password.len() as u8);
    request.extend_from_slice(password);
    stream.write_all(&request).await.map_err(Error::Io)?;
    let mut reply = [0_u8; 2];
    stream.read_exact(&mut reply).await.map_err(Error::Io)?;
    if reply[1] != 0x00 {
        return Err(Error::Backend(
            "SOCKS proxy rejected the username/password".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    async fn echo_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 64];
            let read = stream.read(&mut buffer).await.unwrap();
            stream.write_all(&buffer[..read]).await.unwrap();
            stream.flush().await.unwrap();
        });
        (address, handle)
    }

    async fn http_proxy(expect_auth: bool) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = stream.read(&mut chunk).await.unwrap();
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            if expect_auth {
                assert!(request.contains("Proxy-Authorization: Basic "), "{request}");
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let read = stream.read(&mut chunk).await.unwrap();
            stream.write_all(&chunk[..read]).await.unwrap();
        });
        (address, handle)
    }

    async fn socks_proxy(expect_auth: bool) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0_u8; 2];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header[0], 0x05);
            let mut methods = vec![0_u8; header[1] as usize];
            stream.read_exact(&mut methods).await.unwrap();
            if methods.contains(&0x02) {
                stream.write_all(&[0x05, 0x02]).await.unwrap();
                let mut header = [0_u8; 2];
                stream.read_exact(&mut header).await.unwrap();
                let mut username = vec![0_u8; header[1] as usize];
                stream.read_exact(&mut username).await.unwrap();
                let mut length = [0_u8; 1];
                stream.read_exact(&mut length).await.unwrap();
                let mut password = vec![0_u8; length[0] as usize];
                stream.read_exact(&mut password).await.unwrap();
                if expect_auth {
                    assert_eq!(&username[..], b"user");
                    assert_eq!(&password[..], b"pass");
                }
                stream.write_all(&[0x01, 0x00]).await.unwrap();
            } else {
                stream.write_all(&[0x05, 0x00]).await.unwrap();
            }
            let mut header = [0_u8; 4];
            stream.read_exact(&mut header).await.unwrap();
            match header[3] {
                0x01 => {
                    let mut address = [0_u8; 4];
                    stream.read_exact(&mut address).await.unwrap();
                }
                0x03 => {
                    let mut length = [0_u8; 1];
                    stream.read_exact(&mut length).await.unwrap();
                    let mut host = vec![0_u8; length[0] as usize];
                    stream.read_exact(&mut host).await.unwrap();
                }
                other => panic!("unexpected address type {other}"),
            }
            let mut port = [0_u8; 2];
            stream.read_exact(&mut port).await.unwrap();
            stream
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut buffer = [0_u8; 64];
            let read = stream.read(&mut buffer).await.unwrap();
            stream.write_all(&buffer[..read]).await.unwrap();
        });
        (address, handle)
    }

    async fn round_trip(proxy: Option<&Url>, no_proxy: &[String]) -> std::net::SocketAddr {
        let (target, target_handle) = echo_server().await;
        let mut stream = connect_tcp(
            &target.ip().to_string(),
            target.port(),
            proxy,
            no_proxy,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        target_handle.await.unwrap();
        target
    }

    #[tokio::test]
    async fn connects_directly_when_no_proxy_is_configured() {
        round_trip(None, &[]).await;
    }

    #[tokio::test]
    async fn connects_through_an_http_proxy() {
        let (target, _target_handle) = echo_server().await;
        let (proxy, proxy_handle) = http_proxy(false).await;
        let proxy_url = Url::parse(&format!("http://{}", proxy)).unwrap();
        let mut stream = connect_tcp(
            &target.ip().to_string(),
            target.port(),
            Some(&proxy_url),
            &[],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        proxy_handle.await.unwrap();
    }

    #[tokio::test]
    async fn preserves_bytes_after_the_proxy_connect_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 256];
            loop {
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            // A proxy may coalesce the CONNECT response with the first bytes
            // the tunneled server sends, so the CONNECT reader must not consume
            // anything past the response header.
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n220 ready\r\n")
                .await
                .unwrap();
            let read = stream.read(&mut chunk).await.unwrap();
            stream.write_all(&chunk[..read]).await.unwrap();
        });
        let proxy = Url::parse(&format!("http://{address}")).unwrap();
        let mut stream = connect_tcp("127.0.0.1", 21, Some(&proxy), &[], Duration::from_secs(2))
            .await
            .unwrap();
        let mut banner = [0_u8; 11];
        tokio::time::timeout(Duration::from_millis(500), stream.read_exact(&mut banner))
            .await
            .expect("the tunneled greeting must survive the proxy CONNECT response")
            .unwrap();
        assert_eq!(&banner, b"220 ready\r\n");
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn sends_http_proxy_credentials() {
        let (target, _target_handle) = echo_server().await;
        let (proxy, proxy_handle) = http_proxy(true).await;
        let proxy_url = Url::parse(&format!("http://user:pass@{}", proxy)).unwrap();
        let mut stream = connect_tcp(
            &target.ip().to_string(),
            target.port(),
            Some(&proxy_url),
            &[],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        proxy_handle.await.unwrap();
    }

    #[tokio::test]
    async fn connects_through_a_socks5_proxy_with_credentials() {
        let (target, _target_handle) = echo_server().await;
        let (proxy, proxy_handle) = socks_proxy(true).await;
        let proxy_url = Url::parse(&format!("socks5://user:pass@{}", proxy)).unwrap();
        let mut stream = connect_tcp(
            &target.ip().to_string(),
            target.port(),
            Some(&proxy_url),
            &[],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        proxy_handle.await.unwrap();
    }

    #[tokio::test]
    async fn bypasses_the_proxy_for_no_proxy_hosts() {
        let (target, target_handle) = echo_server().await;
        let proxy = Url::parse("http://127.0.0.1:1").unwrap();
        let mut stream = connect_tcp(
            &target.ip().to_string(),
            target.port(),
            Some(&proxy),
            &["127.0.0.1".to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        target_handle.await.unwrap();
    }

    #[test]
    fn matches_no_proxy_entries() {
        assert!(proxy_bypassed("example.com", 80, &["example.com".into()]));
        assert!(proxy_bypassed(
            "a.example.com",
            80,
            &[".example.com".into()]
        ));
        assert!(proxy_bypassed(
            "a.example.com",
            8080,
            &["a.example.com:8080".into()]
        ));
        assert!(!proxy_bypassed(
            "a.example.com",
            80,
            &["a.example.com:8080".into()]
        ));
        assert!(proxy_bypassed("anything", 1, &["*".into()]));
        assert!(!proxy_bypassed("example.com", 80, &["ample.com".into()]));
    }

    #[tokio::test]
    async fn rejects_unsupported_proxy_schemes() {
        let proxy = Url::parse("https://127.0.0.1:1").unwrap();
        let error = connect_tcp("127.0.0.1", 80, Some(&proxy), &[], Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("supports http:// and socks5://"));
    }

    #[tokio::test]
    async fn times_out_unreachable_proxies() {
        let proxy = Url::parse("http://10.255.255.1:9").unwrap();
        let error = connect_tcp(
            "127.0.0.1",
            80,
            Some(&proxy),
            &[],
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn http_proxy_failure_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 1024];
            let _ = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = Url::parse(&format!("http://{}", address)).unwrap();
        let error = connect_tcp("127.0.0.1", 80, Some(&proxy), &[], Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("403"));
        handle.await.unwrap();
    }
}
