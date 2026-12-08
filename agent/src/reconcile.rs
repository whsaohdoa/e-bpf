//! Spool-side reconciliation of the control plane's cursor (§5.6, §6.4 #6).
//!
//! `GetCursor` is authoritative: a cursor ahead of the agent means the windows
//! it skipped are gone and must be counted as gaps, and a cursor behind it is a
//! database rollback the agent has to honour — resending from `cursor + 1` is
//! idempotent, dropping the windows would not be. This module turns one cursor
//! into spool operations and their counters, without owning any I/O beyond the
//! [`Spool`] trait.

use anyhow::Result;

use crate::{client::classify::GAP_WINDOW_TOLERANCE, pb, spool::Spool};

/// What applying one authoritative cursor did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorReconcile {
    /// The cursor now in force; the first window to send is `cursor + 1`.
    pub cursor: u64,
    /// Windows deleted because they were at or below the cursor.
    pub removed: usize,
    /// Windows that were more than [`GAP_WINDOW_TOLERANCE`] ids behind the
    /// cursor: the control plane will never accept them again (§6.4 #6).
    pub gap_windows: u64,
    /// `true` when the server cursor moved backwards (a database rollback).
    pub rolled_back: bool,
}

/// Applies the server's cursor to the spool.
///
/// The gap estimate is capped by the windows actually present: window ids are
/// not guaranteed to be contiguous, so "the cursor is far ahead" only implies a
/// gap for windows the agent still has below `cursor - 1000`.
pub fn reconcile_cursor(spool: &dyn Spool, local_ack: u64, cursor: u64) -> Result<CursorReconcile> {
    let stats = spool.stats();
    let gap_floor = cursor.saturating_sub(GAP_WINDOW_TOLERANCE);
    let gap_windows = match stats.oldest_window_id {
        Some(oldest) => (stats.windows as u64).min(gap_floor.saturating_sub(oldest)),
        None => 0,
    };
    let removed = spool.drop_through(cursor)?;
    Ok(CursorReconcile {
        cursor,
        removed,
        gap_windows,
        rolled_back: cursor < local_ack,
    })
}

/// Moves every window of a batch the control plane rejected as malformed into
/// `deadletter/` (§6.2) and returns how many were moved.
///
/// A window that is already gone is not an error: the spool is shared with the
/// data plane and may have dropped it as a tombstone first.
pub fn deadletter_batch(spool: &dyn Spool, windows: &[pb::WindowReport]) -> usize {
    let mut moved = 0;
    for window in windows {
        match spool.deadletter_window(window.window_id) {
            Ok(true) => moved += 1,
            Ok(false) => log::debug!(
                "window {} was already gone from the spool",
                window.window_id
            ),
            Err(error) => log::error!("cannot dead-letter window {}: {error:#}", window.window_id),
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::{CommitOutcome, MemorySpool, Spool};

    fn spool_with(ids: &[u64]) -> MemorySpool {
        let spool = MemorySpool::new();
        for &id in ids {
            let window = pb::WindowReport {
                window_id: id,
                window_ms: 1_000,
                complete: true,
                window_start: None,
                // No aggregate rows; metadata is only carried for the wire shape.
                config_version: 0,
                src_prefix_v4_bits: 32,
                src_prefix_v6_bits: 128,
                aggregates: Vec::new(),
                samples: Vec::new(),
                truncated: false,
            };
            assert_eq!(
                spool.commit(&window, &[], false).expect("commit"),
                CommitOutcome::Stored
            );
        }
        spool
    }

    #[test]
    fn a_cursor_that_matches_the_local_ack_changes_nothing() {
        let spool = spool_with(&[]);
        let plan = reconcile_cursor(&spool, 5, 5).expect("reconcile");
        assert_eq!(
            plan,
            CursorReconcile {
                cursor: 5,
                removed: 0,
                gap_windows: 0,
                rolled_back: false,
            }
        );
    }

    #[test]
    fn a_far_ahead_cursor_drops_everything_and_counts_the_skipped_windows() {
        let spool = spool_with(&[100, 200]);
        let plan = reconcile_cursor(&spool, 0, 5_000).expect("reconcile");
        assert_eq!(plan.removed, 2);
        // Both windows are below `5000 - 1000`, so both are gaps, not
        // duplicates. The estimate is capped by the two windows that exist.
        assert_eq!(plan.gap_windows, 2);
        assert_eq!(spool.stats().windows, 0);
    }

    #[test]
    fn a_cursor_within_the_tolerance_drops_duplicates_without_gaps() {
        let spool = spool_with(&[100, 200]);
        let plan = reconcile_cursor(&spool, 0, 1_050).expect("reconcile");
        assert_eq!(plan.removed, 2, "the windows are at or below the cursor");
        assert_eq!(plan.gap_windows, 0, "they are within the 1000-id tolerance");
    }

    #[test]
    fn a_backwards_cursor_is_reported_as_a_rollback() {
        let spool = spool_with(&[4, 5]);
        let plan = reconcile_cursor(&spool, 9, 3).expect("reconcile");
        assert!(plan.rolled_back);
        assert_eq!(plan.cursor, 3);
        assert_eq!(
            plan.removed, 0,
            "windows above the cursor are kept for resend"
        );
        assert_eq!(plan.gap_windows, 0);
        assert_eq!(spool.stats().windows, 2);
    }

    #[test]
    fn deadlettering_moves_the_windows_out_of_the_index() {
        let spool = spool_with(&[1, 2, 3]);
        let batch: Vec<_> = spool.oldest_batch(2, u64::MAX as usize).expect("read");
        assert_eq!(batch.len(), 2);
        assert_eq!(deadletter_batch(&spool, &batch), 2);
        assert_eq!(spool.stats().windows, 1);
        // Dead-lettering is idempotent: the second pass finds nothing.
        assert_eq!(deadletter_batch(&spool, &batch), 0);
    }
}
