//! Bounded, crash-safe window spool (E8-3).
//!
//! The data plane hands closed windows to [`ReportSink`][crate::report::ReportSink],
//! which commits them here; the reporter drains them towards the control plane.
//! The spool is the source of truth for "what still has to be reported", so a
//! process restart resumes from the same directory (D4/D5).
//!
//! On disk every window is two files:
//!
//! - `w<window_id:020>.agg`: self-sufficient metadata + protobuf-encoded
//!   aggregates. Its header carries `complete`, the tombstone bit and the
//!   window-level `samples_expected` flag, so evicting the sample file never
//!   requires rewriting this file.
//! - `w<window_id:020>.smp`: protobuf-encoded samples. Whole-file `unlink` is
//!   the O(1) eviction path; the reader infers "this window's samples are gone"
//!   from `samples_expected` in the `.agg` header.
//!
//! The commit point is the atomic `.agg` rename: the `.smp` file is written and
//! renamed first, then the `.agg` file. Readers only look at windows whose
//! `.agg` file exists, so a crash between the two renames leaves a harmless
//! orphan `.smp` that a later scan removes.
//!
//! Nothing here ever deletes an aggregate that the control plane has not
//! acknowledged unless the operator explicitly asks for `drop-oldest`; running
//! out of room degrades a *new* window to a tombstone instead (D5).

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, bail};
use prost::Message;
use sha2::{Digest, Sha256};

use crate::pb;

/// Magic prefix of an aggregate file. Bumped with `VERSION` on format changes.
const AGG_MAGIC: &[u8; 8] = b"PRSPAGG1";
/// Magic prefix of a sample file.
const SMP_MAGIC: &[u8; 8] = b"PRSPSMP1";
/// On-disk format version.
const VERSION: u8 = 1;
const FLAG_COMPLETE: u8 = 0b0000_0001;
const FLAG_TOMBSTONE: u8 = 0b0000_0010;
const FLAG_SAMPLES_EXPECTED: u8 = 0b0000_0100;
/// `magic + version + flags + boot_hash + epoch + window_id + window_ms + len`.
const AGG_HEADER_LEN: usize = 8 + 1 + 1 + 16 + 8 + 8 + 4 + 4;
/// `magic + version + window_id + count`.
const SMP_HEADER_LEN: usize = 8 + 1 + 8 + 4;
/// Upper bound for the dead-letter directory (E8-3 §5.2 #8).
pub const DEADLETTER_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Default cap on spooled bytes (D4/§4.4).
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default cap on spooled windows (D4/§4.4).
pub const DEFAULT_MAX_WINDOWS: usize = 8640;
/// Space the tombstone/degradation path may borrow (§4.4).
pub const DEFAULT_RESERVE_BYTES: u64 = 64 * 1024 * 1024;
/// Minimum delay between two degradation attempts (§9 pitfall 5).
const DEGRADE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);

/// What to do when the spool is full.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Overflow {
    /// Degrade the *new* window to a tombstone (default; never deletes the
    /// oldest unreported aggregate).
    #[default]
    DropNewest,
    /// Delete the oldest unreported window. Explicit opt-in only.
    DropOldest,
}

/// Bounded backing store for closed windows.
#[derive(Clone, Debug)]
pub struct SpoolConfig {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub max_windows: usize,
    pub reserve_bytes: u64,
    pub overflow: Overflow,
}

impl SpoolConfig {
    /// Config with the §4.4 defaults rooted at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: DEFAULT_MAX_BYTES,
            max_windows: DEFAULT_MAX_WINDOWS,
            reserve_bytes: DEFAULT_RESERVE_BYTES,
            overflow: Overflow::DropNewest,
        }
    }
}

/// Result of committing one window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Both files were written and renamed.
    #[default]
    Stored,
    /// The window was degraded to a tombstone because the spool was full.
    Tombstoned,
    /// Not even a tombstone fit; the loss could not be recorded on disk.
    DroppedUnrecorded,
}

impl CommitOutcome {
    /// `true` when the window is readable from the spool later.
    pub fn is_stored(self) -> bool {
        matches!(self, Self::Stored | Self::Tombstoned)
    }
}

/// Snapshot of the spool, mirrored into the agent's structured logs (§6.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpoolStats {
    pub windows: usize,
    pub bytes: u64,
    pub sample_files: usize,
    /// Windows stored as tombstones (agent-side drops recorded on disk).
    pub tombstones: usize,
    pub oldest_window_id: Option<u64>,
    pub dropped_unrecorded_total: u64,
    pub evicted_samples_total: u64,
    pub tombstoned_total: u64,
    pub deadlettered_total: u64,
    pub quarantined_total: u64,
}

/// What a startup scan did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub windows: usize,
    pub samples: usize,
    pub tmp_removed: usize,
    pub orphan_samples_removed: usize,
    pub deadlettered: usize,
    pub quarantined: usize,
}

/// Per-window identity persisted in the `.agg` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowMeta {
    pub window_id: u64,
    pub window_ms: u32,
    pub complete: bool,
    pub tombstone: bool,
    pub samples_expected: bool,
}

/// The spool as `ReportSink` and the reporter see it.
///
/// Implementations must be safe to share between the data-plane thread and the
/// reporter task.
pub trait Spool: Send + Sync + fmt::Debug {
    /// Writes one closed window plus its samples as a single commit.
    ///
    /// `samples_expected` is the window-level flag from `--report-samples`: when
    /// the sample file is gone (or was never written) a reader must mark every
    /// aggregate `sample_dropped` only if samples were expected in the first
    /// place.  It is stored in the `.agg` header, never recomputed on read.
    fn commit(
        &self,
        window: &pb::WindowReport,
        samples: &[pb::Sample],
        samples_expected: bool,
    ) -> Result<CommitOutcome>;

    /// Oldest committed windows, in ascending `window_id` order, capped by
    /// `max_windows` and by the sum of the encoded window sizes.
    ///
    /// A window whose `.smp` file is gone comes back with every aggregate
    /// flagged `sample_dropped`, without touching the stored `.agg` file.
    fn oldest_batch(&self, max_windows: usize, max_bytes: usize) -> Result<Vec<pb::WindowReport>>;

    /// Deletes every window with `window_id <= cursor`.
    fn drop_through(&self, cursor: u64) -> Result<usize>;

    /// Deletes one window; returns whether anything was removed.
    fn delete_window(&self, window_id: u64) -> Result<bool>;

    /// Records an agent-side drop for `window_id` (E8-3 §5.2 #9).
    fn tombstone(&self, window_id: u64, window_ms: u32, complete: bool) -> Result<CommitOutcome>;

    /// Unlinks sample files, newest window first, until `target_bytes` were
    /// freed or nothing is left.
    fn evict_samples(&self, target_bytes: u64) -> Result<u64>;

    /// Current usage snapshot.
    fn stats(&self) -> SpoolStats;

    /// Rebuilds the in-memory index, cleaning temporary and orphan files.
    fn scan(&self) -> Result<ScanReport>;

    /// Flushes any buffered file state (fsync) and the directory entry.
    fn flush(&self) -> Result<()>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_tmp_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// First 16 bytes of the SHA-256 of `boot_id`, persisted per window so a scan
/// can notice a reboot without making the boot epoch part of the window key
/// (that is E8-4 territory).
pub fn boot_hash(boot_id: &str) -> [u8; 16] {
    let digest = Sha256::digest(boot_id.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Encodes the header of an aggregate file.
fn encode_agg_header(
    meta: WindowMeta,
    boot_hash: &[u8; 16],
    epoch: u64,
    agg_len: usize,
) -> Vec<u8> {
    let mut flags = 0u8;
    if meta.complete {
        flags |= FLAG_COMPLETE;
    }
    if meta.tombstone {
        flags |= FLAG_TOMBSTONE;
    }
    if meta.samples_expected {
        flags |= FLAG_SAMPLES_EXPECTED;
    }
    let mut out = Vec::with_capacity(AGG_HEADER_LEN + agg_len);
    out.extend_from_slice(AGG_MAGIC);
    out.push(VERSION);
    out.push(flags);
    out.extend_from_slice(boot_hash);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&meta.window_id.to_le_bytes());
    out.extend_from_slice(&meta.window_ms.to_le_bytes());
    out.extend_from_slice(&(agg_len as u32).to_le_bytes());
    out
}

fn encode_agg(
    meta: WindowMeta,
    boot_hash: &[u8; 16],
    epoch: u64,
    window: &pb::WindowReport,
) -> Vec<u8> {
    let payload = window.encode_to_vec();
    let mut out = encode_agg_header(meta, boot_hash, epoch, payload.len());
    out.extend_from_slice(&payload);
    out
}

fn decode_agg(bytes: &[u8]) -> Result<(WindowMeta, [u8; 16], u64, pb::WindowReport)> {
    if bytes.len() < AGG_HEADER_LEN {
        bail!("aggregate header truncated ({} bytes)", bytes.len());
    }
    if &bytes[..8] != AGG_MAGIC {
        bail!("bad aggregate magic");
    }
    if bytes[8] != VERSION {
        bail!("unsupported spool version {}", bytes[8]);
    }
    let flags = bytes[9];
    let mut boot = [0u8; 16];
    boot.copy_from_slice(&bytes[10..26]);
    let epoch = u64::from_le_bytes(bytes[26..34].try_into().expect("8 bytes"));
    let window_id = u64::from_le_bytes(bytes[34..42].try_into().expect("8 bytes"));
    let window_ms = u32::from_le_bytes(bytes[42..46].try_into().expect("4 bytes"));
    let agg_len = u32::from_le_bytes(bytes[46..50].try_into().expect("4 bytes")) as usize;
    let rest = &bytes[AGG_HEADER_LEN..];
    if rest.len() != agg_len {
        bail!("aggregate payload length mismatch");
    }
    let report = pb::WindowReport::decode(rest).context("decode aggregate payload")?;
    if report.window_id != window_id || report.window_ms != window_ms {
        bail!("aggregate payload disagrees with its header");
    }
    let meta = WindowMeta {
        window_id,
        window_ms,
        complete: flags & FLAG_COMPLETE != 0,
        tombstone: flags & FLAG_TOMBSTONE != 0,
        samples_expected: flags & FLAG_SAMPLES_EXPECTED != 0,
    };
    Ok((meta, boot, epoch, report))
}

fn encode_smp(window_id: u64, samples: &[pb::Sample]) -> Vec<u8> {
    let mut body = Vec::new();
    for sample in samples {
        let encoded = sample.encode_to_vec();
        body.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        body.extend_from_slice(&encoded);
    }
    let mut out = Vec::with_capacity(SMP_HEADER_LEN + body.len());
    out.extend_from_slice(SMP_MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&window_id.to_le_bytes());
    out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn decode_smp(bytes: &[u8]) -> Result<(u64, Vec<pb::Sample>)> {
    if bytes.len() < SMP_HEADER_LEN {
        bail!("sample header truncated ({} bytes)", bytes.len());
    }
    if &bytes[..8] != SMP_MAGIC {
        bail!("bad sample magic");
    }
    if bytes[8] != VERSION {
        bail!("unsupported sample version {}", bytes[8]);
    }
    let window_id = u64::from_le_bytes(bytes[9..17].try_into().expect("8 bytes"));
    let count = u32::from_le_bytes(bytes[17..21].try_into().expect("4 bytes")) as usize;
    let mut rest = &bytes[SMP_HEADER_LEN..];
    let mut samples = Vec::with_capacity(count.min(4096));
    for index in 0..count {
        if rest.len() < 4 {
            bail!("sample {index}: missing length prefix");
        }
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4 bytes")) as usize;
        rest = &rest[4..];
        if rest.len() < len {
            bail!("sample {index}: truncated payload");
        }
        samples.push(
            pb::Sample::decode(&rest[..len]).with_context(|| format!("decode sample {index}"))?,
        );
        rest = &rest[len..];
    }
    if !rest.is_empty() {
        bail!("sample file has {} trailing bytes", rest.len());
    }
    Ok((window_id, samples))
}

/// Writes `bytes` to a temporary file, fsyncs it, renames it into place and
/// fsyncs the directory entry (§5.2 #2).
fn atomic_write(dir: &Path, file_name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = dir.join(format!(
        ".tmp-{}-{}-{}",
        std::process::id(),
        next_tmp_id(),
        file_name
    ));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("fsync {}", tmp.display()))?;
    }
    let target = dir.join(file_name);
    if let Err(error) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("rename {} into place", target.display()));
    }
    sync_dir(dir)?;
    Ok(())
}

/// fsyncs a directory so a rename is durable across a crash (§9 pitfall 3).
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)
            .with_context(|| format!("open {} for fsync", dir.display()))?
            .sync_all()
            .with_context(|| format!("fsync {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Bytes available to this process on the filesystem holding `dir`.
///
/// `None` means "unknown" and is treated as plenty of room; `ENOSPC` from an
/// actual write stays the authoritative signal (§6.3 #6).
#[cfg(unix)]
pub fn available_bytes(dir: &Path) -> Option<u64> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a valid NUL-terminated C string and `stat` is
    // initialized before `statvfs` writes into it.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(unix))]
pub fn available_bytes(_dir: &Path) -> Option<u64> {
    None
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    tombstone: bool,
    agg_bytes: u64,
    smp_bytes: u64,
}

impl Entry {
    fn bytes(&self) -> u64 {
        self.agg_bytes + self.smp_bytes
    }
}

fn agg_name(window_id: u64) -> String {
    format!("w{window_id:020}.agg")
}

fn smp_name(window_id: u64) -> String {
    format!("w{window_id:020}.smp")
}

/// Number embedded in a spool file name, if it parses.
fn window_id_of(name: &str) -> Option<u64> {
    let stem = name
        .strip_suffix(".agg")
        .or_else(|| name.strip_suffix(".smp"))?;
    stem.strip_prefix('w')?.parse().ok()
}

/// Disk-backed spool.
#[derive(Debug)]
pub struct DiskSpool {
    dir: PathBuf,
    deadletter: PathBuf,
    quarantine: PathBuf,
    config: SpoolConfig,
    boot_hash: [u8; 16],
    epoch: u64,
    index: Mutex<BTreeMap<u64, Entry>>,
    counters: Mutex<Counters>,
    last_degrade: Mutex<Option<Instant>>,
}

#[derive(Debug, Default)]
struct Counters {
    dropped_unrecorded: u64,
    evicted_samples: u64,
    tombstoned: u64,
    deadlettered: u64,
    quarantined: u64,
}

impl DiskSpool {
    /// Creates the directory layout, proves it is writable and recovers the
    /// index from a previous run.
    ///
    /// A spool that cannot be written is a configuration error, not a reason to
    /// silently fall back to memory (§6.3 #8).
    pub fn open(config: SpoolConfig, boot_id: &str) -> Result<Self> {
        fs::create_dir_all(&config.dir)
            .with_context(|| format!("create spool dir {}", config.dir.display()))?;
        let deadletter = config.dir.join("deadletter");
        let quarantine = config.dir.join("quarantine");
        fs::create_dir_all(&deadletter)
            .with_context(|| format!("create {}", deadletter.display()))?;
        fs::create_dir_all(&quarantine)
            .with_context(|| format!("create {}", quarantine.display()))?;
        let spool = Self {
            dir: config.dir.clone(),
            deadletter,
            quarantine,
            config,
            boot_hash: boot_hash(boot_id),
            epoch: 0,
            index: Mutex::new(BTreeMap::new()),
            counters: Mutex::new(Counters::default()),
            last_degrade: Mutex::new(None),
        };
        spool.probe_writable()?;
        let report = spool.scan()?;
        if report.windows == 0 {
            log::warn!("spool {} is empty; nothing to resume", spool.dir.display());
        }
        Ok(spool)
    }

    /// Writes and removes a probe file; failure is fatal for the caller.
    fn probe_writable(&self) -> Result<()> {
        let probe = self.dir.join(".probe");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&probe)
                .with_context(|| format!("spool {} is not writable", self.dir.display()))?;
            file.write_all(b"probe")
                .with_context(|| format!("write probe in {}", self.dir.display()))?;
            file.sync_all().context("fsync spool probe")?;
        }
        fs::remove_file(&probe).context("remove spool probe")?;
        sync_dir(&self.dir)?;
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn budget(&self) -> (u64, usize) {
        let mut max_bytes = self.config.max_bytes;
        // Keep the reserve out of the steady-state budget unless the operator
        // shrank the quota below it.
        if max_bytes > self.config.reserve_bytes {
            max_bytes = max_bytes.saturating_sub(self.config.reserve_bytes);
        }
        (max_bytes, self.config.max_windows)
    }

    fn check_room(&self, extra_bytes: u64, extra_windows: usize) -> bool {
        let (max_bytes, max_windows) = self.budget();
        let index = lock(&self.index);
        let bytes: u64 = index.values().map(Entry::bytes).sum();
        let windows = index.len();
        if windows + extra_windows > max_windows && max_windows > 0 {
            return false;
        }
        bytes.saturating_add(extra_bytes) <= max_bytes
    }

    /// Unlinks `.smp` files from the newest window backwards until enough room
    /// is freed (§6.3: samples yield before aggregates).
    fn free_samples(&self, needed: u64) -> Result<u64> {
        let mut freed = 0u64;
        let candidates: Vec<u64> = {
            let index = lock(&self.index);
            index
                .iter()
                .filter(|(_, entry)| entry.smp_bytes > 0)
                .map(|(id, _)| *id)
                .rev()
                .collect()
        };
        for window_id in candidates {
            if freed >= needed {
                break;
            }
            let path = self.path(&smp_name(window_id));
            match fs::remove_file(&path) {
                Ok(()) => {
                    let size = {
                        let mut index = lock(&self.index);
                        match index.get_mut(&window_id) {
                            Some(entry) => {
                                let size = entry.smp_bytes;
                                entry.smp_bytes = 0;
                                size
                            }
                            None => 0,
                        }
                    };
                    freed += size;
                    lock(&self.counters).evicted_samples += 1;
                    log::warn!(
                        "spool: evicted samples of window {window_id} to reclaim {size} bytes"
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let mut index = lock(&self.index);
                    if let Some(entry) = index.get_mut(&window_id) {
                        entry.smp_bytes = 0;
                    }
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("evict {}", path.display()));
                }
            }
        }
        Ok(freed)
    }

    /// Writes the tombstone variant for `window_id` (E8-3 §5.2 #9).
    fn write_tombstone(
        &self,
        window_id: u64,
        window_ms: u32,
        complete: bool,
    ) -> Result<CommitOutcome> {
        let meta = WindowMeta {
            window_id,
            window_ms,
            complete,
            tombstone: true,
            samples_expected: false,
        };
        let report = pb::WindowReport {
            window_id,
            window_ms,
            complete,
            window_start: None,
            aggregates: Vec::new(),
            samples: Vec::new(),
            truncated: true,
        };
        let bytes = encode_agg(meta, &self.boot_hash, self.epoch, &report);
        // A tombstone is charged against the reserve: it is tiny and it is the
        // only way to record the loss at all.
        let index_bytes: u64 = lock(&self.index).values().map(Entry::bytes).sum();
        // The reserve is the *only* budget a tombstone may use: when the
        // operator leaves no reserve (or it is smaller than the header) even
        // recording the loss is impossible (§6.3 step 4).
        let max_bytes = index_bytes.saturating_add(self.config.reserve_bytes);
        if bytes.len() as u64 + index_bytes > max_bytes {
            lock(&self.counters).dropped_unrecorded += 1;
            log::error!(
                "spool: no room for a tombstone of window {window_id}; dropping it unrecorded"
            );
            return Ok(CommitOutcome::DroppedUnrecorded);
        }
        // Overwrite any earlier copy of this window.
        self.remove_window_files(window_id)?;
        atomic_write(&self.dir, &agg_name(window_id), &bytes)?;
        let mut index = lock(&self.index);
        index.insert(
            window_id,
            Entry {
                tombstone: true,
                agg_bytes: bytes.len() as u64,
                smp_bytes: 0,
            },
        );
        drop(index);
        lock(&self.counters).tombstoned += 1;
        Ok(CommitOutcome::Tombstoned)
    }

    fn remove_window_files(&self, window_id: u64) -> Result<bool> {
        let mut removed = false;
        for path in [
            self.path(&agg_name(window_id)),
            self.path(&smp_name(window_id)),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", path.display()));
                }
            }
        }
        let mut index = lock(&self.index);
        if index.remove(&window_id).is_some() {
            removed = true;
        }
        Ok(removed)
    }

    /// Whether a degradation attempt is allowed by the 1s backoff.
    fn allow_degrade(&self) -> bool {
        let mut last = lock(&self.last_degrade);
        match *last {
            Some(at) if at.elapsed() < DEGRADE_BACKOFF => false,
            _ => {
                *last = Some(Instant::now());
                true
            }
        }
    }

    fn drop_oldest(&self, needed: u64) -> Result<u64> {
        let mut freed = 0u64;
        loop {
            if freed >= needed {
                break;
            }
            let oldest = lock(&self.index).keys().next().copied();
            let Some(window_id) = oldest else {
                break;
            };
            let entry = {
                let index = lock(&self.index);
                index.get(&window_id).copied()
            };
            let Some(entry) = entry else {
                continue;
            };
            log::warn!(
                "spool: drop-oldest is enabled; deleting unreported window {window_id} ({} bytes)",
                entry.bytes()
            );
            self.remove_window_files(window_id)?;
            freed += entry.bytes();
        }
        Ok(freed)
    }

    /// Copies a file into `deadletter/`, keeping that directory bounded.
    fn deadletter(&self, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let target = self.deadletter.join(format!("{}-{name}", next_tmp_id()));
        fs::rename(path, &target)
            .with_context(|| format!("move {} to deadletter", path.display()))?;
        lock(&self.counters).deadlettered += 1;
        log::warn!("spool: moved corrupt file {name} to deadletter");
        self.trim_deadletter()?;
        Ok(())
    }

    fn trim_deadletter(&self) -> Result<()> {
        let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
        for entry in fs::read_dir(&self.deadletter).context("read deadletter dir")? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            files.push((entry.path(), meta.len(), modified));
        }
        let total: u64 = files.iter().map(|(_, len, _)| *len).sum();
        if total <= DEADLETTER_MAX_BYTES {
            return Ok(());
        }
        files.sort_by_key(|(_, _, modified)| *modified);
        let mut remaining = total;
        for (path, len, _) in files {
            if remaining <= DEADLETTER_MAX_BYTES {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                remaining -= len;
            }
        }
        Ok(())
    }

    fn quarantine(&self, window_id: u64) -> Result<()> {
        for name in [agg_name(window_id), smp_name(window_id)] {
            let source = self.path(&name);
            if !source.exists() {
                continue;
            }
            let target = self.quarantine.join(name);
            fs::rename(&source, &target)
                .with_context(|| format!("quarantine {}", source.display()))?;
        }
        lock(&self.index).remove(&window_id);
        lock(&self.counters).quarantined += 1;
        log::warn!(
            "spool: window {window_id} was written by another boot; quarantined (E8-4 will key windows by epoch)"
        );
        sync_dir(&self.dir)?;
        Ok(())
    }

    /// Reads the `.smp` file of `window_id`, or `None` when it is absent.
    fn read_samples(&self, window_id: u64) -> Result<Option<Vec<pb::Sample>>> {
        let path = self.path(&smp_name(window_id));
        let mut bytes = Vec::new();
        match File::open(&path) {
            Ok(mut file) => {
                file.read_to_end(&mut bytes)
                    .with_context(|| format!("read {}", path.display()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        }
        let (file_window, samples) = decode_smp(&bytes)?;
        if file_window != window_id {
            bail!(
                "sample file {} belongs to window {file_window}",
                path.display()
            );
        }
        Ok(Some(samples))
    }

    fn read_window(&self, window_id: u64) -> Result<Option<pb::WindowReport>> {
        let path = self.path(&agg_name(window_id));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let (meta, _boot, _epoch, mut report) = decode_agg(&bytes)?;
        if !meta.tombstone && meta.samples_expected {
            match self.read_samples(window_id) {
                Ok(Some(samples)) => report.samples = samples,
                Ok(None) => {
                    log::warn!(
                        "spool: samples of window {window_id} were evicted; marking the window sample_dropped"
                    );
                    for aggregate in &mut report.aggregates {
                        aggregate.sample_dropped = true;
                    }
                }
                Err(error) => {
                    log::warn!(
                        "spool: unreadable sample file for window {window_id} ({error}); marking the window sample_dropped"
                    );
                    for aggregate in &mut report.aggregates {
                        aggregate.sample_dropped = true;
                    }
                }
            }
        }
        Ok(Some(report))
    }
}

impl Spool for DiskSpool {
    fn commit(
        &self,
        window: &pb::WindowReport,
        samples: &[pb::Sample],
        samples_expected: bool,
    ) -> Result<CommitOutcome> {
        let meta = WindowMeta {
            window_id: window.window_id,
            window_ms: window.window_ms,
            complete: window.complete,
            tombstone: false,
            samples_expected,
        };
        let agg = encode_agg(meta, &self.boot_hash, self.epoch, window);
        // Never store samples the window cannot describe.
        let smp = if samples.is_empty() {
            Vec::new()
        } else {
            encode_smp(window.window_id, samples)
        };

        // A copy of this window may already be on disk after a crash-and-retry;
        // the new commit replaces it atomically.
        let existing = {
            let index = lock(&self.index);
            index.get(&window.window_id).copied()
        };
        let base_bytes = existing.map(|entry| entry.bytes()).unwrap_or(0);
        let base_windows = usize::from(existing.is_none());
        let needed = (agg.len() as u64 + smp.len() as u64).saturating_sub(base_bytes);
        // Quota pressure and raw disk pressure are separate so the logs can tell
        // them apart, but both degrade the window the same way.
        let disk_pressure = || match available_bytes(&self.dir) {
            Some(available) => {
                available < (agg.len() as u64 + smp.len() as u64 + self.config.reserve_bytes)
            }
            None => false,
        };
        let mut room = self.check_room(needed, base_windows) && !disk_pressure();
        if !room && self.config.overflow == Overflow::DropOldest {
            // `drop-oldest` is an explicit request to sacrifice the oldest
            // unreported window *to make room for this one*: reclaim samples,
            // evict old windows, then retry the normal write path. Tombstoning
            // the new window after deleting data for it would lose both ends.
            self.free_samples(1)?;
            self.drop_oldest(needed)?;
            room = self.check_room(needed, base_windows) && !disk_pressure();
        }
        if !room {
            return self.degrade(window.window_id, window.window_ms, window.complete);
        }

        // Write order matters: samples first, aggregates last (§5.2 #2).
        if !smp.is_empty() {
            if let Err(error) = atomic_write(&self.dir, &smp_name(window.window_id), &smp) {
                log::warn!(
                    "spool: writing samples of window {} failed ({error}); degrading it",
                    window.window_id
                );
                return self.degrade(window.window_id, window.window_ms, window.complete);
            }
        } else {
            let _ = fs::remove_file(self.path(&smp_name(window.window_id)));
        }
        match atomic_write(&self.dir, &agg_name(window.window_id), &agg) {
            Ok(()) => {}
            Err(error) => {
                let _ = fs::remove_file(self.path(&smp_name(window.window_id)));
                log::warn!(
                    "spool: writing window {} failed ({error}); degrading it",
                    window.window_id
                );
                return self.degrade(window.window_id, window.window_ms, window.complete);
            }
        }
        // `smp` is only read back when it was actually written.
        let smp_len = if smp.is_empty() { 0 } else { smp.len() as u64 };
        let mut index = lock(&self.index);
        index.insert(
            window.window_id,
            Entry {
                tombstone: false,
                agg_bytes: agg.len() as u64,
                smp_bytes: smp_len,
            },
        );
        Ok(CommitOutcome::Stored)
    }

    fn oldest_batch(&self, max_windows: usize, max_bytes: usize) -> Result<Vec<pb::WindowReport>> {
        let ids: Vec<u64> = {
            let index = lock(&self.index);
            index.keys().take(max_windows.max(1)).copied().collect()
        };
        let mut batch = Vec::new();
        let mut total = 0usize;
        for window_id in ids {
            let Some(report) = self.read_window(window_id)? else {
                continue;
            };
            let size = report.encoded_len();
            if !batch.is_empty() && total + size > max_bytes {
                break;
            }
            total += size;
            batch.push(report);
            if total >= max_bytes {
                break;
            }
        }
        Ok(batch)
    }

    fn drop_through(&self, cursor: u64) -> Result<usize> {
        let ids: Vec<u64> = {
            let index = lock(&self.index);
            index.range(..=cursor).map(|(id, _)| *id).collect()
        };
        let mut removed = 0;
        for window_id in ids {
            if self.remove_window_files(window_id)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn delete_window(&self, window_id: u64) -> Result<bool> {
        self.remove_window_files(window_id)
    }

    fn tombstone(&self, window_id: u64, window_ms: u32, complete: bool) -> Result<CommitOutcome> {
        self.write_tombstone(window_id, window_ms, complete)
    }

    fn evict_samples(&self, target_bytes: u64) -> Result<u64> {
        self.free_samples(target_bytes)
    }

    fn stats(&self) -> SpoolStats {
        let index = lock(&self.index);
        let bytes: u64 = index.values().map(Entry::bytes).sum();
        let sample_files = index.values().filter(|entry| entry.smp_bytes > 0).count();
        let counters = lock(&self.counters);
        SpoolStats {
            windows: index.len(),
            bytes,
            sample_files,
            tombstones: index.values().filter(|entry| entry.tombstone).count(),
            oldest_window_id: index.keys().next().copied(),
            dropped_unrecorded_total: counters.dropped_unrecorded,
            evicted_samples_total: counters.evicted_samples,
            tombstoned_total: counters.tombstoned,
            deadlettered_total: counters.deadlettered,
            quarantined_total: counters.quarantined,
        }
    }

    fn scan(&self) -> Result<ScanReport> {
        let mut report = ScanReport::default();
        let mut index = BTreeMap::new();
        let mut entries: Vec<(u64, String)> = Vec::new();
        for entry in
            fs::read_dir(&self.dir).with_context(|| format!("read {}", self.dir.display()))?
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".tmp-") {
                if fs::remove_file(entry.path()).is_ok() {
                    report.tmp_removed += 1;
                }
                continue;
            }
            if let Some(window_id) = window_id_of(&name) {
                entries.push((window_id, name));
            }
        }
        let ids: Vec<u64> = {
            let mut ids: Vec<u64> = entries.iter().map(|(id, _)| *id).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        for window_id in ids {
            let agg_path = self.path(&agg_name(window_id));
            if !agg_path.exists() {
                // Crash between the two renames: the sample file never got an
                // aggregate to belong to.
                if fs::remove_file(self.path(&smp_name(window_id))).is_ok() {
                    report.orphan_samples_removed += 1;
                }
                continue;
            }
            let bytes = match fs::read(&agg_path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    log::warn!("spool: cannot read {}: {error}", agg_path.display());
                    self.deadletter(&agg_path)?;
                    report.deadlettered += 1;
                    continue;
                }
            };
            match decode_agg(&bytes) {
                Ok((meta, boot, _epoch, _report)) => {
                    if boot != self.boot_hash {
                        self.quarantine(window_id)?;
                        report.quarantined += 1;
                        continue;
                    }
                    let mut smp_bytes = fs::metadata(self.path(&smp_name(window_id)))
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    if meta.samples_expected && smp_bytes > 0 {
                        match self.read_samples(window_id) {
                            Ok(Some(_)) => report.samples += 1,
                            _ => {
                                log::warn!(
                                    "spool: sample file of window {window_id} is unusable; removing it"
                                );
                                let _ = fs::remove_file(self.path(&smp_name(window_id)));
                                smp_bytes = 0;
                            }
                        }
                    }
                    index.insert(
                        window_id,
                        Entry {
                            tombstone: meta.tombstone,
                            agg_bytes: bytes.len() as u64,
                            smp_bytes,
                        },
                    );
                    let _ = self.trim_deadletter();
                }
                Err(error) => {
                    log::warn!(
                        "spool: {} is corrupt ({error}); moving it to deadletter",
                        agg_path.display()
                    );
                    self.deadletter(&agg_path)?;
                    let _ = fs::remove_file(self.path(&smp_name(window_id)));
                    report.deadlettered += 1;
                }
            }
        }
        report.windows = index.len();
        *lock(&self.index) = index;
        Ok(report)
    }

    fn flush(&self) -> Result<()> {
        sync_dir(&self.dir)?;
        sync_dir(&self.deadletter)?;
        Ok(())
    }
}

impl DiskSpool {
    /// The one degradation path for a window that does not fit: reclaim sample
    /// files, then either tombstone the window or (explicitly) drop the oldest.
    fn degrade(&self, window_id: u64, window_ms: u32, complete: bool) -> Result<CommitOutcome> {
        // Samples yield before aggregates (§6.3); reclaiming them may make the
        // tombstone affordable even under moderate pressure.
        self.free_samples(1)?;
        if self.config.overflow == Overflow::DropOldest {
            let needed = self.config.reserve_bytes.min(4096);
            self.drop_oldest(needed)?;
        }
        // Even the tombstone respects the 1s backoff, otherwise a quota of zero
        // turns into a tight write/retry loop (§9 pitfall 5).
        if !self.allow_degrade() {
            lock(&self.counters).dropped_unrecorded += 1;
            log::warn!("spool: window {window_id} dropped within the degradation backoff window");
            return Ok(CommitOutcome::DroppedUnrecorded);
        }
        log::warn!(
            "spool: no room for window {window_id}; degrading it to a tombstone (overflow={:?})",
            self.config.overflow
        );
        self.write_tombstone(window_id, window_ms, complete)
    }
}

/// In-memory spool for unit tests and `--spool=memory`.
#[derive(Debug, Default)]
pub struct MemorySpool {
    inner: Mutex<BTreeMap<u64, MemoryEntry>>,
    committed: AtomicU64,
}

#[derive(Clone, Debug)]
struct MemoryEntry {
    report: pb::WindowReport,
    samples: Option<Vec<pb::Sample>>,
    samples_expected: bool,
}

impl MemorySpool {
    /// Empty spool.
    pub fn new() -> Self {
        Self::default()
    }

    /// Shared handle usable as a [`Spool`] trait object.
    pub fn shared() -> Arc<dyn Spool> {
        Arc::new(Self::new())
    }

    /// Number of commits accepted so far.
    pub fn commits(&self) -> u64 {
        self.committed.load(Ordering::Relaxed)
    }
}

impl Spool for MemorySpool {
    fn commit(
        &self,
        window: &pb::WindowReport,
        samples: &[pb::Sample],
        samples_expected: bool,
    ) -> Result<CommitOutcome> {
        let stored_samples = if samples.is_empty() {
            None
        } else {
            Some(samples.to_vec())
        };
        lock(&self.inner).insert(
            window.window_id,
            MemoryEntry {
                report: window.clone(),
                samples: stored_samples,
                samples_expected,
            },
        );
        self.committed.fetch_add(1, Ordering::Relaxed);
        Ok(CommitOutcome::Stored)
    }

    fn oldest_batch(&self, max_windows: usize, max_bytes: usize) -> Result<Vec<pb::WindowReport>> {
        let inner = lock(&self.inner);
        let mut batch = Vec::new();
        let mut total = 0usize;
        for (_, entry) in inner.iter().take(max_windows.max(1)) {
            let mut report = entry.report.clone();
            match &entry.samples {
                Some(samples) => report.samples = samples.clone(),
                None if entry.samples_expected => {
                    for aggregate in &mut report.aggregates {
                        aggregate.sample_dropped = true;
                    }
                }
                None => {}
            }
            let size = report.encoded_len();
            if !batch.is_empty() && total + size > max_bytes {
                break;
            }
            total += size;
            batch.push(report);
        }
        Ok(batch)
    }

    fn drop_through(&self, cursor: u64) -> Result<usize> {
        let mut inner = lock(&self.inner);
        let doomed: Vec<u64> = inner.range(..=cursor).map(|(id, _)| *id).collect();
        for window_id in &doomed {
            inner.remove(window_id);
        }
        Ok(doomed.len())
    }

    fn delete_window(&self, window_id: u64) -> Result<bool> {
        Ok(lock(&self.inner).remove(&window_id).is_some())
    }

    fn tombstone(&self, window_id: u64, window_ms: u32, complete: bool) -> Result<CommitOutcome> {
        let report = pb::WindowReport {
            window_id,
            window_ms,
            complete,
            window_start: None,
            aggregates: Vec::new(),
            samples: Vec::new(),
            truncated: true,
        };
        self.commit(&report, &[], false)
    }

    fn evict_samples(&self, _target_bytes: u64) -> Result<u64> {
        let mut inner = lock(&self.inner);
        let mut freed = 0u64;
        for (_, entry) in inner.iter_mut().rev() {
            if let Some(samples) = entry.samples.take() {
                freed += samples.len() as u64;
            }
        }
        Ok(freed)
    }

    fn stats(&self) -> SpoolStats {
        let inner = lock(&self.inner);
        SpoolStats {
            windows: inner.len(),
            bytes: 0,
            sample_files: inner
                .values()
                .filter(|entry| entry.samples.is_some())
                .count(),
            oldest_window_id: inner.keys().next().copied(),
            ..SpoolStats::default()
        }
    }

    fn scan(&self) -> Result<ScanReport> {
        let inner = lock(&self.inner);
        Ok(ScanReport {
            windows: inner.len(),
            samples: inner
                .values()
                .filter(|entry| entry.samples.is_some())
                .count(),
            ..ScanReport::default()
        })
    }

    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Unit tests (E8-3). Each test owns a private directory under the system temp
// dir and removes it on drop, so the tests can run in parallel.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb;

    /// A unique spool directory that is removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "probe-agent-spool-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                label
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path)
                .unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn aggregate(key: u8, packets: u64) -> pb::Aggregate {
        pb::Aggregate {
            key_hash: vec![key; 32],
            packets,
            first_seen_offset_ns: 100,
            last_seen_offset_ns: 900,
            sample_dropped: false,
            degraded: false,
        }
    }

    fn sample(key: u8, ts_offset_ns: u64) -> pb::Sample {
        pb::Sample {
            key_hash: vec![key; 32],
            five_tuple: format!("10.0.0.{key}:53124 -> 10.0.2.5:8080 tcp"),
            ts_offset_ns,
        }
    }

    fn window(window_id: u64, aggregates: Vec<pb::Aggregate>) -> pb::WindowReport {
        pb::WindowReport {
            window_id,
            window_ms: 1_000,
            complete: true,
            window_start: None,
            aggregates,
            samples: Vec::new(),
            truncated: false,
        }
    }

    fn open_spool(dir: &TempDir, config: SpoolConfig, boot_id: &str) -> DiskSpool {
        DiskSpool::open(config, boot_id)
            .unwrap_or_else(|error| panic!("DiskSpool::open({}): {error:#}", dir.path().display()))
    }

    fn default_spool(dir: &TempDir) -> DiskSpool {
        open_spool(dir, SpoolConfig::new(dir.path()), "boot-test")
    }

    fn batch_ids(batch: &[pb::WindowReport]) -> Vec<u64> {
        batch.iter().map(|window| window.window_id).collect()
    }

    /// `w*.agg` / `w*.smp` file names currently in the spool root, sorted.
    fn spool_file_names(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in
            fs::read_dir(dir).unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
        {
            let entry = entry.expect("read_dir entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".agg") || name.ends_with(".smp") {
                names.push(name);
            }
        }
        names.sort();
        names
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in
            fs::read_dir(dir).unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
        {
            names.push(
                entry
                    .expect("read_dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        names.sort();
        names
    }

    #[test]
    fn commit_then_oldest_batch_round_trips_window_and_samples() {
        let dir = TempDir::new("round-trip");
        let spool = default_spool(&dir);

        let aggregates = vec![aggregate(1, 7), aggregate(2, 9)];
        let samples = vec![sample(1, 11), sample(2, 22)];
        assert_eq!(
            spool
                .commit(&window(1, aggregates.clone()), &samples, true)
                .expect("commit window"),
            CommitOutcome::Stored,
            "a window within an empty spool must be stored"
        );
        assert!(
            dir.join(&smp_name(1)).is_file(),
            "the .smp file must be written before the window is readable"
        );

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(
            batch.len(),
            1,
            "the batch must contain the committed window"
        );
        let stored = &batch[0];
        assert_eq!(stored.window_id, 1);
        assert_eq!(stored.window_ms, 1_000);
        assert!(stored.complete, "the committed window was complete");
        assert!(!stored.truncated, "a stored window is not a tombstone");
        assert_eq!(
            stored.aggregates, aggregates,
            "aggregates must round-trip unchanged"
        );
        assert_eq!(
            stored.samples, samples,
            "samples must be re-attached from the .smp file"
        );

        let stats = spool.stats();
        assert_eq!(stats.windows, 1);
        assert_eq!(stats.sample_files, 1);
        assert!(
            stats.bytes > 0,
            "the on-disk index must report non-zero bytes"
        );
        assert_eq!(stats.oldest_window_id, Some(1));
    }

    #[test]
    fn oldest_batch_is_ordered_by_window_id() {
        let dir = TempDir::new("ordering");
        let spool = default_spool(&dir);
        // Directories do not guarantee readdir order; the spool must sort ids.
        for window_id in [7, 3, 5] {
            spool
                .commit(
                    &window(window_id, vec![aggregate(1, window_id)]),
                    &[],
                    false,
                )
                .expect("commit window");
        }

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(
            batch_ids(&batch),
            vec![3, 5, 7],
            "batches are ordered by window_id, not by commit order"
        );

        let capped = spool.oldest_batch(2, 1 << 20).expect("read capped batch");
        assert_eq!(
            batch_ids(&capped),
            vec![3, 5],
            "max_windows caps the batch to the oldest ids"
        );
    }

    #[test]
    fn drop_through_removes_acked_windows_from_disk() {
        let dir = TempDir::new("drop-through");
        let spool = default_spool(&dir);
        for window_id in 1..=3u64 {
            spool
                .commit(
                    &window(window_id, vec![aggregate(1, window_id)]),
                    &[sample(1, window_id)],
                    true,
                )
                .expect("commit window");
        }

        assert_eq!(spool.drop_through(2).expect("drop through"), 2);
        assert_eq!(spool.stats().windows, 1);
        assert_eq!(
            spool_file_names(dir.path()),
            vec![agg_name(3), smp_name(3)],
            "only the unacknowledged window's files may remain"
        );

        spool
            .commit(&window(4, vec![aggregate(2, 4)]), &[sample(2, 4)], true)
            .expect("commit a later window");
        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(
            batch_ids(&batch),
            vec![3, 4],
            "the surviving window and the newly committed window must both be readable"
        );
        assert_eq!(batch[1].samples.len(), 1);
    }

    #[test]
    fn delete_window_removes_only_that_window() {
        let dir = TempDir::new("delete-window");
        let spool = default_spool(&dir);
        for window_id in 1..=3u64 {
            spool
                .commit(
                    &window(window_id, vec![aggregate(1, window_id)]),
                    &[],
                    false,
                )
                .expect("commit window");
        }

        assert!(
            spool.delete_window(2).expect("delete window 2"),
            "deleting a stored window returns true"
        );
        assert_eq!(
            batch_ids(&spool.oldest_batch(10, 1 << 20).expect("read batch")),
            vec![1, 3],
            "only the deleted window disappears"
        );
        assert!(
            !spool.delete_window(99).expect("delete missing window"),
            "deleting a missing window returns false"
        );
        assert_eq!(spool.stats().windows, 2);
        assert!(!dir.join(&agg_name(2)).exists());
    }

    #[test]
    fn max_windows_quota_degrades_the_newest_window_to_a_tombstone() {
        let dir = TempDir::new("max-windows");
        let mut config = SpoolConfig::new(dir.path());
        config.max_windows = 1;
        let spool = open_spool(&dir, config, "boot-test");

        let first_aggregates = vec![aggregate(1, 5), aggregate(2, 6)];
        assert_eq!(
            spool
                .commit(&window(1, first_aggregates.clone()), &[], false)
                .expect("commit window 1"),
            CommitOutcome::Stored
        );
        assert_eq!(
            spool
                .commit(&window(2, vec![aggregate(3, 7)]), &[], false)
                .expect("commit window 2"),
            CommitOutcome::Tombstoned,
            "the new window degrades when max_windows is reached"
        );

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(
            batch_ids(&batch),
            vec![1, 2],
            "both the old window and the tombstone are readable"
        );
        assert_eq!(
            batch[0].aggregates, first_aggregates,
            "the oldest unreported window must never be deleted on space pressure"
        );
        let tombstone = &batch[1];
        assert!(tombstone.truncated, "a degraded window is marked truncated");
        assert!(
            tombstone.aggregates.is_empty(),
            "a tombstone carries no aggregates"
        );
        assert!(tombstone.samples.is_empty());
        assert!(tombstone.window_start.is_none());
        assert_eq!(tombstone.window_ms, 1_000);

        let stats = spool.stats();
        assert_eq!(stats.tombstones, 1);
        assert_eq!(
            stats.dropped_unrecorded_total, 0,
            "a tombstone records the loss, so it is not an unrecorded drop"
        );
        assert_eq!(stats.windows, 2);
    }

    #[test]
    fn max_bytes_quota_degrades_instead_of_dropping() {
        let dir = TempDir::new("max-bytes");
        let mut config = SpoolConfig::new(dir.path());
        config.max_bytes = 4_096;
        // The reserve must be able to hold the ~60-byte tombstone header.
        config.reserve_bytes = 1_024;
        let spool = open_spool(&dir, config, "boot-test");

        let mut stored = 0usize;
        let mut outcome = CommitOutcome::Stored;
        for window_id in 1..=64u64 {
            let aggregates = vec![aggregate(1, window_id), aggregate(2, window_id)];
            let samples = vec![sample(1, 0), sample(2, 1), sample(3, 2), sample(4, 3)];
            outcome = spool
                .commit(&window(window_id, aggregates), &samples, true)
                .expect("commit window");
            if outcome == CommitOutcome::Stored {
                stored += 1;
            } else {
                break;
            }
        }
        assert!(stored >= 1, "the quota must admit at least one window");
        assert_eq!(
            outcome,
            CommitOutcome::Tombstoned,
            "exceeding max_bytes degrades the new window instead of deleting the old ones"
        );

        let stats = spool.stats();
        assert_eq!(
            stats.windows,
            stored + 1,
            "the tombstone is counted as a window"
        );
        assert_eq!(stats.dropped_unrecorded_total, 0);
        assert_eq!(stats.tombstones, 1);

        let batch = spool.oldest_batch(100, 1 << 20).expect("read batch");
        assert_eq!(batch.len(), stored + 1);
        assert_eq!(batch[0].window_id, 1);
        assert_eq!(
            batch[0].aggregates.len(),
            2,
            "the oldest window's aggregates must survive quota pressure"
        );
        assert_eq!(
            batch[0].samples.len(),
            4,
            "sample eviction starts at the newest window, so the oldest keeps its samples"
        );
    }

    #[test]
    fn evict_samples_drops_sample_files_newest_first_and_marks_rows() {
        let dir = TempDir::new("evict-samples");
        let spool = default_spool(&dir);
        for window_id in 1..=3u64 {
            spool
                .commit(
                    &window(
                        window_id,
                        vec![aggregate(1, window_id), aggregate(2, window_id)],
                    ),
                    &[sample(1, window_id), sample(2, window_id + 1)],
                    true,
                )
                .expect("commit window");
        }
        let agg_before: Vec<Vec<u8>> = (1..=3u64)
            .map(|window_id| fs::read(dir.join(&agg_name(window_id))).expect("read .agg"))
            .collect();

        let freed = spool.evict_samples(1).expect("evict samples");
        assert!(freed > 0, "evicting a sample file must report freed bytes");
        assert_eq!(
            spool.stats().sample_files,
            2,
            "exactly the newest sample file is unlinked"
        );
        assert_eq!(spool.stats().evicted_samples_total, 1);

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch_ids(&batch), vec![1, 2, 3]);
        for (index, report) in batch.iter().enumerate() {
            if index == 2 {
                assert!(
                    report.samples.is_empty(),
                    "the evicted window has no samples left"
                );
                assert!(
                    report
                        .aggregates
                        .iter()
                        .all(|aggregate| aggregate.sample_dropped),
                    "evicting samples marks every row of the window sample_dropped"
                );
            } else {
                assert_eq!(
                    report.samples.len(),
                    2,
                    "windows whose sample file survived keep their samples"
                );
                assert!(
                    report
                        .aggregates
                        .iter()
                        .all(|aggregate| !aggregate.sample_dropped)
                );
            }
            assert_eq!(
                fs::read(dir.join(&agg_name(report.window_id))).expect("re-read .agg"),
                agg_before[index],
                "eviction must never rewrite the .agg file"
            );
        }
    }

    #[test]
    fn missing_sample_file_marks_every_aggregate_sample_dropped() {
        let dir = TempDir::new("missing-smp");
        let config = SpoolConfig::new(dir.path());
        {
            let spool = open_spool(&dir, config.clone(), "boot-test");
            spool
                .commit(
                    &window(1, vec![aggregate(1, 1), aggregate(2, 2)]),
                    &[sample(1, 3)],
                    true,
                )
                .expect("commit window expecting samples");
            spool
                .commit(&window(2, vec![aggregate(3, 3)]), &[], false)
                .expect("commit window without samples expected");
            let smp = dir.join(&smp_name(1));
            assert!(smp.is_file());
            fs::remove_file(&smp).expect("simulate a lost sample file");
        }

        let spool = open_spool(&dir, config, "boot-test");
        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch_ids(&batch), vec![1, 2]);
        assert!(batch[0].samples.is_empty());
        assert!(
            batch[0]
                .aggregates
                .iter()
                .all(|aggregate| aggregate.sample_dropped),
            "a window that expected samples must flag every row when its .smp file is gone"
        );
        assert!(
            batch[1]
                .aggregates
                .iter()
                .all(|aggregate| !aggregate.sample_dropped),
            "a window that never expected samples must not be flagged"
        );
        assert_eq!(spool.stats().sample_files, 0);
    }

    #[test]
    fn tombstone_round_trips_with_window_metadata() {
        let dir = TempDir::new("tombstone-roundtrip");
        let spool = default_spool(&dir);

        assert_eq!(
            spool.tombstone(5, 10_000, false).expect("write tombstone"),
            CommitOutcome::Tombstoned
        );
        assert_eq!(
            spool
                .tombstone(5, 10_000, false)
                .expect("rewrite tombstone"),
            CommitOutcome::Tombstoned,
            "rewriting a tombstone overwrites the previous copy"
        );

        let stats = spool.stats();
        assert_eq!(stats.windows, 1);
        assert_eq!(stats.tombstones, 1);
        assert_eq!(stats.dropped_unrecorded_total, 0);

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch.len(), 1);
        let report = &batch[0];
        assert_eq!(report.window_id, 5);
        assert_eq!(report.window_ms, 10_000);
        assert!(
            !report.complete,
            "the tombstone preserves the window's complete flag"
        );
        assert!(report.truncated);
        assert!(report.aggregates.is_empty());
        assert!(report.samples.is_empty());
        assert!(report.window_start.is_none());
    }

    #[test]
    fn scan_removes_temporary_files_and_orphan_samples() {
        let dir = TempDir::new("scan-cleanup");
        let spool = default_spool(&dir);
        spool
            .commit(&window(1, vec![aggregate(1, 1)]), &[sample(1, 1)], true)
            .expect("commit a valid window");

        let temp_agg = format!(".tmp-123-0-{}", agg_name(1));
        let temp_smp = ".tmp-x.smp".to_string();
        let orphan = smp_name(9);
        fs::write(dir.join(&temp_agg), b"half-written").expect("write temp .agg");
        fs::write(dir.join(&temp_smp), b"half-written").expect("write temp .smp");
        fs::write(dir.join(&orphan), b"orphan samples").expect("write orphan .smp");

        let report = spool.scan().expect("scan");
        assert_eq!(
            report.tmp_removed, 2,
            "both crashed temporary files must be removed"
        );
        assert_eq!(
            report.orphan_samples_removed, 1,
            "a sample file without an aggregate is an orphan"
        );
        assert_eq!(report.windows, 1, "the valid window survives the scan");
        assert!(!dir.join(&temp_agg).exists());
        assert!(!dir.join(&temp_smp).exists());
        assert!(!dir.join(&orphan).exists());

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch_ids(&batch), vec![1]);
        assert_eq!(batch[0].samples.len(), 1);
    }

    #[test]
    fn corrupt_aggregate_file_is_moved_to_deadletter() {
        let dir = TempDir::new("deadletter");
        let spool = default_spool(&dir);
        spool
            .commit(&window(1, vec![aggregate(1, 1)]), &[], false)
            .expect("commit a valid window");
        let corrupt = agg_name(4);
        fs::write(dir.join(&corrupt), b"this is not a spool file").expect("write corrupt .agg");

        let report = spool.scan().expect("scan");
        assert!(
            report.deadlettered >= 1,
            "the corrupt file must be dead-lettered"
        );
        assert_eq!(report.windows, 1, "the valid window must survive");
        assert!(
            !dir.join(&corrupt).exists(),
            "the corrupt file must leave the spool root"
        );
        let deadlettered = dir_names(dir.path().join("deadletter").as_path());
        assert!(
            deadlettered.iter().any(|name| name.ends_with(&corrupt)),
            "the corrupt file must be preserved under deadletter/, got {deadlettered:?}"
        );
        assert!(spool.stats().deadlettered_total >= 1);

        let batch = spool
            .oldest_batch(10, 1 << 20)
            .expect("reading after a dead-letter must not panic");
        assert_eq!(
            batch_ids(&batch),
            vec![1],
            "the corrupt window is skipped, not surfaced"
        );
    }

    #[test]
    fn window_from_another_boot_is_quarantined() {
        let dir_a = TempDir::new("boot-a");
        let spool_a = open_spool(&dir_a, SpoolConfig::new(dir_a.path()), "boot-a");
        let dir_b = TempDir::new("boot-b");
        let spool_b = open_spool(&dir_b, SpoolConfig::new(dir_b.path()), "boot-b");
        spool_b
            .commit(&window(1, vec![aggregate(1, 1)]), &[sample(1, 1)], true)
            .expect("commit under boot-b");
        spool_b.flush().expect("flush boot-b spool");
        for name in [agg_name(1), smp_name(1)] {
            fs::copy(dir_b.join(&name), dir_a.join(&name)).expect("copy foreign window");
        }

        let report = spool_a.scan().expect("scan");
        assert_eq!(
            report.quarantined, 1,
            "a window written under another boot hash must be quarantined"
        );
        assert!(
            spool_a
                .oldest_batch(10, 1 << 20)
                .expect("read batch")
                .is_empty(),
            "the quarantined window must not be reported"
        );
        assert_eq!(spool_a.stats().quarantined_total, 1);
        assert!(!dir_a.join(&agg_name(1)).exists());
        assert_eq!(
            dir_names(dir_a.path().join("quarantine").as_path()).len(),
            2,
            "both files of the foreign window move to quarantine/"
        );
    }

    #[test]
    fn tiny_quota_counts_unrecorded_loss_instead_of_looping() {
        let dir = TempDir::new("tiny-quota");
        let mut config = SpoolConfig::new(dir.path());
        config.max_bytes = 1;
        config.reserve_bytes = 0;
        let spool = open_spool(&dir, config, "boot-test");

        // With no reserve there is no room for the tombstone either (§6.3
        // step 4): the loss cannot be recorded and must be counted instead.
        let first = spool
            .commit(&window(1, vec![aggregate(1, 1)]), &[], false)
            .expect("commit under a one-byte quota");
        assert_eq!(
            first,
            CommitOutcome::DroppedUnrecorded,
            "not even the tombstone header fits in a one-byte quota"
        );
        assert_eq!(spool.stats().dropped_unrecorded_total, 1);

        // The second commit lands inside the degradation backoff: it must return
        // immediately and count another loss instead of retrying in a loop.
        let second = spool
            .commit(&window(2, vec![aggregate(1, 1)]), &[], false)
            .expect("second commit under the same quota");
        assert_eq!(second, CommitOutcome::DroppedUnrecorded);
        assert_eq!(spool.stats().dropped_unrecorded_total, 2);
        assert_eq!(spool.stats().windows, 0);
        assert!(
            spool
                .oldest_batch(10, 1 << 20)
                .expect("read batch")
                .is_empty()
        );
    }

    #[test]
    fn drop_oldest_overflow_deletes_the_oldest_unacked_window() {
        let dir = TempDir::new("drop-oldest");
        let mut config = SpoolConfig::new(dir.path());
        config.max_windows = 1;
        config.overflow = Overflow::DropOldest;
        let spool = open_spool(&dir, config, "boot-test");

        assert_eq!(
            spool
                .commit(
                    &window(1, vec![aggregate(1, 1), aggregate(2, 2)]),
                    &[sample(1, 1)],
                    true,
                )
                .expect("commit window 1"),
            CommitOutcome::Stored
        );
        let second_aggregates = vec![aggregate(3, 3), aggregate(4, 4)];
        assert_eq!(
            spool
                .commit(&window(2, second_aggregates.clone()), &[], false)
                .expect("commit window 2"),
            CommitOutcome::Stored,
            "drop-oldest makes room for the new window instead of tombstoning it"
        );

        let stats = spool.stats();
        assert_eq!(stats.windows, 1, "the oldest window was deleted");
        assert_eq!(stats.oldest_window_id, Some(2));
        assert_eq!(stats.tombstones, 0);
        assert_eq!(stats.dropped_unrecorded_total, 0);
        assert!(stats.bytes > 0);
        assert!(
            !dir.join(&agg_name(1)).exists(),
            "window 1's .agg file must be gone"
        );
        assert!(!dir.join(&smp_name(1)).exists());

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch_ids(&batch), vec![2]);
        assert_eq!(batch[0].aggregates, second_aggregates);
    }

    #[test]
    fn flush_is_idempotent_and_persists_after_reopen() {
        let dir = TempDir::new("flush-reopen");
        let config = SpoolConfig::new(dir.path());
        let samples = vec![sample(1, 5), sample(2, 6)];
        {
            let spool = open_spool(&dir, config.clone(), "boot-test");
            spool
                .commit(&window(1, vec![aggregate(1, 5)]), &samples, true)
                .expect("commit window");
            spool.flush().expect("first flush");
            spool.flush().expect("a second flush must be a no-op");
        }

        let reopened = open_spool(&dir, config, "boot-test");
        assert_eq!(reopened.stats().windows, 1);
        assert_eq!(reopened.stats().sample_files, 1);
        let batch = reopened
            .oldest_batch(10, 1 << 20)
            .expect("read batch after reopen");
        assert_eq!(batch_ids(&batch), vec![1]);
        assert_eq!(
            batch[0].samples, samples,
            "samples must survive a flush plus reopen"
        );
    }

    #[test]
    fn memory_spool_round_trips_and_respects_samples_expected() {
        let spool = MemorySpool::new();
        assert_eq!(
            spool
                .commit(
                    &window(1, vec![aggregate(1, 1), aggregate(2, 2)]),
                    &[],
                    true
                )
                .expect("commit expecting samples"),
            CommitOutcome::Stored
        );
        assert_eq!(
            spool
                .commit(&window(2, vec![aggregate(3, 3)]), &[], false)
                .expect("commit without samples expected"),
            CommitOutcome::Stored
        );
        assert_eq!(spool.commits(), 2);

        let batch = spool.oldest_batch(10, 1 << 20).expect("read batch");
        assert_eq!(batch_ids(&batch), vec![1, 2]);
        assert!(
            batch[0]
                .aggregates
                .iter()
                .all(|aggregate| aggregate.sample_dropped),
            "missing samples are flagged when the window expected them"
        );
        assert!(
            batch[1]
                .aggregates
                .iter()
                .all(|aggregate| !aggregate.sample_dropped),
            "a window that never expected samples is not flagged"
        );
        assert_eq!(spool.stats().windows, 2);
        assert_eq!(spool.drop_through(1).expect("drop through"), 1);
        assert_eq!(spool.stats().windows, 1);
        assert_eq!(spool.stats().oldest_window_id, Some(2));

        let shared = MemorySpool::shared();
        shared
            .commit(&window(7, vec![aggregate(7, 7)]), &[sample(7, 7)], true)
            .expect("commit through a shared handle");
        let batch = shared.oldest_batch(10, 1 << 20).expect("read shared batch");
        assert_eq!(batch_ids(&batch), vec![7]);
        assert_eq!(batch[0].samples.len(), 1);
    }
}
