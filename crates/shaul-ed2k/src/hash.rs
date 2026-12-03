//! ED2K hashing (the eMule "Red" variant) and AICH Base32 decoding.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::str::FromStr;

use md4::{Digest, Md4};
use thiserror::Error;

/// Size in bytes of one ED2K part, the unit covered by one MD4 part hash.
pub const PART_SIZE: u64 = 9_728_000;

/// Size in bytes of one ED2K block, the unit covered by one AICH SHA-1 hash.
pub const BLOCK_SIZE: u64 = 184_320;

/// Number of blocks in a full part (52 full blocks plus one short block).
pub const BLOCKS_PER_PART: u64 = 53;

/// Size in bytes of the last, short block of a full part.
pub const LAST_BLOCK_SIZE: u64 = 143_360;

const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Errors produced while parsing or computing ED2K and AICH hashes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HashError {
    /// The ED2K hash was not exactly 32 hexadecimal characters.
    #[error("invalid ED2K hash: expected 32 hexadecimal characters")]
    InvalidEd2kHash,
    /// The decoded AICH hash was not 20 bytes long.
    #[error("invalid AICH hash: expected 20 bytes, got {0}")]
    InvalidAichLength(usize),
    /// The AICH hash was not exactly 40 hexadecimal characters.
    #[error("invalid AICH hash: expected 40 hexadecimal characters")]
    InvalidAichHex,
    /// The Base32 text was malformed.
    #[error("invalid Base32: {0}")]
    InvalidBase32(String),
}

/// A 16-byte ED2K file or part hash (MD4).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ed2kHash([u8; 16]);

impl Ed2kHash {
    /// Parses a 32-character hexadecimal ED2K hash.
    pub fn from_hex(raw: &str) -> Result<Self, HashError> {
        if raw.len() != 32 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(HashError::InvalidEd2kHash);
        }
        let bytes = hex::decode(raw).map_err(|_| HashError::InvalidEd2kHash)?;
        let bytes: [u8; 16] = bytes.try_into().map_err(|_| HashError::InvalidEd2kHash)?;
        Ok(Self(bytes))
    }

    /// Wraps raw digest bytes.
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw digest bytes.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Returns the lowercase hexadecimal representation.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// The MD4 digest of an empty input, used for the extra part eMule adds
    /// when a file size is an exact multiple of [`PART_SIZE`].
    pub(crate) fn md4_empty() -> Self {
        md4_bytes(b"")
    }
}

impl fmt::Display for Ed2kHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Ed2kHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Ed2kHash({})", self.to_hex())
    }
}

impl FromStr for Ed2kHash {
    type Err = HashError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::from_hex(raw)
    }
}

/// A 20-byte AICH root hash (SHA-1), carried in `ed2k://` links as Base32.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AichHash([u8; 20]);

impl AichHash {
    /// Parses the 32-character, unpadded Base32 AICH root of a file link.
    pub fn from_base32(raw: &str) -> Result<Self, HashError> {
        let bytes = decode_base32(raw)?;
        let length = bytes.len();
        let bytes: [u8; 20] = bytes
            .try_into()
            .map_err(|_| HashError::InvalidAichLength(length))?;
        Ok(Self(bytes))
    }

    /// Parses a 40-character hexadecimal AICH hash, as stored in resource
    /// metadata.
    pub fn from_hex(raw: &str) -> Result<Self, HashError> {
        if raw.len() != 40 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(HashError::InvalidAichHex);
        }
        let bytes = hex::decode(raw).map_err(|_| HashError::InvalidAichHex)?;
        let bytes: [u8; 20] = bytes.try_into().map_err(|_| HashError::InvalidAichHex)?;
        Ok(Self(bytes))
    }

    /// Wraps raw digest bytes.
    pub fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw digest bytes.
    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// Returns the lowercase hexadecimal representation.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for AichHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "AichHash({})", self.to_hex())
    }
}

/// Largest ED2K file size representable by the protocol's 16-bit part count.
///
/// A file exactly [`PART_SIZE`] bytes larger would need 65,536 part hashes,
/// which do not fit the wire format.
pub const MAX_FILE_SIZE: u64 = PART_SIZE * u16::MAX as u64 - 1;

/// Number of MD4 part hashes eMule computes for a file of `size` bytes.
///
/// This is the "Red" variant: a non-empty file whose size is an exact
/// multiple of [`PART_SIZE`] gets one extra hash for an empty final part.
pub fn part_count(size: u64) -> u64 {
    if size == 0 { 0 } else { size / PART_SIZE + 1 }
}

/// Computes the ED2K file hash of an in-memory buffer.
pub fn hash_bytes(data: &[u8]) -> Ed2kHash {
    hash_reader(data).expect("hashing an in-memory buffer cannot fail")
}

/// Computes the raw MD4 digest of a byte slice.
///
/// This is the per-part hash used by ED2K hash sets, not the ED2K file hash;
/// use [`hash_bytes`] for the latter.
pub fn md4_bytes(data: &[u8]) -> Ed2kHash {
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&Md4::digest(data));
    Ed2kHash(bytes)
}

/// Computes the ED2K file hash of a file on disk.
pub fn hash_file(path: &Path) -> io::Result<Ed2kHash> {
    hash_reader(File::open(path)?)
}

/// Computes the ED2K file hash of a reader without buffering the whole file.
pub fn hash_reader<R: Read>(mut reader: R) -> io::Result<Ed2kHash> {
    let mut buffer = vec![0_u8; READ_BUFFER_BYTES];
    let mut part_hasher = Md4::new();
    let mut part_filled = 0_u64;
    let mut total = 0_u64;
    let mut part_digests: Vec<u8> = Vec::new();

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        let mut offset = 0;
        while offset < read {
            let room = PART_SIZE - part_filled;
            let take = room.min((read - offset) as u64) as usize;
            part_hasher.update(&buffer[offset..offset + take]);
            part_filled += take as u64;
            offset += take;
            if part_filled == PART_SIZE {
                let digest = std::mem::replace(&mut part_hasher, Md4::new()).finalize();
                part_digests.extend_from_slice(&digest);
                part_filled = 0;
            }
        }
    }

    if total > 0 && part_filled == 0 {
        // Exact multiple: eMule's Red variant adds one empty part.
        let digest = Md4::digest(b"");
        part_digests.extend_from_slice(&digest);
    } else if part_filled > 0 {
        let digest = part_hasher.finalize();
        part_digests.extend_from_slice(&digest);
    }

    let digest = Md4::digest(&part_digests);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest);
    Ok(Ed2kHash(bytes))
}

/// Decodes RFC 4648 Base32 text (upper or lower case, padding optional).
pub fn decode_base32(raw: &str) -> Result<Vec<u8>, HashError> {
    let bytes = raw.as_bytes();
    let unpadded_len = bytes.iter().take_while(|byte| **byte != b'=').count();
    if bytes[unpadded_len..].iter().any(|byte| *byte != b'=') {
        return Err(HashError::InvalidBase32(
            "'=' is only allowed at the end".to_string(),
        ));
    }
    let data = &bytes[..unpadded_len];
    if !matches!(data.len() % 8, 0 | 2 | 4 | 5 | 7) {
        return Err(HashError::InvalidBase32(format!(
            "invalid length {}",
            data.len()
        )));
    }

    let mut result = Vec::with_capacity(data.len() * 5 / 8);
    let mut bits = 0_u32;
    let mut value = 0_u32;
    for byte in data {
        let index = match *byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a'),
            b'2'..=b'7' => u32::from(byte - b'2') + 26,
            _ => {
                return Err(HashError::InvalidBase32(format!(
                    "invalid character {:?}",
                    char::from(*byte)
                )));
            }
        };
        debug_assert!(index < 32);
        value = (value << 5) | index;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            result.push((value >> bits) as u8);
            value &= (1 << bits) - 1;
        }
    }
    if value != 0 {
        return Err(HashError::InvalidBase32(
            "non-zero trailing bits".to_string(),
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|offset| (offset % 251) as u8).collect()
    }

    struct PatternReader {
        remaining: usize,
        offset: usize,
    }

    impl Read for PatternReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let take = buf.len().min(self.remaining);
            for slot in &mut buf[..take] {
                *slot = (self.offset % 251) as u8;
                self.offset += 1;
            }
            self.remaining -= take;
            Ok(take)
        }
    }

    #[test]
    fn part_count_is_the_red_variant() {
        assert_eq!(part_count(0), 0);
        assert_eq!(part_count(1), 1);
        assert_eq!(part_count(PART_SIZE - 1), 1);
        assert_eq!(part_count(PART_SIZE), 2);
        assert_eq!(part_count(PART_SIZE + 1), 2);
        assert_eq!(part_count(PART_SIZE * 2), 3);
        assert_eq!(part_count(PART_SIZE * 2 + 1), 3);
    }

    #[test]
    fn reference_vectors_for_small_inputs() {
        assert_eq!(hash_bytes(b"").to_hex(), "31d6cfe0d16ae931b73c59d7e0c089c0");
        assert_eq!(
            hash_bytes(b"abc").to_hex(),
            "b601f165498cd59a73698916ec584fb2"
        );
        assert_eq!(
            hash_bytes(&[0]).to_hex(),
            "3b2cda21b6dff9b35e4e746392bb0137"
        );
        assert_eq!(
            hash_bytes(&pattern(100)).to_hex(),
            "8435f16ac0a500bef61ebd29945a16f9"
        );
    }

    #[test]
    fn reference_vectors_at_part_boundaries() {
        let cases = [
            (PART_SIZE - 1, "c3d5f09f29aa07b35edc522c0759a9d7"),
            (PART_SIZE, "22155255a2ed92712ccd01ad0eb9e8cb"),
            (PART_SIZE + 1, "07149b89efa248c03d7e2c5e734d2d88"),
            (PART_SIZE * 2, "b22937d7a5bb74050fb54037fe573649"),
        ];
        for (len, expected) in cases {
            let reader = PatternReader {
                remaining: len as usize,
                offset: 0,
            };
            assert_eq!(
                hash_reader(reader).unwrap().to_hex(),
                expected,
                "length {len}"
            );
        }
    }

    #[test]
    fn streaming_reader_and_bytes_agree() {
        let data = pattern(200_000);
        assert_eq!(hash_reader(Cursor::new(&data)).unwrap(), hash_bytes(&data));
    }

    #[test]
    fn decodes_base32_rfc4648_vectors() {
        assert_eq!(decode_base32("MY").unwrap(), b"f".to_vec());
        assert_eq!(decode_base32("MZXQ").unwrap(), b"fo".to_vec());
        assert_eq!(decode_base32("MZXW6").unwrap(), b"foo".to_vec());
        assert_eq!(decode_base32("MZXW6YQ").unwrap(), b"foob".to_vec());
        assert_eq!(decode_base32("MZXW6YTB").unwrap(), b"fooba".to_vec());
        assert_eq!(decode_base32("MZXW6YTBOI").unwrap(), b"foobar".to_vec());
    }

    #[test]
    fn decodes_padded_base32() {
        assert_eq!(decode_base32("MZXW6YQ=").unwrap(), b"foob".to_vec());
        assert_eq!(decode_base32("MZXW6===").unwrap(), b"foo".to_vec());
    }

    #[test]
    fn decodes_aich_root_from_ed2k_link_field() {
        let hash = AichHash::from_base32("A2NWOTYURUU3P3GCUB6KCNW3FTYYELQB").unwrap();
        assert_eq!(hash.to_hex(), "069b674f148d29b7ecc2a07ca136db2cf1822e01");
        let lowercase = AichHash::from_base32("a2nwotyuruu3p3gcub6kcnw3ftyyelqb").unwrap();
        assert_eq!(lowercase, hash);
        assert_eq!(AichHash::from_hex(&hash.to_hex()).unwrap(), hash);
    }

    #[test]
    fn rejects_malformed_hashes_and_base32() {
        assert!(Ed2kHash::from_hex("00").is_err());
        assert!(Ed2kHash::from_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
        assert!(AichHash::from_base32("A2NWOTYURUU3P3GCUB6KCNW3FTYYELQ").is_err());
        assert!(AichHash::from_base32("A2NWOTYURUU3P3GCUB6KCNW3FTYYELQ!").is_err());
        assert!(AichHash::from_hex("00").is_err());
        assert!(AichHash::from_hex(&"z".repeat(40)).is_err());
        assert!(decode_base32("A").is_err());
        assert!(decode_base32("MZXW6Y!B").is_err());
    }

    #[test]
    fn md4_empty_matches_the_empty_file_digest() {
        assert_eq!(
            Ed2kHash::md4_empty().to_hex(),
            "31d6cfe0d16ae931b73c59d7e0c089c0"
        );
    }

    #[test]
    fn md4_bytes_matches_the_raw_digest() {
        assert_eq!(
            md4_bytes(b"abc").to_hex(),
            "a448017aaf21d8525fc10ae87aa6729d"
        );
        assert_eq!(md4_bytes(b"").to_hex(), "31d6cfe0d16ae931b73c59d7e0c089c0");
    }
}
