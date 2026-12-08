//! E8-4 D9: the boot epoch is what makes `window_id` unique across reboots.
//!
//! The spool header stores `epoch<<40 | monotonic id`, the persisted
//! `<state-dir>/epoch.json` remembers the epoch of the current boot, and the
//! startup bootstrap resolves the next epoch from three independent hints (the
//! state file, the control-plane cursor and the spool headers).  These tests
//! exercise the recovery rules of §3 and the scan rules of §5 without any
//! privileges: the disk spool is the only dependency.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use agent::{
    epoch::{
        self, EpochError, EpochInputs, EpochState, EpochStateMeta, MAX_EPOCH, epoch_of,
        read_epoch_state, resolve_epoch, wire_window_id, write_epoch_state,
    },
    mock::window_report,
    spool::{DiskSpool, LegacyPolicy, Spool, SpoolConfig, SpoolIdentity},
};
use prost::Message as _;

const WINDOW_MS: u32 = 1_000;
const STATE_FILE: &str = epoch::EPOCH_STATE_FILE;

/// A directory removed at the end of the test. The workspace does not depend on
/// `tempfile`, and one directory per case keeps concurrent tests isolated.
struct TempDir(PathBuf);

impl TempDir {
    fn new(case: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "probe-agent-e84-{}-{case}-{sequence}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create the test's directory");
        Self(path)
    }

    fn spool_dir(&self) -> PathBuf {
        self.0.join("spool")
    }

    fn state_dir(&self) -> PathBuf {
        self.0.join("state")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn window(window_id: u64) -> agent::pb::WindowReport {
    window_report(window_id, WINDOW_MS)
}

fn window_ids(windows: &[agent::pb::WindowReport]) -> Vec<u64> {
    windows.iter().map(|window| window.window_id).collect()
}

fn open_spool(dir: &Path, os_boot_id: Option<&str>, run_epoch: u64) -> DiskSpool {
    DiskSpool::open(
        SpoolConfig::new(dir),
        SpoolIdentity::new(os_boot_id, run_epoch),
    )
    .expect("open the disk spool")
}

fn open_spool_with_legacy(
    dir: &Path,
    os_boot_id: Option<&str>,
    run_epoch: u64,
    legacy: LegacyPolicy,
) -> DiskSpool {
    let config = SpoolConfig {
        legacy,
        ..SpoolConfig::new(dir)
    };
    DiskSpool::open(config, SpoolIdentity::new(os_boot_id, run_epoch)).expect("open the disk spool")
}

fn state(machine_id: &str, os_boot_id: &str, epoch: u64) -> EpochState {
    EpochState::new(
        EpochStateMeta {
            machine_id,
            os_boot_id: Some(os_boot_id),
        },
        epoch,
    )
}

fn resolve(
    state: Option<&EpochState>,
    current_os_boot_id: Option<&str>,
    machine_id: &str,
    cursor: Option<u64>,
    spool_max_epoch: Option<u64>,
) -> Result<u64, EpochError> {
    resolve_epoch(&EpochInputs {
        state,
        current_os_boot_id,
        machine_id,
        cursor,
        spool_max_epoch,
    })
}

#[test]
fn a_legacy_window_is_claimed_unchanged_by_default() {
    let dir = TempDir::new("legacy-claim");
    let spool_dir = dir.spool_dir();
    std::fs::create_dir_all(&spool_dir).expect("create the spool dir");
    // An E8-3 window: header epoch 0, a bare monotonic id.  Claiming it means
    // delivering it as-is, not restamping it with the current epoch.
    let legacy = window(3);
    write_raw_window(&spool_dir, &boot_hash_of(Some("boot-a")), 0, &legacy);
    let spool = open_spool(&spool_dir, Some("boot-a"), 1);

    assert_eq!(spool.stats().windows, 1);
    assert_eq!(spool.stats().quarantined_total, 0);
    let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
    assert_eq!(window_ids(&batch), vec![3]);
}

#[test]
fn legacy_windows_can_be_quarantined_instead() {
    let dir = TempDir::new("legacy-quarantine");
    let spool_dir = dir.spool_dir();
    std::fs::create_dir_all(&spool_dir).expect("create the spool dir");
    let legacy = window(3);
    write_raw_window(&spool_dir, &boot_hash_of(Some("boot-a")), 0, &legacy);
    let spool = open_spool_with_legacy(&spool_dir, Some("boot-a"), 1, LegacyPolicy::Quarantine);

    assert_eq!(spool.stats().windows, 0);
    assert_eq!(spool.stats().quarantined_total, 1);
    assert!(
        spool
            .oldest_batch(10, 1 << 20)
            .expect("read batch")
            .is_empty()
    );
}

#[test]
fn a_window_from_a_later_epoch_is_quarantined() {
    let dir = TempDir::new("later-epoch");
    let spool_dir = dir.spool_dir();
    // A run under epoch 2 wrote this window; the next run resolved epoch 1, so
    // it must not claim a window that is not its own.
    let spool = open_spool(&spool_dir, Some("boot-a"), 2);
    spool.commit(&window(4), &[], false).expect("commit");
    drop(spool);

    let spool = open_spool(&spool_dir, Some("boot-a"), 1);
    assert_eq!(spool.stats().windows, 0);
    assert_eq!(spool.stats().quarantined_total, 1);
}

#[test]
fn a_window_from_another_boot_is_quarantined() {
    let dir = TempDir::new("other-boot");
    let spool_dir = dir.spool_dir();
    let spool = open_spool(&spool_dir, Some("boot-a"), 1);
    spool.commit(&window(1), &[], false).expect("commit");
    drop(spool);

    // Same epoch number, different OS boot: the boot hash decides.
    let spool = open_spool(&spool_dir, Some("boot-b"), 2);
    assert_eq!(spool.stats().windows, 0);
    assert_eq!(spool.stats().quarantined_total, 1);
}

#[test]
fn the_same_boot_and_epoch_resume_the_spool() {
    let dir = TempDir::new("resume");
    let spool_dir = dir.spool_dir();
    let spool = open_spool(&spool_dir, Some("boot-a"), 1);
    spool.commit(&window(1), &[], false).expect("commit");
    spool.commit(&window(2), &[], false).expect("commit");
    drop(spool);

    let spool = open_spool(&spool_dir, Some("boot-a"), 1);
    assert_eq!(spool.stats().windows, 2);
    assert_eq!(spool.stats().quarantined_total, 0);
    let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
    assert_eq!(window_ids(&batch), vec![1, 2]);
}

#[test]
fn the_header_stores_the_wire_id_not_the_bare_epoch() {
    let dir = TempDir::new("header-wire");
    let spool_dir = dir.spool_dir();
    let spool = open_spool(&spool_dir, Some("boot-a"), 3);
    spool.commit(&window(7), &[], false).expect("commit");
    drop(spool);

    // §4: the header carries `epoch<<40 | monotonic id`, so the epoch is
    // readable from the file alone.
    assert_eq!(
        agent::spool::scan_max_epoch(&spool_dir).expect("scan"),
        Some(3)
    );
    let bytes = std::fs::read(spool_dir.join(format!("w{:020}.agg", 7))).expect("read header");
    let wire = u64::from_le_bytes(bytes[26..34].try_into().expect("8 bytes"));
    assert_eq!(wire, wire_window_id(3, 7));
    assert_eq!(epoch_of(wire), 3);
}

#[test]
fn a_wiped_spool_does_not_reset_the_epoch() {
    let dir = TempDir::new("wiped-spool");
    let spool_dir = dir.spool_dir();
    let state_dir = dir.state_dir();
    let boot = state("machine-1", "boot-a", 7);
    write_epoch_state(&state_dir, &boot).expect("persist the epoch");
    let spool = open_spool(&spool_dir, Some("boot-a"), 7);
    spool.commit(&window(1), &[], false).expect("commit");
    drop(spool);
    std::fs::remove_dir_all(&spool_dir).expect("wipe the spool");

    // §6.4 #19: the epoch lives in the state directory, not in the spool.
    let persisted = read_epoch_state(&state_dir).expect("read the persisted state");
    assert_eq!(
        resolve(
            Some(&persisted),
            Some("boot-a"),
            "machine-1",
            None,
            agent::spool::scan_max_epoch(&spool_dir).expect("scan")
        )
        .expect("the epoch is unchanged"),
        7
    );
}

#[test]
fn a_lost_state_file_recovers_the_epoch_from_the_spool_headers() {
    let dir = TempDir::new("lost-state");
    let spool_dir = dir.spool_dir();
    let spool = open_spool(&spool_dir, Some("boot-a"), 3);
    spool.commit(&window(1), &[], false).expect("commit");
    drop(spool);

    // §6.4 #21: no epoch.json and no network, but the spool knows the highest
    // epoch it holds, so the next run uses the following one.
    let max = agent::spool::scan_max_epoch(&spool_dir)
        .expect("scan")
        .expect("the spool has a header");
    assert_eq!(max, 3);
    assert_eq!(
        resolve(None, Some("boot-b"), "machine-1", None, Some(max))
            .expect("recover from the spool"),
        4
    );
}

#[test]
fn no_state_and_no_cursor_fails_closed() {
    let dir = TempDir::new("fail-closed");
    let error = resolve(
        None,
        Some("boot-a"),
        "machine-1",
        None,
        agent::spool::scan_max_epoch(&dir.spool_dir()).expect("scan"),
    )
    .expect_err("a first start without any hint must refuse to invent an epoch");
    assert_eq!(error, EpochError::NoStateNoCursor);
    assert!(
        error.to_string().contains(STATE_FILE),
        "the message must name the state file: {error}"
    );
}

#[test]
fn a_reboot_uses_the_next_epoch_and_quarantines_the_previous_boot() {
    let dir = TempDir::new("reboot");
    let spool_dir = dir.spool_dir();
    let state_dir = dir.state_dir();

    // Boot A: epoch 1, two windows acknowledged nothing yet.
    let first = state("machine-1", "boot-a", 1);
    write_epoch_state(&state_dir, &first).expect("persist the first epoch");
    let spool = open_spool(&spool_dir, Some("boot-a"), 1);
    spool.commit(&window(1), &[], false).expect("commit");
    spool.commit(&window(2), &[], false).expect("commit");
    drop(spool);

    // Boot B: the OS boot id changed, so the epoch must advance (§3).
    let persisted = read_epoch_state(&state_dir).expect("read the persisted state");
    let next = resolve(
        Some(&persisted),
        Some("boot-b"),
        "machine-1",
        None,
        agent::spool::scan_max_epoch(&spool_dir).expect("scan"),
    )
    .expect("resolve the next epoch");
    assert_eq!(next, 2, "a different boot id bumps the epoch");

    let second = state("machine-1", "boot-b", next);
    write_epoch_state(&state_dir, &second).expect("persist the next epoch");
    let spool = open_spool(&spool_dir, Some("boot-b"), next);
    assert_eq!(
        spool.stats().quarantined_total,
        2,
        "windows of the previous boot are not claimed by the new epoch"
    );
    assert_eq!(spool.stats().windows, 0);

    // And the same boot now resumes epoch 2 without another bump.
    drop(spool);
    let persisted = read_epoch_state(&state_dir).expect("read the persisted state");
    assert_eq!(
        resolve(
            Some(&persisted),
            Some("boot-b"),
            "machine-1",
            None,
            agent::spool::scan_max_epoch(&spool_dir).expect("scan")
        )
        .expect("a reboot that already bumped the epoch keeps it"),
        2
    );
}

#[test]
fn an_epoch_at_the_limit_is_reused_but_never_exceeded() {
    let at_limit = state("machine-1", "boot-a", MAX_EPOCH);
    assert_eq!(
        resolve(Some(&at_limit), Some("boot-a"), "machine-1", None, None).expect("reuse"),
        MAX_EPOCH
    );
    let next_boot = resolve(Some(&at_limit), Some("boot-b"), "machine-1", None, None);
    assert_eq!(next_boot, Err(EpochError::Exhausted));
}

#[test]
fn the_wire_id_round_trips_through_a_commit() {
    let dir = TempDir::new("round-trip");
    let spool_dir = dir.spool_dir();
    let spool = open_spool(&spool_dir, Some("boot-a"), 5);
    spool.commit(&window(9), &[], false).expect("commit");
    drop(spool);

    // The spool index is keyed by the monotonic id so the reporter can join
    // samples; the header carries the epoch.
    let spool = open_spool(&spool_dir, Some("boot-a"), 5);
    let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
    assert_eq!(window_ids(&batch), vec![9]);
    assert_eq!(
        agent::spool::scan_max_epoch(&spool_dir).expect("scan"),
        Some(5)
    );
}

fn boot_hash_of(os_boot_id: Option<&str>) -> [u8; 16] {
    agent::spool::boot_hash_for(os_boot_id)
}

/// Aggregate header magic and layout, mirrored from `agent/src/spool.rs`:
/// magic(8) version(1) flags(1) boot_hash(16) epoch(8) window_id(8)
/// window_ms(4) aggregate_len(4), then the protobuf `WindowReport`.
const AGG_MAGIC: &[u8; 8] = b"PRSPAGG1";
/// Mirrors `agent/src/spool.rs` `VERSION`.  The legacy fixtures below vary the
/// header epoch, not the spill payload format, so they always write the current
/// version; an older format version is rejected as unsupported.
const AGG_VERSION: u8 = 2;
const FLAG_COMPLETE: u8 = 1;

/// Writes an aggregate file with an explicit header epoch, bypassing the commit
/// path: this is how a window written by an older agent version looks.
fn write_raw_window(
    dir: &Path,
    boot: &[u8; 16],
    header_epoch: u64,
    window: &agent::pb::WindowReport,
) {
    let payload = window.encode_to_vec();
    let mut bytes = Vec::with_capacity(50 + payload.len());
    bytes.extend_from_slice(AGG_MAGIC);
    bytes.push(AGG_VERSION);
    bytes.push(FLAG_COMPLETE);
    bytes.extend_from_slice(boot);
    bytes.extend_from_slice(&header_epoch.to_le_bytes());
    bytes.extend_from_slice(&window.window_id.to_le_bytes());
    bytes.extend_from_slice(&window.window_ms.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&payload);
    std::fs::write(dir.join(format!("w{:020}.agg", window.window_id)), bytes)
        .expect("write the raw window");
}
