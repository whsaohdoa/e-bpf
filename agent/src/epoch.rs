//! Boot epoch persistence and wire window ids (E8-4, design §3 D9, §4.2, §6.4
//! #1/#2/#19/#21).
//!
//! The kernel and the pipeline count windows from zero in the current boot.  A
//! host reboot would restart that sequence and the control plane would reject
//! the fresh window ids as `window_too_old`.  Every reported window id therefore
//! carries a persistent boot epoch in its high 24 bits:
//!
//! ```text
//! wire_window_id = epoch << 40 | mono_window_id
//! ```
//!
//! The epoch is stored in `<state-dir>/epoch.json`, deliberately outside the
//! spool directory: operators may wipe the spool, and that must not reset the
//! window numbering (§6.4 #19).  The file is written atomically
//! (`tmp + fsync + rename + fsync(dir)`), and the epoch is only bumped when the
//! host boot id or the machine id changed, or when the state is missing and a
//! cursor/spool hint is available (contract §5.5.1).

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use log::warn;
use serde::{Deserialize, Serialize};

/// Bits reserved for the monotonic per-boot window counter.
pub const MONO_BITS: u32 = 40;
/// Mask of the monotonic half of a wire window id.
pub const MONO_MASK: u64 = (1u64 << MONO_BITS) - 1;
/// Highest epoch that fits the 24-bit high half of a wire window id.
pub const MAX_EPOCH: u64 = (1u64 << 23) - 1;
/// Bit offset of the epoch in a wire window id.
pub const EPOCH_SHIFT: u32 = MONO_BITS;
/// Layout version of `epoch.json`; an unknown version is treated as missing.
pub const EPOCH_STATE_VERSION: u32 = 1;
/// File name of the epoch state inside the state directory.
pub const EPOCH_STATE_FILE: &str = "epoch.json";

/// Combines a boot epoch and a per-boot monotonic window id into a wire id.
pub fn wire_window_id(epoch: u64, mono_window: u64) -> u64 {
    debug_assert!(epoch <= MAX_EPOCH, "epoch {epoch} does not fit 24 bits");
    (epoch << EPOCH_SHIFT) | (mono_window & MONO_MASK)
}

/// Extracts the per-boot monotonic window id from a wire id.
pub fn mono_window_of(wire: u64) -> u64 {
    wire & MONO_MASK
}

/// Extracts the boot epoch from a wire id.
pub fn epoch_of(wire: u64) -> u64 {
    wire >> EPOCH_SHIFT
}

/// Nanosecond start of a wire window, computed from its monotonic part so the
/// shift cannot overflow the `u64` (§4.2: display/time arithmetic uses `mono`).
pub fn window_start_ns(wire: u64, window_ns: u64) -> u64 {
    mono_window_of(wire).saturating_mul(window_ns)
}

/// Why a new epoch cannot be derived (contract §5.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochError {
    /// No state, no cursor and no spool header: offline first start.
    ///
    /// Any epoch would be a guess, and a wrong guess either collides with data
    /// already accepted or makes the whole backlog `window_too_old`, so the
    /// agent refuses to start (§6.4 #19/#21).
    NoStateNoCursor,
    /// Every hint is already at [`MAX_EPOCH`]; the 24-bit field is exhausted.
    Exhausted,
}

impl fmt::Display for EpochError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoStateNoCursor => write!(
                f,
                "cannot determine a boot epoch: there is no epoch state, no cursor and no spool \
                 header; restore <state-dir>/{EPOCH_STATE_FILE} or start the agent with the \
                 control plane reachable, then retry"
            ),
            Self::Exhausted => write!(
                f,
                "boot epoch space is exhausted ({} is the maximum); verify \
                 <state-dir>/{EPOCH_STATE_FILE} and the control plane cursor",
                MAX_EPOCH
            ),
        }
    }
}

impl std::error::Error for EpochError {}

/// The persisted epoch (`<state-dir>/epoch.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochState {
    /// Layout version; see [`EPOCH_STATE_VERSION`].
    pub version: u32,
    /// Machine identity the epoch was minted for (contract §5.1).
    pub machine_id: String,
    /// Host boot id the epoch was minted for (`/proc/sys/kernel/random/boot_id`).
    pub os_boot_id: String,
    /// The current boot epoch, always `1..=MAX_EPOCH`.
    pub epoch: u64,
    /// Wall-clock time of the write, diagnostics only.
    pub written_unix_ns: u64,
}

/// Identifies the context an epoch was minted for.
pub struct EpochStateMeta<'a> {
    /// `--machine-id` (or its fallback).
    pub machine_id: &'a str,
    /// Current host boot id, if readable.
    pub os_boot_id: Option<&'a str>,
}

impl EpochState {
    /// Builds a state for the current context.
    pub fn new(meta: EpochStateMeta<'_>, epoch: u64) -> Self {
        Self {
            version: EPOCH_STATE_VERSION,
            machine_id: meta.machine_id.to_owned(),
            os_boot_id: meta.os_boot_id.unwrap_or_default().to_owned(),
            epoch,
            written_unix_ns: unix_now_ns(),
        }
    }
}

/// Reads `epoch.json`, treating "missing" and "unparsable" the same way.
///
/// A missing file returns `None`; a read error other than "not found", a JSON
/// parse error and an unknown `version` all log a warning and return `None` as
/// well, because §6.4 #21 says a lost/corrupt state is recomputed from the
/// hints rather than blocking the agent.  A *parsed* state whose `epoch` is out
/// of range is a different failure: [`validate_epoch_state`] must reject it, so
/// an impossible value can never be silently replaced by a reshuffled one.
pub fn read_epoch_state(dir: &Path) -> Option<EpochState> {
    let path = dir.join(EPOCH_STATE_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(
                "cannot read the boot epoch state {}: {error}; recomputing it",
                path.display()
            );
            return None;
        }
    };
    let state: EpochState = match serde_json::from_slice(&bytes) {
        Ok(state) => state,
        Err(error) => {
            warn!(
                "ignoring the unparsable boot epoch state {}: {error}; recomputing it",
                path.display()
            );
            return None;
        }
    };
    if state.version != EPOCH_STATE_VERSION {
        warn!(
            "ignoring the boot epoch state {}: version {} is not {EPOCH_STATE_VERSION}; \
             recomputing it",
            path.display(),
            state.version
        );
        return None;
    }
    Some(state)
}

/// Rejects a parsed epoch that cannot be trusted.
///
/// §6.4 #21: an `epoch` of zero or one above [`MAX_EPOCH`] means the file was
/// tampered with or written by a buggy version.  Silently recomputing would
/// mint a *different* epoch and could renumber windows that were already
/// accepted, so the caller must fail closed instead.  The message is returned
/// as a plain string because this is a startup-validation failure, not a
/// `resolve_epoch` outcome.
pub fn validate_epoch_state(state: &EpochState) -> Result<(), String> {
    if state.epoch == 0 || state.epoch > MAX_EPOCH {
        return Err(format!(
            "invalid epoch {} in <state-dir>/{EPOCH_STATE_FILE}: the value must be in \
             1..={MAX_EPOCH}; restore a valid epoch.json (or move the state directory aside \
             only after confirming the spool can be discarded), then retry",
            state.epoch
        ));
    }
    Ok(())
}

/// Atomically writes `state` as `<dir>/epoch.json`.
///
/// The write is `tmp + fsync + rename + fsync(dir)`: after the syscall returns,
/// a crash either keeps the old file or exposes the new one, never a torn mix.
/// The directory is created when missing, so a fresh state-dir works.
pub fn write_epoch_state(dir: &Path, state: &EpochState) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let path = dir.join(EPOCH_STATE_FILE);
    let temporary = dir.join(format!("{EPOCH_STATE_FILE}.tmp"));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, &path)?;
    sync_dir(dir)
}

/// `fsync`s a directory so a rename inside it is durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Reads the host boot id (`/proc/sys/kernel/random/boot_id`).
///
/// `None` on non-Linux hosts, in restricted sandboxes and on any read error;
/// the caller then treats the boot as unknown (never as "unchanged", §5).
pub fn read_os_boot_id() -> Option<String> {
    let text = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot_id = text.trim();
    if boot_id.is_empty() {
        None
    } else {
        Some(boot_id.to_owned())
    }
}

/// Hostname fallback for the machine id (`/proc`, then `$HOSTNAME`).
pub fn hostname_or_unknown() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|text| text.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown-host".to_owned())
}

/// Wall-clock nanoseconds since the Unix epoch, saturating at `u64::MAX`.
pub fn unix_now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Everything [`resolve_epoch`] needs to decide the next epoch.
pub struct EpochInputs<'a> {
    /// The persisted state, if any.
    pub state: Option<&'a EpochState>,
    /// The current host boot id.
    pub current_os_boot_id: Option<&'a str>,
    /// The machine id of this process.
    pub machine_id: &'a str,
    /// The control plane cursor (`GetCursor`), if reachable.
    pub cursor: Option<u64>,
    /// Highest epoch found in existing spool headers, if any.
    pub spool_max_epoch: Option<u64>,
}

/// Whether the persisted state still describes this boot: same non-empty OS
/// boot id and the same machine id.
///
/// The startup path uses this to decide whether probing the control plane is
/// necessary at all: the state alone can answer, so an offline start with an
/// intact `epoch.json` needs no network.
pub fn reuses_state(
    state: Option<&EpochState>,
    current_os_boot_id: Option<&str>,
    machine_id: &str,
) -> bool {
    let Some(state) = state else {
        return false;
    };
    let same_boot = match (current_os_boot_id, state.os_boot_id.as_str()) {
        (Some(current), persisted) => current == persisted && !persisted.is_empty(),
        (None, _) => false,
    };
    same_boot && machine_id == state.machine_id
}

/// Decides the epoch for this run (§3 of the interface contract).
///
/// 1. Same boot id and same machine id as the persisted state: reuse the epoch,
///    no matter what the cursor or the spool say.
/// 2. Otherwise take the maximum of every available hint and add one; a missing
///    state with a cursor (even zero) starts at 1.  With no hint at all the
///    agent fails closed instead of guessing.
pub fn resolve_epoch(inputs: &EpochInputs<'_>) -> Result<u64, EpochError> {
    if reuses_state(inputs.state, inputs.current_os_boot_id, inputs.machine_id) {
        return Ok(inputs.state.expect("reuses_state implies Some").epoch);
    }

    let mut base = 0u64;
    let mut any_hint = false;
    if let Some(state) = inputs.state {
        any_hint = true;
        base = base.max(state.epoch);
    }
    if let Some(cursor) = inputs.cursor {
        any_hint = true;
        base = base.max(epoch_of(cursor));
    }
    if let Some(spool_max_epoch) = inputs.spool_max_epoch {
        any_hint = true;
        base = base.max(spool_max_epoch);
    }
    if !any_hint {
        return Err(EpochError::NoStateNoCursor);
    }
    if base >= MAX_EPOCH {
        return Err(EpochError::Exhausted);
    }
    Ok(base + 1)
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;

    /// A directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "probe-agent-epoch-{}-{name}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create the temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn state(epoch: u64, boot: &str, machine: &str) -> EpochState {
        EpochState {
            version: EPOCH_STATE_VERSION,
            machine_id: machine.to_owned(),
            os_boot_id: boot.to_owned(),
            epoch,
            written_unix_ns: 0,
        }
    }

    fn resolve(
        state: Option<&EpochState>,
        boot: Option<&str>,
        machine: &str,
        cursor: Option<u64>,
        spool_max: Option<u64>,
    ) -> Result<u64, EpochError> {
        resolve_epoch(&EpochInputs {
            state,
            current_os_boot_id: boot,
            machine_id: machine,
            cursor,
            spool_max_epoch: spool_max,
        })
    }

    #[test]
    fn wire_encoding_round_trips_and_masks_the_mono_part() {
        let wire = wire_window_id(7, 42);
        assert_eq!(wire, (7 << 40) | 42);
        assert_eq!(epoch_of(wire), 7);
        assert_eq!(mono_window_of(wire), 42);
        // A mono value with bits above the mask is truncated, never allowed to
        // leak into the epoch.
        assert_eq!(mono_window_of(wire_window_id(3, u64::MAX)), MONO_MASK);
        assert_eq!(epoch_of(wire_window_id(3, u64::MAX)), 3);
        assert_eq!(window_start_ns(wire_window_id(2, 5), 1_000), 5_000);
        // The mono-part multiplication is overflow-safe.
        assert_eq!(window_start_ns(MONO_MASK, u64::MAX), u64::MAX);
    }

    #[test]
    fn resolve_reuses_the_epoch_for_the_same_boot_and_machine() {
        let s = state(5, "boot-a", "machine-1");
        assert_eq!(
            resolve(Some(&s), Some("boot-a"), "machine-1", Some(999), Some(9)),
            Ok(5)
        );
    }

    #[test]
    fn resolve_bumps_the_epoch_when_the_boot_id_changed() {
        let s = state(5, "boot-a", "machine-1");
        assert_eq!(
            resolve(Some(&s), Some("boot-b"), "machine-1", None, None),
            Ok(6)
        );
    }

    #[test]
    fn resolve_bumps_the_epoch_when_the_machine_id_changed() {
        let s = state(5, "boot-a", "machine-1");
        assert_eq!(
            resolve(Some(&s), Some("boot-a"), "machine-2", None, None),
            Ok(6)
        );
    }

    #[test]
    fn an_unknown_boot_id_never_reuses_the_state() {
        let s = state(5, "boot-a", "machine-1");
        assert_eq!(resolve(Some(&s), None, "machine-1", None, None), Ok(6));
    }

    #[test]
    fn resolve_uses_the_cursor_epoch_when_the_state_is_missing() {
        // A cursor of `(4 << 40) | 123` says epoch 4 was already accepted.
        let cursor = wire_window_id(4, 123);
        assert_eq!(
            resolve(None, Some("boot-a"), "machine-1", Some(cursor), None),
            Ok(5)
        );
    }

    #[test]
    fn a_zero_cursor_means_the_first_epoch() {
        assert_eq!(
            resolve(None, Some("boot-a"), "machine-1", Some(0), None),
            Ok(1)
        );
    }

    #[test]
    fn resolve_uses_the_spool_after_an_offline_restart() {
        assert_eq!(resolve(None, None, "machine-1", None, Some(0)), Ok(1));
        assert_eq!(resolve(None, None, "machine-1", None, Some(7)), Ok(8));
    }

    #[test]
    fn resolve_takes_the_maximum_of_every_hint() {
        let s = state(3, "boot-a", "machine-1");
        assert_eq!(
            resolve(
                Some(&s),
                Some("boot-b"),
                "machine-1",
                Some(wire_window_id(6, 1)),
                Some(4)
            ),
            Ok(7),
            "the cursor (epoch 6) wins over the state (3) and the spool (4)"
        );
    }

    #[test]
    fn resolve_fails_closed_without_any_hint() {
        assert_eq!(
            resolve(None, None, "machine-1", None, None),
            Err(EpochError::NoStateNoCursor)
        );
    }

    #[test]
    fn resolve_refuses_to_overflow_the_epoch_field() {
        let at_limit = state(MAX_EPOCH, "boot-a", "machine-1");
        assert_eq!(
            resolve(Some(&at_limit), Some("boot-b"), "machine-1", None, None),
            Err(EpochError::Exhausted)
        );
        assert_eq!(
            resolve(
                None,
                None,
                "machine-1",
                Some(wire_window_id(MAX_EPOCH, 1)),
                None
            ),
            Err(EpochError::Exhausted)
        );
        assert_eq!(
            resolve(None, None, "machine-1", None, Some(MAX_EPOCH)),
            Err(EpochError::Exhausted)
        );
    }

    #[test]
    fn an_epoch_at_the_limit_can_still_be_reused() {
        let s = state(MAX_EPOCH, "boot-a", "machine-1");
        assert_eq!(
            resolve(Some(&s), Some("boot-a"), "machine-1", None, None),
            Ok(MAX_EPOCH)
        );
    }

    #[test]
    fn validate_rejects_impossible_persisted_epochs() {
        assert!(validate_epoch_state(&state(1, "boot-a", "machine-1")).is_ok());
        let zero = validate_epoch_state(&state(0, "boot-a", "machine-1"))
            .expect_err("epoch zero is outside the valid range");
        assert!(zero.contains("1..="), "unexpected message: {zero}");
        assert!(validate_epoch_state(&state(MAX_EPOCH + 1, "boot-a", "machine-1")).is_err());
    }

    #[test]
    fn epoch_state_round_trips_through_the_atomic_write() {
        let dir = TempDir::new("roundtrip");
        let written = state(9, "boot-a", "machine-1");
        write_epoch_state(dir.path(), &written).expect("write the state");
        assert_eq!(read_epoch_state(dir.path()), Some(written));
        // The temporary file must not survive a successful write.
        assert!(!dir.path().join(format!("{EPOCH_STATE_FILE}.tmp")).exists());
    }

    #[test]
    fn a_missing_state_file_is_not_an_error() {
        let dir = TempDir::new("missing");
        assert_eq!(read_epoch_state(dir.path()), None);
        assert_eq!(read_epoch_state(&dir.path().join("does-not-exist")), None);
    }

    #[test]
    fn a_corrupt_or_foreign_state_file_is_ignored() {
        let dir = TempDir::new("corrupt");
        std::fs::write(dir.path().join(EPOCH_STATE_FILE), b"{ not json").expect("write garbage");
        assert_eq!(read_epoch_state(dir.path()), None);

        let mut wrong_version = state(3, "boot-a", "machine-1");
        wrong_version.version = EPOCH_STATE_VERSION + 1;
        write_epoch_state(dir.path(), &wrong_version).expect("write the state");
        assert_eq!(read_epoch_state(dir.path()), None);
    }

    #[test]
    fn write_fails_instead_of_pretending_when_the_state_dir_is_a_file() {
        let dir = TempDir::new("blocked");
        let blocker = dir.path().join("state");
        std::fs::write(&blocker, b"x").expect("write the blocking file");
        let error = write_epoch_state(&blocker, &state(1, "boot-a", "machine-1"))
            .expect_err("a file cannot be used as the state directory");
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "unexpected error: {error}"
        );
    }

    #[test]
    fn written_unix_ns_is_recent() {
        let now = unix_now_ns();
        assert!(now > 1_700_000_000_000_000_000, "clock looks unset: {now}");
    }

    #[test]
    fn the_error_messages_are_actionable() {
        assert!(
            EpochError::NoStateNoCursor
                .to_string()
                .contains("epoch.json")
        );
        assert!(EpochError::Exhausted.to_string().contains("exhausted"));
    }
}
