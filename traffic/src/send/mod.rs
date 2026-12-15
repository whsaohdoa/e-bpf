//! Raw packet senders, batch results and rate partitioning.
//!
//! Only [`raw`] uses unsafe code (libc socket calls); every unsafe block there
//! carries its own `// SAFETY:` comment.

use std::io;

pub mod raw;
pub mod run;

/// Largest batch submitted in one `sendmmsg` call.
pub const BATCH: usize = 32;

/// Classification of a failed batch submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The socket would block; the same frames are retried on the next tick.
    WouldBlock,
    /// A transient error (for example `ENOBUFS`); the same frames are retried.
    Retryable,
    /// The socket or arguments are unusable; sending must stop.
    Fatal,
}

/// Outcome of one batch submission. `sent + short + unsent` equals the number
/// of frames passed to [`Sender::send_batch`].
#[derive(Debug)]
pub struct BatchResult {
    /// Frames fully accepted by the kernel.
    pub sent: usize,
    /// Frames consumed by the kernel with a short length (dropped).
    pub short: usize,
    /// Trailing frames not consumed; they may be retried.
    pub unsent: usize,
    /// Some frames were accepted but fewer than requested, without an error.
    pub partial: bool,
    /// Error that stopped the batch, if any.
    pub failure: Option<FailureKind>,
    /// Last error for diagnostics.
    pub error: Option<io::Error>,
}

impl BatchResult {
    /// All frames accepted.
    pub fn ok(sent: usize) -> Self {
        Self {
            sent,
            short: 0,
            unsent: 0,
            partial: false,
            failure: None,
            error: None,
        }
    }

    /// Frames removed from the pending queue after this call.
    pub fn consumed(&self) -> usize {
        self.sent + self.short
    }
}

/// A batch-capable frame sender. Implementations own their socket/fd and
/// never panic on kernel errors; they report them through the result.
pub trait Sender: Send {
    /// Submit `frames` (at most [`BATCH`]) in one kernel call.
    fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult;
}

/// Split a global per-second rate across sender threads.
///
/// The remainder goes to thread 0 (the main thread) so the plan is
/// deterministic and the slices always sum to `rate`. When `rate < threads`
/// the trailing slices are zero and those threads stay idle.
pub fn split_rate(rate: u64, threads: u16) -> Vec<u64> {
    split_total(rate, threads)
}

/// Split a global packet budget across sender threads with the same remainder
/// rule as [`split_rate`]. `None` stays `None` (duration-limited run).
pub fn split_count(count: Option<u64>, threads: u16) -> Vec<Option<u64>> {
    match count {
        Some(total) => split_total(total, threads).into_iter().map(Some).collect(),
        None => vec![None; usize::from(threads.max(1))],
    }
}

fn split_total(total: u64, threads: u16) -> Vec<u64> {
    let t = u64::from(threads.max(1));
    let base = total / t;
    let rem = total % t;
    (0..t)
        .map(|i| base + if i == 0 { rem } else { 0 })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_rate_is_deterministic_and_exact() {
        for threads in 1..=64u16 {
            for rate in [1, 2, 3, 7, 999, 1000, 1001, 10_000, 200_000, 1_000_000] {
                let slices = split_rate(rate, threads);
                assert_eq!(slices.len(), usize::from(threads));
                assert_eq!(slices.iter().sum::<u64>(), rate, "{threads} {rate}");
                let rest = &slices[1..];
                if !rest.is_empty() {
                    assert!(rest.iter().all(|v| *v == rest[0]));
                }
                assert!(slices[0] >= rest.first().copied().unwrap_or(0));
            }
        }
        assert_eq!(split_rate(10, 4), vec![4, 2, 2, 2]);
        assert_eq!(split_rate(2, 4), vec![2, 0, 0, 0]);
        assert_eq!(split_rate(1000, 4), vec![250, 250, 250, 250]);
    }

    #[test]
    fn split_count_matches_rate_rule() {
        assert_eq!(split_count(None, 4), vec![None; 4]);
        assert_eq!(split_count(Some(0), 4), vec![Some(0); 4]);
        assert_eq!(
            split_count(Some(10), 4),
            vec![Some(4), Some(2), Some(2), Some(2)]
        );
        assert_eq!(
            split_count(Some(3), 4),
            vec![Some(3), Some(0), Some(0), Some(0)]
        );
        for threads in 1..=16u16 {
            for count in [1, 2, 3, 9, 10, 1000, 4097] {
                let parts = split_count(Some(count), threads);
                assert_eq!(
                    parts.iter().map(|v| v.unwrap()).sum::<u64>(),
                    count,
                    "{threads} {count}"
                );
            }
        }
    }
}
