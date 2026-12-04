//! Deterministic content generation.
//!
//! Content is a pure function of `(offset, seed)`, so tests can verify any
//! byte range without keeping the whole file in memory.

const BLOCK: u64 = 64;

fn block(index: u64, seed: u8) -> [u8; BLOCK as usize] {
    let mut state = index
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((seed as u64) << 56)
        ^ 0xD1B5_4A32_D192_ED03;
    let mut output = [0_u8; BLOCK as usize];
    for chunk in output.as_chunks_mut::<8>().0 {
        state ^= state >> 30;
        state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        state ^= state >> 27;
        state = state.wrapping_mul(0x94D0_49BB_1331_11EB);
        state ^= state >> 31;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    output
}

/// Returns the deterministic byte at `offset`.
pub fn pattern_byte(offset: u64, seed: u8) -> u8 {
    block(offset / BLOCK, seed)[(offset % BLOCK) as usize]
}

/// Returns `len` deterministic bytes starting at `start`.
pub fn pattern_range(start: u64, len: u64, seed: u8) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    let end = start + len;
    let first = start / BLOCK;
    let last = (end - 1) / BLOCK;
    let mut output = Vec::with_capacity(len as usize);
    for index in first..=last {
        let bytes = block(index, seed);
        let block_start = index * BLOCK;
        let from = start.saturating_sub(block_start) as usize;
        let to = (end - block_start).min(BLOCK) as usize;
        output.extend_from_slice(&bytes[from..to]);
    }
    output
}

/// Returns `len` deterministic bytes starting at offset zero.
pub fn pattern(len: u64, seed: u8) -> Vec<u8> {
    pattern_range(0, len, seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_the_full_pattern() {
        let full = pattern(10_000, 7);
        for (start, len) in [
            (0, 1),
            (1, 63),
            (63, 2),
            (64, 64),
            (100, 500),
            (9_000, 1_000),
        ] {
            assert_eq!(
                pattern_range(start, len, 7),
                full[start as usize..(start + len) as usize]
            );
        }
    }

    #[test]
    fn bytes_and_seeds_differ() {
        assert_ne!(pattern_byte(0, 0), pattern_byte(0, 1));
        assert_ne!(pattern_byte(0, 0), pattern_byte(1, 0));
        assert_eq!(pattern_range(5, 10, 3), pattern(15, 3)[5..].to_vec());
    }
}
