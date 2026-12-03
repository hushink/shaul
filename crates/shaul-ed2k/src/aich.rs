//! AICH tree hashing for eMule corruption handling.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha1::{Digest, Sha1};

use crate::hash::{BLOCK_SIZE, PART_SIZE};

/// Size of one AICH SHA-1 digest in bytes.
pub const AICH_HASH_SIZE: usize = 20;

/// An AICH SHA-1 digest.
pub type AichDigest = [u8; AICH_HASH_SIZE];

/// Computes the AICH master hash of an in-memory buffer.
pub fn master_hash(data: &[u8]) -> AichDigest {
    if data.is_empty() {
        return sha1_digest(b"");
    }
    let parts = part_hashes(data);
    top_tree_hash(&parts, true)
}

/// Computes the AICH master hash of a file on disk.
pub fn hash_file(path: &Path) -> io::Result<AichDigest> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(sha1_digest(b""));
    }

    let flags = part_left_flags(size);
    let mut parts = Vec::with_capacity(flags.len());
    let mut block_buffer = vec![0_u8; BLOCK_SIZE as usize];
    for (index, is_left) in flags.iter().enumerate() {
        let part_start = index as u64 * PART_SIZE;
        let part_size = (size - part_start).min(PART_SIZE);
        let mut remaining = part_size;
        let mut blocks = Vec::with_capacity(part_size.div_ceil(BLOCK_SIZE) as usize);
        while remaining > 0 {
            let take = remaining.min(BLOCK_SIZE) as usize;
            file.read_exact(&mut block_buffer[..take])?;
            blocks.push(sha1_digest(&block_buffer[..take]));
            remaining -= take as u64;
        }
        parts.push(block_tree_hash(&blocks, *is_left));
    }
    Ok(top_tree_hash(&parts, true))
}

/// Computes the AICH hash of every part, in ascending part order.
pub fn part_hashes(data: &[u8]) -> Vec<AichDigest> {
    if data.is_empty() {
        return Vec::new();
    }
    let flags = part_left_flags(data.len() as u64);
    let mut parts = Vec::with_capacity(flags.len());
    for (index, is_left) in flags.iter().enumerate() {
        let start = index * PART_SIZE as usize;
        let end = (start + PART_SIZE as usize).min(data.len());
        parts.push(part_hash_with_flag(&data[start..end], *is_left));
    }
    parts
}

/// Returns the left/right branch flag of each AICH part node.
///
/// The block-tree shape inside a part depends on whether the part node is a
/// left or right branch; eMule gives an odd extra unit to the left child when
/// the parent is a left branch, and to the right child otherwise.
pub fn part_left_flags(size: u64) -> Vec<bool> {
    if size == 0 {
        return Vec::new();
    }
    let count = if size <= PART_SIZE {
        1
    } else {
        size.div_ceil(PART_SIZE) as usize
    };
    let mut flags = vec![false; count];
    assign_flags(&mut flags, 0, count, true);
    flags
}

fn assign_flags(flags: &mut [bool], start: usize, end: usize, is_left: bool) {
    if end - start == 1 {
        flags[start] = is_left;
        return;
    }
    let units = (end - start) as u64;
    let left_units = if is_left {
        units.div_ceil(2)
    } else {
        units / 2
    };
    let split = start + left_units as usize;
    assign_flags(flags, start, split, true);
    assign_flags(flags, split, end, false);
}

/// Computes the AICH hash of one part, using that part node's branch flag.
pub fn part_hash_with_flag(part: &[u8], is_left: bool) -> AichDigest {
    let mut blocks = Vec::with_capacity(part.len().div_ceil(BLOCK_SIZE as usize));
    for block in part.chunks(BLOCK_SIZE as usize) {
        blocks.push(sha1_digest(block));
    }
    block_tree_hash(&blocks, is_left)
}

/// Returns `true` when `parts` rebuilds `master` under the AICH tree rules.
pub fn verify_part_hashes(parts: &[AichDigest], master: &AichDigest) -> bool {
    !parts.is_empty() && top_tree_hash(parts, true) == *master
}

/// Computes the SHA-1 hash of every AICH block in `part`, left to right.
pub fn block_hashes(part: &[u8]) -> Vec<AichDigest> {
    part.chunks(BLOCK_SIZE as usize).map(sha1_digest).collect()
}

/// Rebuilds a part hash from its block hashes using the part's branch flag.
pub fn part_hash_from_block_hashes(blocks: &[AichDigest], is_left: bool) -> AichDigest {
    block_tree_hash(blocks, is_left)
}

fn block_tree_hash(blocks: &[AichDigest], is_left: bool) -> AichDigest {
    if blocks.len() <= 1 {
        return blocks.first().copied().unwrap_or_else(|| sha1_digest(b""));
    }
    let units = blocks.len() as u64;
    let left_units = if is_left {
        units.div_ceil(2)
    } else {
        units / 2
    };
    let split = left_units as usize;
    let left = block_tree_hash(&blocks[..split], true);
    let right = block_tree_hash(&blocks[split..], false);
    hash_pair(&left, &right)
}

fn top_tree_hash(parts: &[AichDigest], is_left: bool) -> AichDigest {
    if parts.len() <= 1 {
        return parts.first().copied().unwrap_or_else(|| sha1_digest(b""));
    }
    let units = parts.len() as u64;
    let left_units = if is_left {
        units.div_ceil(2)
    } else {
        units / 2
    };
    let split = left_units as usize;
    let left = top_tree_hash(&parts[..split], true);
    let right = top_tree_hash(&parts[split..], false);
    hash_pair(&left, &right)
}

fn hash_pair(left: &AichDigest, right: &AichDigest) -> AichDigest {
    let mut hasher = Sha1::new();
    hasher.update(left);
    hasher.update(right);
    finish(hasher)
}

fn sha1_digest(data: &[u8]) -> AichDigest {
    let mut hasher = Sha1::new();
    hasher.update(data);
    finish(hasher)
}

fn finish(hasher: Sha1) -> AichDigest {
    let digest = hasher.finalize();
    let mut hash = [0_u8; AICH_HASH_SIZE];
    hash.copy_from_slice(&digest);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn hex(hash: &AichDigest) -> String {
        hex::encode(hash)
    }

    #[test]
    fn master_vectors_match_emule() {
        let cases = [
            (1, "5ba93c9db0cff93f52b521d7420e43f6eda2784f"),
            (200_000, "42899ed983476208940abcdc5580e188d0dbdd62"),
            (9_728_000, "6621b0c57ea19cbfda1d8c48b0c02821ce472c1a"),
            (9_728_001, "36a67f10dad352f8acbbdec10dec658db444c065"),
            (19_456_000, "20849a422c101e6cba5ade31b49acb18761cc057"),
            (19_506_000, "f2ddbd2fde1f0612eee4ae26b1421e997688464e"),
        ];
        for (len, expected) in cases {
            assert_eq!(
                hex(&master_hash(&pattern(len))),
                expected,
                "AICH master for size {len}"
            );
        }
    }

    #[test]
    fn part_hashes_depend_on_branch_position() {
        let data = pattern(19_506_000);
        let parts = part_hashes(&data);
        assert_eq!(parts.len(), 3);
        assert_eq!(hex(&parts[0]), "6621b0c57ea19cbfda1d8c48b0c02821ce472c1a");
        assert_eq!(hex(&parts[1]), "48f7715dee362a9fa7453f503ac3ad4c0751a28e");
        assert_eq!(hex(&parts[2]), "4baae0bc7f53af8902fbebecf20591bf0b197fad");
        assert_eq!(part_left_flags(19_506_000), vec![true, false, false]);
    }

    #[test]
    fn part_flags_cover_small_and_multi_part_files() {
        assert_eq!(part_left_flags(1), vec![true]);
        assert_eq!(part_left_flags(9_728_000), vec![true]);
        assert_eq!(part_left_flags(9_728_001), vec![true, false]);
        assert_eq!(part_left_flags(19_456_000), vec![true, false]);
    }

    #[test]
    fn hashes_a_file_like_an_in_memory_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let data = pattern(200_000);
        std::fs::write(&path, &data).unwrap();
        assert_eq!(hash_file(&path).unwrap(), master_hash(&data));
    }

    #[test]
    fn part_hashes_rebuild_the_master() {
        let data = pattern(19_506_000);
        let parts = part_hashes(&data);
        let master = master_hash(&data);
        assert!(verify_part_hashes(&parts, &master));

        let mut swapped = parts.clone();
        swapped.swap(0, 1);
        assert!(!verify_part_hashes(&swapped, &master));
        assert!(!verify_part_hashes(&parts, &[0_u8; 20]));
        assert!(!verify_part_hashes(&[], &master));
    }

    #[test]
    fn parts_hash_with_the_flag_of_their_tree_position() {
        let data = pattern(19_456_000);
        let second_part = &data[PART_SIZE as usize..];
        let left = part_hash_with_flag(second_part, true);
        let right = part_hash_with_flag(second_part, false);
        assert_ne!(left, right);
        assert_eq!(hex(&left), "269fefee6ffc7d23def5a9569d27fe0b29a98642");
        assert_eq!(hex(&right), "48f7715dee362a9fa7453f503ac3ad4c0751a28e");
    }

    #[test]
    fn block_hashes_match_reference_vectors() {
        let data = pattern(200_000);
        let blocks = block_hashes(&data);
        assert_eq!(blocks.len(), 2);
        assert_eq!(hex(&blocks[0]), "47d61832f571e7db4ee19f4f3f601ed6972bbdd1");
        assert_eq!(hex(&blocks[1]), "d8c17102e062056c1f099499ca820d8e596eceb9");
        assert_eq!(
            part_hash_from_block_hashes(&blocks, true),
            master_hash(&data)
        );
    }

    #[test]
    fn empty_input_uses_the_local_sha1_empty_convention() {
        assert_eq!(
            hex(&master_hash(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert!(part_hashes(b"").is_empty());
    }
}
