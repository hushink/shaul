//! Deterministic passive-mode FTP fixture.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::content::pattern_range;

/// One file served by [`FtpServer`].
#[derive(Clone, Debug)]
pub struct FtpFile {
    /// Absolute path, for example `/pub/file.bin`.
    pub path: String,
    /// File size in bytes.
    pub len: u64,
    /// Seed for the deterministic content pattern.
    pub seed: u8,
}

impl FtpFile {
    /// Serves `len` deterministic bytes at `path`.
    pub fn new(path: impl Into<String>, len: u64) -> Self {
        Self {
            path: path.into(),
            len,
            seed: 0,
        }
    }

    /// Selects the content seed.
    #[must_use]
    pub fn seed(mut self, seed: u8) -> Self {
        self.seed = seed;
        self
    }
}

/// A small anonymous (or password-protected) FTP server for integration tests.
///
/// Supports the commands the FTP backend uses in passive mode: USER, PASS,
/// FEAT, SYST, TYPE, PWD, SIZE, MDTM, REST, PASV/EPSV, RETR, ABOR, NOOP and
/// QUIT. Directory listings are not implemented.
pub struct FtpServer {
    address: SocketAddr,
    shutdown: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl FtpServer {
    /// Starts an anonymous server for `files`.
    pub async fn start(files: Vec<FtpFile>) -> std::io::Result<Self> {
        Self::start_with(files, None).await
    }

    /// Starts a server that requires `credentials` when set.
    pub async fn start_with(
        files: Vec<FtpFile>,
        credentials: Option<(String, String)>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let files: Arc<BTreeMap<String, FtpFile>> = Arc::new(
            files
                .into_iter()
                .map(|file| (normalize(&file.path), file))
                .collect(),
        );
        let credentials = Arc::new(credentials);
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let handle = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = token.cancelled() => break,
                    result = listener.accept() => result,
                };
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let files = Arc::clone(&files);
                let credentials = Arc::clone(&credentials);
                tokio::spawn(async move {
                    serve(stream, files, credentials).await;
                });
            }
        });
        Ok(Self {
            address,
            shutdown,
            handle: Some(handle),
        })
    }

    /// Bound loopback address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// `ftp://` URL for `path`.
    pub fn url(&self, path: &str) -> String {
        format!("ftp://{}/{}", self.address, path.trim_start_matches('/'))
    }

    /// Stops accepting connections.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for FtpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn normalize(path: &str) -> String {
    format!("/{}", path.trim_start_matches('/'))
}

async fn serve(
    stream: TcpStream,
    files: Arc<BTreeMap<String, FtpFile>>,
    credentials: Arc<Option<(String, String)>>,
) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    if write
        .write_all(b"220 shaul FTP fixture ready\r\n")
        .await
        .is_err()
    {
        return;
    }
    let mut passive: Option<TcpListener> = None;
    let mut restart = 0_u64;
    let mut user = String::new();
    let mut authenticated = credentials.is_none();

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = line.trim_end_matches(['\r', '\n']);
        let (command, argument) = line.split_once(' ').unwrap_or((line, ""));
        let command = command.to_ascii_uppercase();
        let response = match command.as_str() {
            "USER" => {
                user = argument.to_string();
                "331 password required\r\n".to_string()
            }
            "PASS" => match credentials.as_ref() {
                Some((required_user, required_password))
                    if &user != required_user || argument != required_password =>
                {
                    "530 login incorrect\r\n".to_string()
                }
                _ => {
                    authenticated = true;
                    "230 logged in\r\n".to_string()
                }
            },
            "SYST" => "215 UNIX Type: L8\r\n".to_string(),
            "FEAT" => {
                "211-Features:\r\n SIZE\r\n MDTM\r\n REST STREAM\r\n EPSV\r\n PASV\r\n211 End\r\n"
                    .to_string()
            }
            "TYPE" | "OPTS" => "200 ok\r\n".to_string(),
            "PWD" => "257 \"/\"\r\n".to_string(),
            "SIZE" => match files.get(&normalize(argument)) {
                Some(file) => format!("213 {}\r\n", file.len),
                None => "550 not found\r\n".to_string(),
            },
            "MDTM" => "213 20260101000000\r\n".to_string(),
            "REST" => {
                restart = argument.trim().parse().unwrap_or(0);
                format!("350 restart at {restart}\r\n")
            }
            "EPSV" | "PASV" => match TcpListener::bind(("127.0.0.1", 0)).await {
                Ok(listener) => {
                    let port = listener
                        .local_addr()
                        .map(|address| address.port())
                        .unwrap_or(0);
                    passive = Some(listener);
                    if command == "EPSV" {
                        format!("229 Entering Extended Passive Mode (|||{port}|)\r\n")
                    } else {
                        format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                    }
                }
                Err(_) => "425 cannot open data connection\r\n".to_string(),
            },
            "RETR" => {
                if !authenticated {
                    "530 login required\r\n".to_string()
                } else if let Some(file) = files.get(&normalize(argument)).cloned() {
                    if write
                        .write_all(b"150 opening data connection\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    send_file(&mut passive, &file, restart).await;
                    restart = 0;
                    "226 transfer complete\r\n".to_string()
                } else {
                    "550 not found\r\n".to_string()
                }
            }
            "ABOR" => "226 aborted\r\n".to_string(),
            "NOOP" => "200 ok\r\n".to_string(),
            "QUIT" => {
                let _ = write.write_all(b"221 goodbye\r\n").await;
                return;
            }
            _ => "502 command not implemented\r\n".to_string(),
        };
        if write.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn send_file(passive: &mut Option<TcpListener>, file: &FtpFile, start: u64) {
    let Some(listener) = passive.take() else {
        return;
    };
    let Ok(Ok((mut socket, _))) =
        tokio::time::timeout(Duration::from_secs(10), listener.accept()).await
    else {
        return;
    };
    let mut offset = start.min(file.len);
    while offset < file.len {
        let len = (file.len - offset).min(64 * 1024);
        let bytes = pattern_range(offset, len, file.seed);
        if socket.write_all(&bytes).await.is_err() {
            break;
        }
        offset += len;
    }
    let _ = socket.shutdown().await;
}
