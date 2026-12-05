//! Dynamic work-stealing table for segmented HTTP transfers.
//!
//! Workers claim the largest pending piece first. After each bounded request a
//! worker records the persisted bytes, returns the unfinished tail to the pool
//! and claims again, so an idle connection can take over the remainder of a
//! slow connection's work.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Mutex;
use std::time::Duration;

use shaul_core::ByteRange;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// First request size before throughput has been measured.
const INITIAL_SLICE: u64 = 256 * 1024;
/// Smallest bounded request.
const MIN_SLICE: u64 = 64 * 1024;
/// Target duration of one bounded request.
const TARGET_MS: u128 = 1_000;

/// A half-open byte range claimed by one worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    pub(crate) start: u64,
    pub(crate) end: u64,
}

impl Piece {
    fn len(self) -> u64 {
        self.end - self.start
    }
}

impl Ord for Piece {
    fn cmp(&self, other: &Self) -> Ordering {
        self.len()
            .cmp(&other.len())
            .then_with(|| other.start.cmp(&self.start))
    }
}

impl PartialOrd for Piece {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Result of asking the table for more work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Work {
    /// A new piece to fetch.
    Piece(Piece),
    /// Every byte has been persisted.
    Done,
    /// The transfer was cancelled.
    Cancelled,
    /// The table lost track of unfinished bytes; this is a bug.
    Stalled,
}

/// Shared work table for the segment workers of one file.
pub(crate) struct SegmentTable {
    inner: Mutex<Inner>,
    wake: Notify,
}

struct Inner {
    pending: BinaryHeap<Piece>,
    active: usize,
    remaining: u64,
}

impl SegmentTable {
    /// Splits every range into `segment_size` pieces.
    pub(crate) fn from_ranges(ranges: &[ByteRange], segment_size: u64) -> Self {
        let segment_size = segment_size.max(1);
        let mut pending = BinaryHeap::new();
        let mut remaining = 0_u64;
        for range in ranges {
            let mut start = range.start;
            while start < range.end {
                let end = start.saturating_add(segment_size).min(range.end);
                if end <= start {
                    break;
                }
                pending.push(Piece { start, end });
                remaining += end - start;
                start = end;
            }
        }
        Self {
            inner: Mutex::new(Inner {
                pending,
                active: 0,
                remaining,
            }),
            wake: Notify::new(),
        }
    }

    /// Whether there is no work left.
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().remaining == 0
    }

    /// Returns a future that resolves when the table changes.
    pub(crate) fn wait_change(&self) -> tokio::sync::futures::Notified<'_> {
        self.wake.notified()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Claims the largest pending piece, waiting until work appears, the
    /// transfer completes, or `cancel` fires.
    pub(crate) async fn claim_or_wait(&self, cancel: &CancellationToken) -> Work {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.lock();
                if inner.remaining == 0 {
                    return Work::Done;
                }
                if let Some(piece) = inner.pending.pop() {
                    inner.active += 1;
                    return Work::Piece(piece);
                }
                if inner.active == 0 {
                    return Work::Stalled;
                }
            }
            tokio::select! {
                _ = notified.as_mut() => {}
                _ = cancel.cancelled() => return Work::Cancelled,
            }
        }
    }

    /// Records `bytes` as persisted. Returns whether the transfer is done.
    pub(crate) fn complete(&self, bytes: u64) -> bool {
        let done = {
            let mut inner = self.lock();
            inner.remaining = inner.remaining.saturating_sub(bytes);
            inner.remaining == 0
        };
        if done {
            self.wake.notify_waiters();
        }
        done
    }

    /// Releases a claimed piece, optionally returning its unfinished tail to
    /// the pool.
    pub(crate) fn release(&self, remainder: Option<Piece>) {
        {
            let mut inner = self.lock();
            inner.active = inner.active.saturating_sub(1);
            if let Some(piece) = remainder
                && piece.end > piece.start
            {
                inner.pending.push(piece);
            }
        }
        self.wake.notify_waiters();
    }
}

/// Chooses bounded request sizes from observed throughput.
pub(crate) struct SliceSizer {
    current: u64,
    max: u64,
}

impl SliceSizer {
    pub(crate) fn new(max: u64) -> Self {
        let max = max.max(1);
        let initial = INITIAL_SLICE.min(max).max(MIN_SLICE.min(max));
        Self {
            current: initial,
            max,
        }
    }

    pub(crate) fn current(&self) -> u64 {
        self.current
    }

    /// Records one completed request and returns the next request size.
    pub(crate) fn observe(&mut self, bytes: u64, elapsed: Duration) -> u64 {
        let millis = elapsed.as_millis().max(1);
        let measured = (bytes as u128).saturating_mul(TARGET_MS) / millis;
        let lower = MIN_SLICE.min(self.max) as u128;
        let next = measured.min(self.max as u128).max(lower) as u64;
        self.current = next;
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn range(start: u64, end: u64) -> ByteRange {
        ByteRange::new(start, end).unwrap()
    }

    #[tokio::test]
    async fn claims_largest_pieces_first() {
        let table = SegmentTable::from_ranges(&[range(0, 100)], 40);
        let cancel = CancellationToken::new();
        assert_eq!(
            table.claim_or_wait(&cancel).await,
            Work::Piece(Piece { start: 0, end: 40 })
        );
        assert_eq!(
            table.claim_or_wait(&cancel).await,
            Work::Piece(Piece { start: 40, end: 80 })
        );
        assert_eq!(
            table.claim_or_wait(&cancel).await,
            Work::Piece(Piece {
                start: 80,
                end: 100
            })
        );
    }

    #[tokio::test]
    async fn requeued_tails_wake_waiting_workers() {
        let table = Arc::new(SegmentTable::from_ranges(&[range(0, 100)], 100));
        let cancel = CancellationToken::new();
        assert!(matches!(table.claim_or_wait(&cancel).await, Work::Piece(_)));
        let waiter = {
            let table = Arc::clone(&table);
            let cancel = cancel.clone();
            tokio::spawn(async move { table.claim_or_wait(&cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !waiter.is_finished(),
            "a waiting worker must block while a piece is active"
        );
        table.release(Some(Piece {
            start: 40,
            end: 100,
        }));
        let claimed = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            claimed,
            Work::Piece(Piece {
                start: 40,
                end: 100
            })
        );
    }

    #[tokio::test]
    async fn completed_bytes_finish_the_table() {
        let table = SegmentTable::from_ranges(&[range(0, 100)], 100);
        let cancel = CancellationToken::new();
        assert!(matches!(table.claim_or_wait(&cancel).await, Work::Piece(_)));
        assert!(!table.complete(40));
        assert!(!table.is_empty());
        assert!(table.complete(60));
        assert!(table.is_empty());
        assert_eq!(table.claim_or_wait(&cancel).await, Work::Done);
    }

    #[tokio::test]
    async fn concurrent_workers_never_claim_the_same_byte() {
        const TOTAL: u64 = 1024;
        let table = Arc::new(SegmentTable::from_ranges(&[range(0, TOTAL)], 37));
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let table = Arc::clone(&table);
            let cancel = cancel.clone();
            handles.push(tokio::spawn(async move {
                let mut pieces = Vec::new();
                loop {
                    match table.claim_or_wait(&cancel).await {
                        Work::Piece(piece) => {
                            pieces.push(piece);
                            table.complete(piece.len());
                            table.release(None);
                        }
                        Work::Done => break,
                        other => panic!("unexpected work: {other:?}"),
                    }
                }
                pieces
            }));
        }
        let mut seen = vec![0_u8; TOTAL as usize];
        for handle in handles {
            for piece in handle.await.unwrap() {
                for offset in piece.start..piece.end {
                    seen[offset as usize] += 1;
                }
            }
        }
        assert!(seen.iter().all(|count| *count == 1));
    }

    #[tokio::test]
    async fn cancellation_ends_waiting_workers() {
        let table = SegmentTable::from_ranges(&[range(0, 100)], 100);
        let cancel = CancellationToken::new();
        assert!(matches!(table.claim_or_wait(&cancel).await, Work::Piece(_)));
        cancel.cancel();
        assert_eq!(table.claim_or_wait(&cancel).await, Work::Cancelled);
    }

    #[test]
    fn sizer_adapts_to_measured_throughput() {
        let mut sizer = SliceSizer::new(8 * 1024 * 1024);
        assert_eq!(sizer.current(), 256 * 1024);
        assert_eq!(
            sizer.observe(256 * 1024, Duration::from_millis(1)),
            8 * 1024 * 1024
        );
        assert_eq!(
            sizer.observe(256 * 1024, Duration::from_secs(2)),
            128 * 1024
        );
        assert_eq!(sizer.observe(1, Duration::from_secs(60)), 64 * 1024);
        let mut tiny = SliceSizer::new(16 * 1024);
        assert_eq!(tiny.current(), 16 * 1024);
        assert_eq!(tiny.observe(16 * 1024, Duration::from_secs(10)), 16 * 1024);
    }
}
