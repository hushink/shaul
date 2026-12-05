use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A byte range with an exclusive end. Used for HTTP segments and resume
/// manifests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    /// First byte included in the range.
    pub start: u64,
    /// Exclusive.
    pub end: u64,
}

impl ByteRange {
    /// Creates a half-open range, rejecting `start >= end`.
    pub fn new(start: u64, end: u64) -> Result<Self> {
        if start >= end {
            return Err(Error::Other(format!("invalid byte range {start}..{end}")));
        }
        Ok(Self { start, end })
    }

    /// Number of bytes covered by the range.
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    /// Returns `true` when the range covers no bytes.
    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// Returns `true` if `other` lies entirely inside this range.
    pub fn contains(&self, other: &ByteRange) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

/// Sort and coalesce overlapping or adjacent ranges.
pub fn merge_ranges(mut ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    ranges.retain(|range| !range.is_empty());
    ranges.sort_by_key(|range| range.start);
    coalesce_sorted(ranges)
}

/// Coalesce non-empty ranges that are already sorted by `start`.
///
/// The sort stays out of this helper so the Kani proofs can verify the
/// coalescing algebra without symbolically executing the standard library's
/// sort, which CBMC cannot handle in reasonable time.
fn coalesce_sorted(ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    let mut merged: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => {
                if range.end > last.end {
                    last.end = range.end;
                }
            }
            _ => merged.push(range),
        }
    }
    merged
}

/// Complement of `completed` inside `0..total`.
pub fn missing_ranges(total: u64, completed: &[ByteRange]) -> Vec<ByteRange> {
    let mut sorted = completed.to_vec();
    sorted.retain(|range| !range.is_empty());
    sorted.sort_by_key(|range| range.start);
    missing_after_coalesce(total, coalesce_sorted(sorted))
}

/// Complement of an already-coalesced range set inside `0..total`.
fn missing_after_coalesce(total: u64, completed: Vec<ByteRange>) -> Vec<ByteRange> {
    let mut missing = Vec::new();
    let mut cursor = 0u64;
    for range in completed {
        let gap_end = range.start.min(total);
        if range.start > cursor && cursor < gap_end {
            missing.push(ByteRange {
                start: cursor,
                end: gap_end,
            });
        }
        cursor = cursor.max(range.end);
        if cursor >= total {
            break;
        }
    }
    if cursor < total {
        missing.push(ByteRange {
            start: cursor,
            end: total,
        });
    }
    missing
}

/// Total number of bytes covered, counting overlapping ranges once.
pub fn completed_bytes(completed: &[ByteRange]) -> u64 {
    merge_ranges(completed.to_vec())
        .iter()
        .map(ByteRange::len)
        .sum()
}

/// Drop or clamp ranges that extend past the known file length.
pub fn clamp_to_len(ranges: &[ByteRange], len: u64) -> Vec<ByteRange> {
    ranges
        .iter()
        .filter_map(|range| {
            if range.start >= len {
                None
            } else {
                ByteRange::new(range.start, range.end.min(len)).ok()
            }
        })
        .collect()
}

/// Split a range into chunks of at most `chunk_size` bytes.
pub fn split_range(range: ByteRange, chunk_size: u64) -> Vec<ByteRange> {
    let chunk_size = chunk_size.max(1);
    let mut chunks = Vec::new();
    let mut start = range.start;
    while start < range.end {
        let end = start.saturating_add(chunk_size).min(range.end);
        if start < end {
            chunks.push(ByteRange { start, end });
        }
        start = end;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_range_does_not_overflow_near_u64_max() {
        let range = ByteRange::new(u64::MAX - 1, u64::MAX).unwrap();
        assert_eq!(split_range(range, u64::MAX), vec![range]);
    }

    #[test]
    fn merges_adjacent_and_overlapping() {
        let merged = merge_ranges(vec![
            ByteRange::new(0, 10).unwrap(),
            ByteRange::new(10, 20).unwrap(),
            ByteRange::new(15, 25).unwrap(),
            ByteRange::new(40, 50).unwrap(),
        ]);
        assert_eq!(
            merged,
            vec![
                ByteRange::new(0, 25).unwrap(),
                ByteRange::new(40, 50).unwrap()
            ]
        );
    }

    #[test]
    fn computes_missing_ranges() {
        let missing = missing_ranges(
            100,
            &[
                ByteRange::new(10, 20).unwrap(),
                ByteRange::new(50, 60).unwrap(),
            ],
        );
        assert_eq!(
            missing,
            vec![
                ByteRange::new(0, 10).unwrap(),
                ByteRange::new(20, 50).unwrap(),
                ByteRange::new(60, 100).unwrap()
            ]
        );
    }

    #[test]
    fn splits_ranges() {
        let chunks = split_range(ByteRange::new(0, 10).unwrap(), 4);
        assert_eq!(
            chunks,
            vec![
                ByteRange::new(0, 4).unwrap(),
                ByteRange::new(4, 8).unwrap(),
                ByteRange::new(8, 10).unwrap()
            ]
        );
    }

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn split_ranges_cover_the_input_exactly(
            start in 0u64..u64::MAX,
            len in 1u64..1_000_000,
            chunk in 1u64..100_000,
        ) {
            let end = start.saturating_add(len).max(start + 1);
            let range = ByteRange::new(start, end).unwrap();
            let chunks = split_range(range, chunk);
            prop_assert!(!chunks.is_empty());
            prop_assert_eq!(chunks.first().unwrap().start, start);
            prop_assert_eq!(chunks.last().unwrap().end, end);
            for pair in chunks.windows(2) {
                prop_assert_eq!(pair[0].end, pair[1].start);
            }
            let total: u64 = chunks.iter().map(|chunk| chunk.end - chunk.start).sum();
            prop_assert_eq!(total, end - start);
        }

        #[test]
        fn missing_ranges_partition_the_file(
            total in 1u64..1_000_000,
            pairs in prop::collection::vec((0u64..1_000_000, 1u64..1_000_000), 0..20),
        ) {
            let completed: Vec<ByteRange> = pairs
                .into_iter()
                .filter_map(|(start, len)| {
                    let start = start.min(total - 1);
                    let end = start.saturating_add(len).min(total);
                    ByteRange::new(start, end).ok()
                })
                .collect();
            let merged = merge_ranges(completed);
            let missing = missing_ranges(total, &merged);
            let mut cursor = 0u64;
            for range in &missing {
                prop_assert!(range.start >= cursor);
                prop_assert!(range.start < range.end);
                prop_assert!(range.end <= total);
                cursor = range.end;
            }
            let missing_bytes: u64 = missing
                .iter()
                .map(|range| range.end - range.start)
                .sum();
            prop_assert_eq!(completed_bytes(&merged) + missing_bytes, total);
        }
    }
}

/// Bounded Kani proofs for the range algebra used by segmented downloads.
///
/// The symbolic domains are deliberately small: CBMC's state space grows
/// quickly with wide integers and heap-backed vectors, while these proofs
/// only need to cover the algebra's boundary behaviour.
///
/// Run with `cargo kani -p shaul-core`; see `.github/workflows/kani.yml`.
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// A symbolic `u64` bounded by `max`, kept narrow so CBMC stays fast.
    fn small(max: u8) -> u64 {
        let value: u8 = kani::any();
        kani::assume(value <= max);
        u64::from(value)
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn split_range_covers_the_input() {
        let start = small(2);
        let len = small(2);
        kani::assume(len > 0);
        let chunk = small(2);
        kani::assume(chunk > 0);

        let range = ByteRange {
            start,
            end: start + len,
        };
        let chunks = split_range(range, chunk);
        kani::assert(!chunks.is_empty(), "split_range yields at least one chunk");
        kani::assert(
            chunks[0].start == start,
            "split chunks start at the input start",
        );
        kani::assert(
            chunks[chunks.len() - 1].end == start + len,
            "split chunks end at the input end",
        );

        let mut cursor = start;
        let mut total = 0_u64;
        for chunk in &chunks {
            kani::assert(chunk.start == cursor, "split chunks are contiguous");
            kani::assert(chunk.end > chunk.start, "split chunks are non-empty");
            total += chunk.len();
            cursor = chunk.end;
        }
        kani::assert(total == len, "split chunks cover the input");
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn coalesce_sorted_preserves_completed_bytes() {
        let count: u8 = kani::any();
        kani::assume(count <= 2);
        let mut ranges: Vec<ByteRange> = Vec::new();
        let mut before = 0_u64;
        for _ in 0..count {
            let start = small(8);
            let len = small(4);
            kani::assume(len > 0);
            // Keep the input sorted and non-overlapping so summing the
            // lengths equals the covered byte count before coalescing.
            if let Some(last) = ranges.last() {
                kani::assume(start >= last.end);
            }
            before += len;
            ranges.push(ByteRange {
                start,
                end: start + len,
            });
        }

        let merged = coalesce_sorted(ranges);
        let after: u64 = merged.iter().map(ByteRange::len).sum();
        kani::assert(after == before, "coalescing preserves completed bytes");
        for pair in merged.windows(2) {
            kani::assert(
                pair[0].end < pair[1].start,
                "coalesced ranges are sorted and disjoint",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn missing_ranges_partition_the_file() {
        let total = small(8) + 1;
        let count: u8 = kani::any();
        kani::assume(count <= 2);
        let mut completed: Vec<ByteRange> = Vec::new();
        let mut covered = 0_u64;
        for _ in 0..count {
            let start = small(8);
            let len = small(4);
            kani::assume(len > 0);
            kani::assume(start < total);
            kani::assume(start + len <= total);
            // `missing_after_coalesce` expects sorted, non-overlapping input;
            // constructing it that way keeps sorting out of the proof.
            if let Some(last) = completed.last() {
                kani::assume(start >= last.end);
            }
            covered += len;
            completed.push(ByteRange {
                start,
                end: start + len,
            });
        }

        let missing = missing_after_coalesce(total, completed);
        let mut cursor = 0_u64;
        for range in &missing {
            kani::assert(range.start >= cursor, "missing ranges are ordered");
            kani::assert(range.start < range.end, "missing ranges are non-empty");
            kani::assert(range.end <= total, "missing ranges stay inside the file");
            cursor = range.end;
        }
        let missing_bytes: u64 = missing.iter().map(ByteRange::len).sum();
        kani::assert(
            covered + missing_bytes == total,
            "completed and missing bytes partition the file",
        );
    }
}
