//! Pure classification of one `ReportWindows`/`GetCursor` exchange.
//!
//! §5.5 makes one promise testable: `accepted + duplicates + rejected` must
//! equal the number of submitted windows, and only then may the agent delete
//! anything. §12.1/§12.2 turn a failure into "retry", "split", "give up" or
//! "exit", and §6.2 fixes what each of those means for the spool. Keeping that
//! decision table here — out of the async reporter — makes every row testable
//! without a transport or a clock.

use prost::Message;

use crate::{client::ClientError, error::ServerErrorCode, pb, report::MAX_BATCH_BYTES};

/// `x-error-code` for a window more than [`GAP_WINDOW_TOLERANCE`] ids behind the
/// control plane's cursor (§5.5, §12.2).
pub const REPORT_WINDOW_TOO_OLD: &str = "report.window_too_old";

/// §6.4 #6: a window this far behind the cursor is a gap the control plane will
/// never see, not a duplicate it may already have.
pub const GAP_WINDOW_TOLERANCE: u64 = 1_000;

/// Headroom kept below [`MAX_BATCH_BYTES`] when a `batch_too_large` batch is
/// halved: the request framing (and any future field) still has to fit.
pub const BATCH_SPLIT_MARGIN_BYTES: usize = 256 * 1024;

/// Byte budget for one request after the control plane asked for a smaller
/// batch (§6.2).
pub const BATCH_SPLIT_BUDGET: usize = MAX_BATCH_BYTES - BATCH_SPLIT_MARGIN_BYTES;

/// What one `ReportWindows` exchange means for the reporter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    /// Every submitted window was accounted for (§5.5's invariant), so the
    /// response may be acted on window by window.
    Ok {
        accepted: usize,
        duplicates: usize,
        rejected: usize,
        /// Largest window id the control plane fully committed. Absent only if
        /// a future server revision stops echoing it, in which case the reporter
        /// does not advance its cursor.
        last_window_id: Option<u64>,
    },
    /// §5.5: `accepted + duplicates + rejected != submitted`. The response is
    /// not trustworthy enough to delete anything on its word; the reporter
    /// reconciles through `GetCursor` instead.
    Inconsistent { accounted: usize, submitted: usize },
    /// Retry after §2.6's backoff. `internal` marks `INTERNAL`, which §6.2
    /// retries only a bounded number of times before the batch is put back on
    /// the spool.
    Retryable { internal: bool },
    /// `RESOURCE_EXHAUSTED` + `report.batch_too_large` (or `request.too_large`):
    /// halve the batch and send again (§6.2).
    BatchTooLarge,
    /// `INVALID_ARGUMENT` + `report.malformed` (or a window that cannot be
    /// split): retrying cannot fix the bytes, so move them to `deadletter/`.
    Malformed,
    /// A fatal condition (§12.2): `UNAUTHENTICATED`, `PERMISSION_DENIED`,
    /// `agent.revoked`, or any other error the client classifies as fatal.
    AuthFatal,
    /// Anything else, `UNKNOWN` included: retried a bounded number of times and
    /// then dead-lettered (§6.2).
    Unknown,
}

/// Classifies one `ReportWindows` result against the number of submitted
/// windows.
pub fn classify_report_result(
    submitted: usize,
    result: &Result<pb::ReportWindowsResponse, ClientError>,
) -> ReportOutcome {
    match result {
        Ok(response) => {
            let accepted = response.accepted as usize;
            let duplicates = response.duplicates as usize;
            let rejected = response.rejected as usize;
            let accounted = accepted.saturating_add(duplicates).saturating_add(rejected);
            if accounted != submitted {
                return ReportOutcome::Inconsistent {
                    accounted,
                    submitted,
                };
            }
            ReportOutcome::Ok {
                accepted,
                duplicates,
                rejected,
                // The proto field is mandatory today; keeping the option makes
                // "absent means no advance" a single decision in one place.
                last_window_id: Some(response.last_window_id),
            }
        }
        Err(error) => classify_error(error),
    }
}

/// §12.1/§12.2: maps a transport failure onto the reporter's action.
///
/// The machine-readable `x-error-code` wins over the coarse gRPC status, which
/// is why `report.malformed` under `INVALID_ARGUMENT` is not treated as a plain
/// unknown failure.
fn classify_error(error: &ClientError) -> ReportOutcome {
    if let Some(code) = error.code() {
        match code {
            ServerErrorCode::ReportBatchTooLarge | ServerErrorCode::RequestTooLarge => {
                return ReportOutcome::BatchTooLarge;
            }
            ServerErrorCode::ReportMalformed => return ReportOutcome::Malformed,
            ServerErrorCode::AgentRevoked
            | ServerErrorCode::AgentUnauthenticated
            | ServerErrorCode::AgentIdentityMismatch
            | ServerErrorCode::AgentNotRegistered => return ReportOutcome::AuthFatal,
            ServerErrorCode::ServerBusy | ServerErrorCode::ServerError => {
                // §12.2: these are "transient by contract", not `INTERNAL`.
                return ReportOutcome::Retryable { internal: false };
            }
            _ => {}
        }
    }
    if error.is_fatal() {
        return ReportOutcome::AuthFatal;
    }
    match error.status() {
        // §12.2: an authentication failure is never retried, even when it
        // arrives as a transport status without an `x-error-code`.
        Some(tonic::Code::Unauthenticated | tonic::Code::PermissionDenied) => {
            ReportOutcome::AuthFatal
        }
        Some(
            tonic::Code::Unavailable
            | tonic::Code::DeadlineExceeded
            | tonic::Code::ResourceExhausted,
        ) => ReportOutcome::Retryable { internal: false },
        Some(tonic::Code::Internal) => ReportOutcome::Retryable { internal: true },
        // `INVALID_ARGUMENT` without `report.malformed`, `UNKNOWN`, `ABORTED`,
        // `NOT_FOUND`: the agent does not know whether a retry helps, so it
        // retries a bounded number of times (§6.2) and dead-letters after.
        _ => ReportOutcome::Unknown,
    }
}

/// What `GetCursor` says the local acknowledgement should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorAction {
    /// The server's cursor differs from the local one; apply it. It may move
    /// backwards: a database rollback is the server's truth, and resending from
    /// `cursor + 1` is idempotent (§5.6, §6.4 #7).
    Advance(u64),
    /// Nothing to apply.
    Ignore,
}

/// §5.6: compares the server cursor with the local acknowledgement.
pub fn classify_cursor(cursor: u64, local_ack: u64) -> CursorAction {
    if cursor == local_ack {
        CursorAction::Ignore
    } else {
        CursorAction::Advance(cursor)
    }
}

/// [`classify_cursor`] for a `GetCursor` response, where an absent cursor means
/// "this agent never delivered a window" and therefore advances nothing.
pub fn classify_cursor_response(response: &pb::GetCursorResponse, local_ack: u64) -> CursorAction {
    match response.last_window_id {
        None => CursorAction::Ignore,
        Some(cursor) => classify_cursor(cursor, local_ack),
    }
}

/// What to do with a batch the control plane refused as `batch_too_large`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchSplit {
    /// Send only the first `keep` windows; the rest stay on the spool and are
    /// re-read from it, so nothing is duplicated or dropped.
    Prefix(usize),
    /// One window alone is over the byte budget; it cannot be split any
    /// further and is treated like `report.malformed`.
    WindowTooLarge { window_id: u64 },
}

/// Picks the next, smaller request from `windows` (§6.2).
///
/// The window count is halved first — many small windows are the usual reason a
/// batch is too large, and a contiguous prefix keeps the spool's ascending order
/// intact — and only then is the prefix shrunk further to respect the encoded
/// byte budget.
pub fn plan_batch_split(windows: &[pb::WindowReport], byte_budget: usize) -> BatchSplit {
    assert!(!windows.is_empty(), "a split needs at least one window");
    let fits = |slice: &[pb::WindowReport]| -> bool {
        slice
            .iter()
            .map(|window| window.encoded_len())
            .sum::<usize>()
            <= byte_budget
    };
    if windows.len() == 1 {
        return if fits(windows) {
            BatchSplit::Prefix(1)
        } else {
            BatchSplit::WindowTooLarge {
                window_id: windows[0].window_id,
            }
        };
    }
    let mut keep = windows.len() / 2;
    while keep > 1 && !fits(&windows[..keep]) {
        keep /= 2;
    }
    if !fits(&windows[..keep]) {
        return BatchSplit::WindowTooLarge {
            window_id: windows[0].window_id,
        };
    }
    BatchSplit::Prefix(keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(status: tonic::Code) -> ClientError {
        ClientError::Transport {
            status,
            code: None,
            retry_after: None,
            message: String::new(),
        }
    }

    fn coded(status: tonic::Code, code: ServerErrorCode) -> ClientError {
        ClientError::Transport {
            status,
            code: Some(code),
            retry_after: None,
            message: String::new(),
        }
    }

    fn fatal(code: ServerErrorCode) -> ClientError {
        ClientError::Fatal {
            code,
            message: String::new(),
        }
    }

    fn ok(accepted: u32, duplicates: u32, rejected: u32, last: u64) -> pb::ReportWindowsResponse {
        pb::ReportWindowsResponse {
            accepted,
            duplicates,
            rejected,
            rejected_windows: Vec::new(),
            last_window_id: last,
            server_time: None,
        }
    }

    fn window(window_id: u64) -> pb::WindowReport {
        pb::WindowReport {
            window_id,
            window_ms: 1_000,
            complete: true,
            window_start: None,
            // No aggregate rows, so the metadata is only carried for wire shape.
            config_version: 0,
            src_prefix_v4_bits: 32,
            src_prefix_v6_bits: 128,
            aggregates: Vec::new(),
            samples: Vec::new(),
            truncated: false,
        }
    }

    fn outcome(
        result: Result<pb::ReportWindowsResponse, ClientError>,
        submitted: usize,
    ) -> ReportOutcome {
        classify_report_result(submitted, &result)
    }

    #[test]
    fn a_fully_accounted_batch_is_ok() {
        assert_eq!(
            outcome(Ok(ok(2, 1, 1, 9)), 4),
            ReportOutcome::Ok {
                accepted: 2,
                duplicates: 1,
                rejected: 1,
                last_window_id: Some(9),
            }
        );
    }

    #[test]
    fn a_batch_the_server_did_not_account_for_is_inconsistent() {
        assert_eq!(
            outcome(Ok(ok(1, 0, 0, 5)), 2),
            ReportOutcome::Inconsistent {
                accounted: 1,
                submitted: 2,
            }
        );
        // Too many, not just too few, is equally untrustworthy.
        assert_eq!(
            outcome(Ok(ok(2, 0, 0, 5)), 1),
            ReportOutcome::Inconsistent {
                accounted: 2,
                submitted: 1,
            }
        );
    }

    #[test]
    fn transient_statuses_are_retried_without_a_limit() {
        for status in [
            tonic::Code::Unavailable,
            tonic::Code::DeadlineExceeded,
            tonic::Code::ResourceExhausted,
        ] {
            assert_eq!(
                outcome(Err(transport(status)), 1),
                ReportOutcome::Retryable { internal: false },
                "{status:?} is retryable per §12.1"
            );
        }
    }

    #[test]
    fn internal_is_retried_with_a_limit() {
        assert_eq!(
            outcome(Err(transport(tonic::Code::Internal)), 1),
            ReportOutcome::Retryable { internal: true }
        );
    }

    #[test]
    fn server_busy_and_server_error_are_retried() {
        for code in [ServerErrorCode::ServerBusy, ServerErrorCode::ServerError] {
            assert_eq!(
                outcome(Err(coded(tonic::Code::ResourceExhausted, code)), 1),
                ReportOutcome::Retryable { internal: false },
                "{code} is transient by contract"
            );
        }
    }

    #[test]
    fn batch_too_large_asks_for_a_split() {
        for code in [
            ServerErrorCode::ReportBatchTooLarge,
            ServerErrorCode::RequestTooLarge,
        ] {
            assert_eq!(
                outcome(Err(coded(tonic::Code::ResourceExhausted, code)), 8),
                ReportOutcome::BatchTooLarge,
                "{code} means \"send fewer windows\""
            );
        }
    }

    #[test]
    fn report_malformed_is_not_retried() {
        assert_eq!(
            outcome(
                Err(coded(
                    tonic::Code::InvalidArgument,
                    ServerErrorCode::ReportMalformed
                )),
                2
            ),
            ReportOutcome::Malformed
        );
        // The code wins even under a status that would otherwise be retried.
        assert_eq!(
            outcome(
                Err(coded(
                    tonic::Code::Unavailable,
                    ServerErrorCode::ReportMalformed
                )),
                2
            ),
            ReportOutcome::Malformed
        );
    }

    #[test]
    fn authentication_and_revocation_are_fatal() {
        for code in [
            ServerErrorCode::AgentUnauthenticated,
            ServerErrorCode::AgentIdentityMismatch,
            ServerErrorCode::AgentNotRegistered,
            ServerErrorCode::AgentRevoked,
        ] {
            assert_eq!(
                outcome(Err(coded(tonic::Code::Unauthenticated, code)), 1),
                ReportOutcome::AuthFatal,
                "{code} must stop the reporter"
            );
        }
        assert_eq!(
            outcome(Err(transport(tonic::Code::PermissionDenied)), 1),
            ReportOutcome::AuthFatal
        );
        assert_eq!(
            outcome(Err(fatal(ServerErrorCode::AgentNotRegistered)), 1),
            ReportOutcome::AuthFatal
        );
    }

    #[test]
    fn unknown_failures_are_recognised_as_unknown() {
        assert_eq!(
            outcome(Err(transport(tonic::Code::Unknown)), 1),
            ReportOutcome::Unknown
        );
        assert_eq!(
            outcome(Err(transport(tonic::Code::InvalidArgument)), 1),
            ReportOutcome::Unknown
        );
        assert_eq!(
            outcome(Err(transport(tonic::Code::Aborted)), 1),
            ReportOutcome::Unknown
        );
    }

    #[test]
    fn the_cursor_is_server_authoritative_even_backwards() {
        assert_eq!(classify_cursor(5, 5), CursorAction::Ignore);
        assert_eq!(classify_cursor(6, 5), CursorAction::Advance(6));
        // §6.4 #7: a database rollback lowers the cursor; that is not stale.
        assert_eq!(classify_cursor(3, 5), CursorAction::Advance(3));
    }

    #[test]
    fn an_absent_cursor_advances_nothing() {
        let absent = pb::GetCursorResponse {
            last_window_id: None,
            server_time: None,
        };
        assert_eq!(classify_cursor_response(&absent, 7), CursorAction::Ignore);
        let present = pb::GetCursorResponse {
            last_window_id: Some(2),
            server_time: None,
        };
        assert_eq!(
            classify_cursor_response(&present, 7),
            CursorAction::Advance(2)
        );
    }

    #[test]
    fn a_single_window_that_fits_is_sent_alone() {
        assert_eq!(plan_batch_split(&[window(1)], 4_096), BatchSplit::Prefix(1));
    }

    #[test]
    fn a_single_window_over_the_budget_cannot_be_split() {
        assert_eq!(
            plan_batch_split(&[window(7)], 1),
            BatchSplit::WindowTooLarge { window_id: 7 }
        );
    }

    #[test]
    fn a_large_batch_is_halved() {
        let windows: Vec<_> = (0..8).map(window).collect();
        assert_eq!(plan_batch_split(&windows, 1 << 20), BatchSplit::Prefix(4));
        // Two windows halve to one.
        assert_eq!(
            plan_batch_split(&windows[..2], 1 << 20),
            BatchSplit::Prefix(1)
        );
    }

    #[test]
    fn shrinking_by_encoded_length_stops_at_a_prefix_that_fits() {
        let windows: Vec<_> = (0..8).map(window).collect();
        let each = window(1).encoded_len();
        // Room for three windows: halving twice is needed (4 > 3).
        assert_eq!(
            plan_batch_split(&windows, each * 3),
            BatchSplit::Prefix(2),
            "the prefix is shrunk until it fits the byte budget"
        );
    }

    #[test]
    fn a_prefix_whose_first_window_is_too_large_is_reported() {
        let windows = vec![window(1), window(2)];
        assert_eq!(
            plan_batch_split(&windows, 1),
            BatchSplit::WindowTooLarge { window_id: 1 }
        );
    }
}
