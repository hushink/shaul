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

/// Extend `last` with `next` when they touch or overlap.
///
/// Keeping this step allocation-free lets the Kani proofs verify the
/// coalescing algebra without symbolically executing vectors or the standard
/// library's sort.
fn extend_range(last: ByteRange, next: ByteRange) -> Option<ByteRange> {
    if next.start <= last.end {
        Some(ByteRange {
            start: last.start,
            end: last.end.max(next.end),
        })
    } else {
        None
    }
}

/// Coalesce non-empty ranges that are already sorted by `start`.
fn coalesce_sorted(ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    let mut merged: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) => {
                if let Some(combined) = extend_range(*last, range) {
                    *last = combined;
                } else {
                    merged.push(range);
                }
            }
            None => merged.push(range),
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

/// The uncovered gap before `range`, clipped to `total`.
fn gap_between(cursor: u64, range: ByteRange, total: u64) -> Option<ByteRange> {
    let end = range.start.min(total);
    if range.start > cursor && cursor < end {
        Some(ByteRange { start: cursor, end })
    } else {
        None
    }
}

/// Complement of an already-coalesced range set inside `0..total`.
fn missing_after_coalesce(total: u64, completed: Vec<ByteRange>) -> Vec<ByteRange> {
    let mut missing = Vec::new();
    let mut cursor = 0u64;
    for range in completed {
        if let Some(gap) = gap_between(cursor, range, total) {
            missing.push(gap);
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
/// The proofs cover the allocation-free steps that merge ranges and compute
/// gaps. CBMC cannot complete the SAT phase for harnesses that symbolically
/// execute vectors or the standard library's sort, so the surrounding
/// functions stay covered by the unit tests and proptest cases above.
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
    fn extend_range_covers_the_input() {
        let last_start = small(4);
        let last_len = small(4);
        kani::assume(last_len > 0);
        let last = ByteRange {
            start: last_start,
            end: last_start + last_len,
        };

        let next_start = small(4);
        let next_len = small(4);
        kani::assume(next_len > 0);
        let next = ByteRange {
            start: next_start,
            end: next_start + next_len,
        };

        match extend_range(last, next) {
            Some(combined) => {
                kani::assert(
                    combined.start == last.start,
                    "coalescing keeps the first start",
                );
                kani::assert(
                    combined.end == last.end.max(next.end),
                    "coalescing takes the furthest end",
                );
                kani::assert(combined.len() > 0, "coalesced range is non-empty");
            }
            None => {
                kani::assert(next.start > last.end, "unmerged ranges do not touch");
            }
        }
    }

    #[kani::proof]
    fn gap_between_stays_inside_the_file() {
        let total = small(4) + 1;
        let cursor = small(4);
        kani::assume(cursor < total);
        let start = small(4);
        let len = small(4);
        kani::assume(len > 0 && start + len <= total);
        let range = ByteRange {
            start,
            end: start + len,
        };

        if let Some(gap) = gap_between(cursor, range, total) {
            kani::assert(gap.start == cursor, "gap starts at the cursor");
            kani::assert(gap.start < gap.end, "gap is non-empty");
            kani::assert(gap.end <= range.start, "gap stops at the range");
            kani::assert(gap.end <= total, "gap stays inside the file");
        }
    }
}
