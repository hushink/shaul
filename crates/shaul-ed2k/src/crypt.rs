//! eMule CryptLayer obfuscation for peer TCP connections.
//!
//! The client-to-client handshake follows eMule's basic obfuscation protocol:
//! the dialer sends a random marker byte and a four-byte random key part in the
//! clear, then both sides derive two RC4 keys from MD5(target user hash ||
//! magic || random). The first 1024 RC4 bytes are discarded. Everything after
//! the clear five-byte prefix, including the rest of the handshake and all ED2K
//! packets, is encrypted.
//!
//! Server connections use the 768-bit Diffie-Hellman helpers in this module
//! when `server_obfuscation` is enabled and the server advertises an
//! obfuscation port.

use md5::{Digest, Md5};
use num_bigint::BigUint;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::wire::{MAX_PACKET_SIZE, Packet, WireError, decode, encode};

/// Value used by both sides to confirm the derived key stream.
pub const MAGIC_SYNC: u32 = 0x835E_6FC4;

/// Magic byte mixed into the requester's send key and the answerer's receive
/// key.
const MAGIC_REQUESTER: u8 = 34;
/// Magic byte mixed into the answerer's send key and the requester's receive
/// key.
const MAGIC_SERVER: u8 = 203;

/// The only encryption method defined by the basic handshake.
const METHOD_OBFUSCATION: u8 = 0;

/// Number of initial RC4 keystream bytes discarded by eMule.
const DISCARD_BYTES: usize = 1024;

/// Maximum random padding accepted from or sent to a peer.
const MAX_PADDING: usize = 256;

/// Fixed 768-bit prime used by eMule server connection obfuscation.
const DH768_P: [u8; 96] = [
    0xF2, 0xBF, 0x52, 0xC5, 0x5F, 0x58, 0x7A, 0xDD, 0x53, 0x71, 0xA9, 0x36, 0xE8, 0x86, 0xEB, 0x3C,
    0x62, 0x17, 0xA3, 0x3E, 0xC3, 0x4C, 0xB4, 0x0D, 0xC7, 0x3A, 0x41, 0xA6, 0x43, 0xAF, 0xFC, 0xE7,
    0x21, 0xFC, 0x28, 0x63, 0x66, 0x53, 0x5B, 0xDB, 0xCE, 0x25, 0x9F, 0x22, 0x86, 0xDA, 0x4A, 0x91,
    0xB2, 0x07, 0xCB, 0xAA, 0x52, 0x55, 0xD4, 0xF6, 0x1C, 0xCE, 0xAE, 0xD4, 0x5A, 0xD5, 0xE0, 0x74,
    0x7D, 0xF7, 0x78, 0x18, 0x28, 0x10, 0x5F, 0x34, 0x0F, 0x76, 0x23, 0x87, 0xF8, 0x8B, 0x28, 0x91,
    0x42, 0xFB, 0x42, 0x68, 0x8F, 0x05, 0x15, 0x0F, 0x54, 0x8B, 0x5F, 0x43, 0x6A, 0xF7, 0x0D, 0xF3,
];

fn dh_prime() -> BigUint {
    BigUint::from_bytes_be(&DH768_P)
}

fn encode_dh(value: &BigUint) -> [u8; 96] {
    let bytes = value.to_bytes_be();
    assert!(bytes.len() <= 96, "DH value exceeds the 768-bit prime");
    let mut output = [0_u8; 96];
    output[96 - bytes.len()..].copy_from_slice(&bytes);
    output
}

/// Computes `g^private mod p` for the fixed eMule server DH group.
pub(crate) fn dh_public_key(private: &BigUint) -> [u8; 96] {
    encode_dh(&BigUint::from(2_u8).modpow(private, &dh_prime()))
}

/// Computes the shared secret `public^private mod p` as 96 big-endian bytes.
pub(crate) fn dh_shared_key(public: &[u8; 96], private: &BigUint) -> [u8; 96] {
    encode_dh(&BigUint::from_bytes_be(public).modpow(private, &dh_prime()))
}

/// Derives the client's (send, receive) RC4 keys from the DH shared secret.
pub(crate) fn server_connection_keys(shared: &[u8; 96]) -> ([u8; 16], [u8; 16]) {
    let mut key_data = [0_u8; 97];
    key_data[..96].copy_from_slice(shared);
    key_data[96] = MAGIC_REQUESTER;
    let send: [u8; 16] = Md5::digest(key_data).into();
    key_data[96] = MAGIC_SERVER;
    let receive: [u8; 16] = Md5::digest(key_data).into();
    (send, receive)
}

fn random_dh_private() -> BigUint {
    let mut bytes = random_array::<16>();
    if bytes.iter().all(|byte| *byte == 0) {
        bytes[15] = 2;
    }
    BigUint::from_bytes_be(&bytes)
}

/// Standard RC4 with eMule's initial keystream discard.
pub struct Rc4 {
    state: [u8; 256],
    x: u8,
    y: u8,
}

impl Rc4 {
    /// Creates a cipher from `key`, discarding the first `discard` bytes.
    pub fn new(key: &[u8], discard: usize) -> Self {
        assert!(!key.is_empty(), "RC4 key must not be empty");
        let mut state = [0_u8; 256];
        for (index, value) in state.iter_mut().enumerate() {
            *value = index as u8;
        }
        let mut j = 0_u8;
        for i in 0..256 {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, j as usize);
        }
        let mut cipher = Self { state, x: 0, y: 0 };
        if discard > 0 {
            let mut sink = vec![0_u8; discard];
            cipher.apply(&mut sink);
        }
        cipher
    }

    /// XORs `data` with the next keystream bytes, in place.
    pub fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            self.x = self.x.wrapping_add(1);
            self.y = self.y.wrapping_add(self.state[self.x as usize]);
            self.state.swap(self.x as usize, self.y as usize);
            let index = self.state[self.x as usize].wrapping_add(self.state[self.y as usize]);
            *byte ^= self.state[index as usize];
        }
    }
}

/// An ED2K peer TCP stream that may carry the CryptLayer obfuscation.
pub struct CryptStream {
    stream: TcpStream,
    send: Option<Rc4>,
    receive: Option<Rc4>,
}

impl CryptStream {
    /// Wraps a plain TCP stream; no encryption is active yet.
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            send: None,
            receive: None,
        }
    }

    /// Whether the stream is currently obfuscated.
    pub fn is_encrypted(&self) -> bool {
        self.send.is_some()
    }

    /// Performs the dialer side of the client-to-client obfuscation handshake.
    ///
    /// `target_user_hash` is the user hash of the peer being dialled; eMule
    /// learns it through SX2 or an earlier connection. The stream is encrypted
    /// when this returns `Ok(())`.
    pub async fn enable_outgoing(&mut self, target_user_hash: [u8; 16]) -> std::io::Result<()> {
        if self.is_encrypted() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "stream is already obfuscated",
            ));
        }
        let random = random_array::<4>();
        let mut send = Rc4::new(
            &derive_key(&target_user_hash, MAGIC_REQUESTER, &random),
            DISCARD_BYTES,
        );
        let mut receive = Rc4::new(
            &derive_key(&target_user_hash, MAGIC_SERVER, &random),
            DISCARD_BYTES,
        );

        let padding_len = random_padding_length();
        let mut handshake = Vec::with_capacity(5 + 9 + padding_len);
        handshake.push(random_marker());
        handshake.extend_from_slice(&random);
        handshake.extend_from_slice(&MAGIC_SYNC.to_le_bytes());
        handshake.push(METHOD_OBFUSCATION);
        handshake.push(METHOD_OBFUSCATION);
        handshake.push(padding_len as u8);
        handshake.extend_from_slice(&random_array_vec(padding_len));
        send.apply(&mut handshake[5..]);
        self.stream.write_all(&handshake).await?;
        self.stream.flush().await?;

        let mut header = [0_u8; 6];
        self.stream.read_exact(&mut header).await?;
        receive.apply(&mut header);
        if u32::from_le_bytes(header[0..4].try_into().unwrap()) != MAGIC_SYNC {
            return Err(protocol_error("peer sent the wrong handshake magic value"));
        }
        if header[4] != METHOD_OBFUSCATION {
            return Err(protocol_error(
                "peer selected an unsupported encryption method",
            ));
        }
        let mut padding = vec![0_u8; usize::from(header[5])];
        if !padding.is_empty() {
            self.stream.read_exact(&mut padding).await?;
            receive.apply(&mut padding);
        }

        self.send = Some(send);
        self.receive = Some(receive);
        Ok(())
    }

    /// Performs the eMule server-connection DH obfuscation handshake.
    ///
    /// The client sends `g^a mod p` in the clear, reads the server's `g^b`,
    /// derives RC4 keys from the 96-byte shared secret, and answers the
    /// server's plaintext negotiation with an encrypted confirmation. After
    /// this returns, [`Self::read_packet`] and [`Self::write_packet`] are
    /// encrypted in both directions.
    pub async fn enable_server_connection(&mut self) -> std::io::Result<()> {
        if self.is_encrypted() {
            return Err(protocol_error("stream is already obfuscated"));
        }
        let private = random_dh_private();
        let public = dh_public_key(&private);

        let padding_len = usize::from(random_bytes()[0]) % 16;
        let mut hello = Vec::with_capacity(1 + 96 + 1 + padding_len);
        hello.push(random_marker());
        hello.extend_from_slice(&public);
        hello.push(padding_len as u8);
        hello.extend_from_slice(&random_array_vec(padding_len));
        self.stream.write_all(&hello).await?;
        self.stream.flush().await?;

        let mut server_public = [0_u8; 96];
        self.stream.read_exact(&mut server_public).await?;
        let shared = dh_shared_key(&server_public, &private);

        let (send_key, receive_key) = server_connection_keys(&shared);
        let mut send = Rc4::new(&send_key, DISCARD_BYTES);
        let mut receive = Rc4::new(&receive_key, DISCARD_BYTES);

        // Everything after the server's public key is encrypted with the key
        // derived from the shared secret.
        let mut magic = [0_u8; 4];
        self.stream.read_exact(&mut magic).await?;
        receive.apply(&mut magic);
        let magic_value = u32::from_le_bytes(magic);
        if magic_value != MAGIC_SYNC {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "server sent the wrong DH magic value {magic_value:08X} after public key {:02X?}",
                    &server_public[..8]
                ),
            ));
        }
        let mut methods = [0_u8; 3];
        self.stream.read_exact(&mut methods).await?;
        receive.apply(&mut methods);
        let padding_len = usize::from(methods[2]);
        if padding_len > MAX_PADDING {
            return Err(protocol_error("server sent too much handshake padding"));
        }
        let mut padding = vec![0_u8; padding_len];
        if !padding.is_empty() {
            self.stream.read_exact(&mut padding).await?;
            receive.apply(&mut padding);
        }

        let response_len = usize::from(random_bytes()[0]) % 16;
        let mut response = Vec::with_capacity(6 + response_len);
        response.extend_from_slice(&MAGIC_SYNC.to_le_bytes());
        response.push(METHOD_OBFUSCATION);
        response.push(response_len as u8);
        response.extend_from_slice(&random_array_vec(response_len));
        send.apply(&mut response);
        self.stream.write_all(&response).await?;
        self.stream.flush().await?;

        self.send = Some(send);
        self.receive = Some(receive);
        Ok(())
    }

    /// Detects and completes the answerer side of an incoming obfuscation
    /// handshake.
    ///
    /// Returns `false` without consuming data when the first byte is a normal
    /// ED2K protocol marker. Otherwise `own_user_hash` is mixed into the keys
    /// and the stream is encrypted when this returns `Ok(true)`.
    pub async fn accept_obfuscated(&mut self, own_user_hash: [u8; 16]) -> std::io::Result<bool> {
        if self.is_encrypted() {
            return Ok(true);
        }
        let mut first = [0_u8; 1];
        let peeked = self.stream.peek(&mut first).await?;
        if peeked == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed before the protocol marker",
            ));
        }
        if matches!(
            first[0],
            crate::wire::PROTOCOL_EDONKEY
                | crate::wire::PROTOCOL_EMULE
                | crate::wire::PROTOCOL_COMPRESSED
        ) {
            return Ok(false);
        }

        let mut marker = [0_u8; 1];
        self.stream.read_exact(&mut marker).await?;
        let mut random = [0_u8; 4];
        self.stream.read_exact(&mut random).await?;
        let mut receive = Rc4::new(
            &derive_key(&own_user_hash, MAGIC_REQUESTER, &random),
            DISCARD_BYTES,
        );
        let mut send = Rc4::new(
            &derive_key(&own_user_hash, MAGIC_SERVER, &random),
            DISCARD_BYTES,
        );

        let mut sync = [0_u8; 4];
        self.stream.read_exact(&mut sync).await?;
        receive.apply(&mut sync);
        if u32::from_le_bytes(sync) != MAGIC_SYNC {
            return Err(protocol_error("peer sent the wrong handshake magic value"));
        }
        let mut methods = [0_u8; 3];
        self.stream.read_exact(&mut methods).await?;
        receive.apply(&mut methods);
        let padding_len = usize::from(methods[2]);
        if padding_len > MAX_PADDING {
            return Err(protocol_error("peer sent too much handshake padding"));
        }
        let mut padding = vec![0_u8; padding_len];
        if !padding.is_empty() {
            self.stream.read_exact(&mut padding).await?;
            receive.apply(&mut padding);
        }

        let response_len = random_padding_length();
        let mut response = Vec::with_capacity(6 + response_len);
        response.extend_from_slice(&MAGIC_SYNC.to_le_bytes());
        response.push(METHOD_OBFUSCATION);
        response.push(response_len as u8);
        response.extend_from_slice(&random_array_vec(response_len));
        send.apply(&mut response);
        self.stream.write_all(&response).await?;
        self.stream.flush().await?;

        self.send = Some(send);
        self.receive = Some(receive);
        Ok(true)
    }

    /// Reads and decrypts one framed ED2K packet.
    pub async fn read_packet(&mut self) -> Result<Packet, WireError> {
        let mut header = [0_u8; 5];
        self.stream.read_exact(&mut header).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                WireError::TruncatedHeader
            } else {
                WireError::Io(error)
            }
        })?;
        if let Some(cipher) = &mut self.receive {
            cipher.apply(&mut header);
        }
        let size = u32::from_le_bytes(header[1..5].try_into().unwrap());
        if size == 0 {
            return Err(WireError::InvalidSize(0));
        }
        if size > MAX_PACKET_SIZE {
            return Err(WireError::PacketTooLarge(size));
        }
        let mut body = vec![0_u8; size as usize];
        self.stream.read_exact(&mut body).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                WireError::TruncatedPacket
            } else {
                WireError::Io(error)
            }
        })?;
        if let Some(cipher) = &mut self.receive {
            cipher.apply(&mut body);
        }
        let mut frame = Vec::with_capacity(5 + body.len());
        frame.extend_from_slice(&header);
        frame.extend_from_slice(&body);
        decode(&frame)
    }

    /// Encrypts and writes one ED2K packet.
    pub async fn write_packet(&mut self, packet: &Packet) -> Result<(), WireError> {
        let mut encoded = encode(packet)?;
        if let Some(cipher) = &mut self.send {
            cipher.apply(&mut encoded);
        }
        self.stream.write_all(&encoded).await?;
        self.stream.flush().await?;
        Ok(())
    }
}

/// Derives one 16-byte RC4 key following eMule's client-client layout.
pub fn derive_key(user_hash: &[u8; 16], magic: u8, random: &[u8; 4]) -> [u8; 16] {
    let mut hasher = Md5::new();
    hasher.update(user_hash);
    hasher.update([magic]);
    hasher.update(random);
    hasher.finalize().into()
}

fn protocol_error(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn random_bytes() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}

fn random_array<const N: usize>() -> [u8; N] {
    let bytes = random_bytes();
    let mut output = [0_u8; N];
    for (index, value) in output.iter_mut().enumerate() {
        *value = bytes[index % bytes.len()];
    }
    output
}

fn random_array_vec(length: usize) -> Vec<u8> {
    let bytes = random_bytes();
    (0..length)
        .map(|index| bytes[index % bytes.len()])
        .collect()
}

fn random_padding_length() -> usize {
    usize::from(random_bytes()[0]) % (MAX_PADDING + 1)
}

fn random_marker() -> u8 {
    for byte in random_bytes() {
        if !matches!(
            byte,
            crate::wire::PROTOCOL_EDONKEY
                | crate::wire::PROTOCOL_EMULE
                | crate::wire::PROTOCOL_COMPRESSED
        ) {
            return byte;
        }
    }
    // The probability of sixteen protocol markers in a row is negligible.
    0x01
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_the_reference_vector() {
        let mut cipher = Rc4::new(b"Key", 0);
        let mut data = b"Plaintext".to_vec();
        cipher.apply(&mut data);
        assert_eq!(data, hex::decode("BBF316E8D940AF0AD3").unwrap());
    }

    #[test]
    fn rc4_discard_advances_the_same_keystream() {
        let mut discarded = Rc4::new(b"test-key", 1024);
        let mut reference = Rc4::new(b"test-key", 0);
        let mut sink = [0_u8; 1024];
        reference.apply(&mut sink);

        let mut left = b"shaul crypt layer".to_vec();
        let mut right = left.clone();
        discarded.apply(&mut left);
        reference.apply(&mut right);
        assert_eq!(left, right);
    }

    #[test]
    fn derives_requester_and_answerer_keys_in_the_emule_layout() {
        let user_hash = [0x11_u8; 16];
        let random = [0x22, 0x33, 0x44, 0x55];
        let expected = |magic: u8| {
            let mut hasher = Md5::new();
            hasher.update(user_hash);
            hasher.update([magic]);
            hasher.update(random);
            let digest: [u8; 16] = hasher.finalize().into();
            digest
        };
        assert_eq!(
            derive_key(&user_hash, MAGIC_REQUESTER, &random),
            expected(MAGIC_REQUESTER)
        );
        assert_eq!(
            derive_key(&user_hash, MAGIC_SERVER, &random),
            expected(MAGIC_SERVER)
        );
        assert_eq!(MAGIC_REQUESTER, 34);
        assert_eq!(MAGIC_SERVER, 203);
    }

    #[test]
    fn protocol_markers_are_never_selected() {
        for _ in 0..256 {
            assert!(!matches!(
                random_marker(),
                crate::wire::PROTOCOL_EDONKEY
                    | crate::wire::PROTOCOL_EMULE
                    | crate::wire::PROTOCOL_COMPRESSED
            ));
        }
    }

    #[tokio::test]
    async fn performs_the_server_connection_dh_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();

            let mut marker = [0_u8; 1];
            stream.read_exact(&mut marker).await.unwrap();
            let mut client_public = [0_u8; 96];
            stream.read_exact(&mut client_public).await.unwrap();
            let mut padding_len = [0_u8; 1];
            stream.read_exact(&mut padding_len).await.unwrap();
            let mut padding = vec![0_u8; usize::from(padding_len[0])];
            stream.read_exact(&mut padding).await.unwrap();

            let private = num_bigint::BigUint::from(0x1234_5678_9abc_def0_u64);
            let public = dh_public_key(&private);
            stream.write_all(&public).await.unwrap();
            let shared = dh_shared_key(&client_public, &private);
            let (client_send, client_receive) = server_connection_keys(&shared);
            let mut receive = Rc4::new(&client_send, DISCARD_BYTES);
            let mut server_send = Rc4::new(&client_receive, DISCARD_BYTES);

            let mut negotiation = Vec::new();
            negotiation.extend_from_slice(&MAGIC_SYNC.to_le_bytes());
            negotiation.push(METHOD_OBFUSCATION);
            negotiation.push(METHOD_OBFUSCATION);
            negotiation.push(0);
            server_send.apply(&mut negotiation);
            stream.write_all(&negotiation).await.unwrap();
            stream.flush().await.unwrap();

            let mut response = [0_u8; 6];
            stream.read_exact(&mut response).await.unwrap();
            receive.apply(&mut response);
            assert_eq!(
                u32::from_le_bytes(response[0..4].try_into().unwrap()),
                MAGIC_SYNC
            );
            assert_eq!(response[4], METHOD_OBFUSCATION);
            let mut response_padding = vec![0_u8; usize::from(response[5])];
            stream.read_exact(&mut response_padding).await.unwrap();
            receive.apply(&mut response_padding);

            let mut header = [0_u8; 5];
            stream.read_exact(&mut header).await.unwrap();
            receive.apply(&mut header);
            assert_eq!(header[0], crate::wire::PROTOCOL_EDONKEY);
            let size = u32::from_le_bytes(header[1..5].try_into().unwrap()) as usize;
            let mut body = vec![0_u8; size];
            stream.read_exact(&mut body).await.unwrap();
            receive.apply(&mut body);
            assert_eq!(body[0], 0x01);
            assert_eq!(&body[1..], b"hello");
        });

        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut crypt = CryptStream::new(stream);
        crypt.enable_server_connection().await.unwrap();
        assert!(crypt.is_encrypted());
        crypt
            .write_packet(&Packet::new(
                crate::wire::PROTOCOL_EDONKEY,
                0x01,
                b"hello".to_vec(),
            ))
            .await
            .unwrap();
        server.await.unwrap();
    }
}
