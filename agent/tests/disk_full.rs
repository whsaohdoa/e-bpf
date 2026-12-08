//! E8-3 quota degradation: a full disk spool must never silently lose a window.
//!
//! The newest window degrades to a tombstone (§6.3) that the control plane can
//! still see, samples are evicted before aggregates, and the oldest window is
//! never sacrificed by the default `drop-newest` policy.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop},
    client::tonic::TonicClient,
    mock::{MockConfig, MockControl, MockHandle, RecordingApply, wait_for, window_report},
    pb,
    spool::{CommitOutcome, DiskSpool, LegacyPolicy, Overflow, Spool, SpoolConfig, SpoolIdentity},
};
use prost::Message as _;

const WINDOW_MS: u32 = 1_000;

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
            "probe-agent-e83-{}-{case}-{sequence}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create the test's spool directory");
        Self(path)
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

fn fast_mock() -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    }
}

/// `window_report`, but with `count` distinct aggregate rows.
fn window_with_aggregates(window_id: u64, count: u8) -> pb::WindowReport {
    let mut window = window_report(window_id, WINDOW_MS);
    window.aggregates = (0..count)
        .map(|index| {
            let mut key_hash = [0_u8; 32];
            key_hash[..8].copy_from_slice(&window_id.to_be_bytes());
            key_hash[8] = index;
            pb::Aggregate {
                key_hash: key_hash.to_vec(),
                packets: window_id + u64::from(index) + 1,
                first_seen_offset_ns: 0,
                last_seen_offset_ns: 1_000,
                sample_dropped: false,
                degraded: false,
                direction: pb::Direction::Ingress as i32,
                family: pb::Family::Ipv4 as i32,
                action: pb::Action::Pass as i32,
                reason: 0,
                rule_index: 0,
                src_prefix: vec![10, 0, 0, index, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                dst_addr: vec![10, 0, 2, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                dst_port: 8_080,
                protocol: u32::from(pb::L4Protocol::Tcp as i32 as u8),
            }
        })
        .collect();
    window
}

fn sample(key_hash: &[u8]) -> pb::Sample {
    pb::Sample {
        key_hash: key_hash.to_vec(),
        five_tuple: "10.0.0.7:53124 -> 10.0.0.5:8080 tcp".to_string(),
        ts_offset_ns: 1_000,
    }
}

/// On-disk size of one committed window: the fixed `.agg` header from
/// `spool.rs` (`AGG_HEADER_LEN`) followed by the encoded report. Used to build
/// a byte quota that fits exactly one window instead of guessing a number.
fn agg_file_len(window: &pb::WindowReport) -> u64 {
    const AGG_HEADER_LEN: u64 = 8 + 1 + 1 + 16 + 8 + 8 + 4 + 4;
    AGG_HEADER_LEN + window.encoded_len() as u64
}

type AgentTask = tokio::task::JoinHandle<anyhow::Result<()>>;

fn spawn_agent(
    mock: &MockHandle,
    spool: &Arc<DiskSpool>,
) -> anyhow::Result<(tokio::sync::oneshot::Sender<()>, AgentTask)> {
    let client = TonicClient::connect(&mock.client_config())?;
    let shared_spool: Arc<dyn Spool> = spool.clone();
    let mut agent = AgentLoop::new(
        client,
        RecordingApply::new(),
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(shared_spool)
    .with_deterministic_backoff();
    let (shutdown, wait_shutdown) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = wait_shutdown.await;
            })
            .await?;
        Ok::<(), anyhow::Error>(())
    });
    Ok((shutdown, task))
}

async fn stop(shutdown: tokio::sync::oneshot::Sender<()>, task: AgentTask) -> anyhow::Result<()> {
    let _ = shutdown.send(());
    task.await??;
    Ok(())
}

fn reported_windows(mock: &MockHandle) -> Vec<pb::WindowReport> {
    mock.shared()
        .reports()
        .into_iter()
        .flat_map(|request| request.windows)
        .collect()
}

/// A quota that fits `max_windows` windows with room for one tombstone. The
/// tombstone is charged against the reserve (§4.4), so a zero reserve makes the
/// degradation path return `DroppedUnrecorded` instead of `Tombstoned`.
fn byte_quota(max_bytes: u64) -> SpoolConfig {
    SpoolConfig {
        dir: PathBuf::new(),
        max_bytes,
        max_windows: 100,
        reserve_bytes: 4_096,
        overflow: Overflow::DropNewest,
        legacy: LegacyPolicy::Claim,
    }
}

#[tokio::test]
async fn tiny_window_quota_keeps_the_oldest_window_and_tombstones_the_newest() -> anyhow::Result<()>
{
    let dir = TempDir::new("disk-full-windows");
    let mock = MockControl::start(fast_mock()).await?;

    // `reserve_bytes: 0` would make even the tombstone unaffordable: the reserve
    // is the only budget the degradation path may borrow (§4.4, §6.3 step 4).
    let config = SpoolConfig {
        dir: dir.path().to_path_buf(),
        max_windows: 1,
        max_bytes: 1 << 20,
        reserve_bytes: 4_096,
        overflow: Overflow::DropNewest,
        legacy: LegacyPolicy::Claim,
    };
    let spool = Arc::new(DiskSpool::open(
        config,
        SpoolIdentity::new(Some("boot-a"), 1),
    )?);

    // Committed before the reporter starts so the quota outcome is deterministic:
    // the reporter polls every 100ms and may delete window 1 after an ack.
    assert_eq!(
        spool.commit(&window_with_aggregates(1, 1), &[], false)?,
        CommitOutcome::Stored
    );
    assert_eq!(
        spool.commit(&window_with_aggregates(2, 1), &[], false)?,
        CommitOutcome::Tombstoned,
        "the one-window quota degrades the newest window, it does not evict the oldest"
    );

    // The oldest window is intact on disk, the newest is a readable tombstone.
    let batch = spool.oldest_batch(10, 1 << 20)?;
    assert_eq!(
        batch
            .iter()
            .map(|window| window.window_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(batch[0].aggregates.len(), 1, "window 1 keeps its aggregate");
    assert_eq!(batch[0].aggregates[0].packets, 2);
    assert!(!batch[0].truncated);
    assert!(batch[1].truncated, "window 2 is a tombstone");
    assert!(batch[1].aggregates.is_empty());
    let stats = spool.stats();
    assert_eq!(stats.windows, 2, "the tombstone is a readable window");
    assert_eq!(stats.tombstones, 1);

    let (shutdown, task) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(2)
    })
    .await?;

    let reported = reported_windows(&mock);
    assert_eq!(
        reported
            .iter()
            .map(|window| window.window_id)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "both the data and the tombstone reach the control plane"
    );
    let first = reported
        .iter()
        .find(|window| window.window_id == 1)
        .expect("window 1 was reported");
    assert_eq!(first.aggregates.len(), 1, "window 1 is reported intact");
    assert!(!first.truncated);
    let second = reported
        .iter()
        .find(|window| window.window_id == 2)
        .expect("window 2 was reported");
    assert!(
        second.truncated && second.aggregates.is_empty(),
        "window 2 is reported as an explicit tombstone"
    );

    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;
    stop(shutdown, task).await
}

#[tokio::test]
async fn tiny_byte_quota_degrades_to_tombstone_and_still_reports() -> anyhow::Result<()> {
    let dir = TempDir::new("disk-full-bytes");
    let mock = MockControl::start(fast_mock()).await?;

    // The quota is derived from the real on-disk size of the first window
    // instead of a guessed number: it fits window 1 and nothing more.
    let first = window_with_aggregates(1, 5);
    let max_bytes = agg_file_len(&first) + 64;
    let mut config = byte_quota(max_bytes);
    config.dir = dir.path().to_path_buf();
    let spool = Arc::new(DiskSpool::open(
        config,
        SpoolIdentity::new(Some("boot-a"), 1),
    )?);

    assert_eq!(
        spool.commit(&first, &[], false)?,
        CommitOutcome::Stored,
        "the first window fits the quota"
    );
    let second = window_with_aggregates(2, 5);
    assert_eq!(
        spool.commit(&second, &[], false)?,
        CommitOutcome::Tombstoned,
        "the second large window no longer fits and degrades"
    );
    // The degradation is recorded rather than silent.
    let stats = spool.stats();
    assert_eq!(stats.dropped_unrecorded_total, 0);
    assert_eq!(stats.tombstones, 1);

    let (shutdown, task) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(2)
    })
    .await?;

    // No window is silently lost: both ids are submitted, window 2 as a
    // tombstone that tells the control plane the data is gone.
    let reported = reported_windows(&mock);
    assert_eq!(
        reported
            .iter()
            .map(|window| window.window_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let first = reported
        .iter()
        .find(|window| window.window_id == 1)
        .expect("window 1 was reported");
    assert_eq!(first.aggregates.len(), 5);
    assert!(!first.truncated);
    let second = reported
        .iter()
        .find(|window| window.window_id == 2)
        .expect("window 2 was reported");
    assert!(
        second.truncated && second.aggregates.is_empty(),
        "the degraded window is reported truncated with no aggregates"
    );

    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;
    stop(shutdown, task).await
}

#[tokio::test]
async fn samples_are_evicted_before_aggregates_when_space_runs_out() -> anyhow::Result<()> {
    let dir = TempDir::new("disk-full-samples");
    // No agent here: this isolates the eviction order (§6.3) from the reporter.
    let mut config = byte_quota(3_000);
    config.dir = dir.path().to_path_buf();
    config.reserve_bytes = 512;
    let spool = DiskSpool::open(config, SpoolIdentity::new(Some("boot-a"), 1))?;

    // Identical windows keep filling the quota until one degrades.
    let mut committed = 0_usize;
    let mut tombstoned = None;
    for window_id in 1..=32_u64 {
        let window = window_with_aggregates(window_id, 3);
        let samples = [
            sample(&window.aggregates[0].key_hash),
            sample(&window.aggregates[1].key_hash),
        ];
        match spool.commit(&window, &samples, true)? {
            CommitOutcome::Stored => committed += 1,
            CommitOutcome::Tombstoned => {
                tombstoned = Some(window_id);
                break;
            }
            CommitOutcome::DroppedUnrecorded => {
                panic!("window {window_id} was dropped without a tombstone")
            }
        }
    }
    let tombstoned = tombstoned.expect("the quota fills up within 32 windows");
    assert!(committed >= 2, "the quota fits more than one window");

    let batch = spool.oldest_batch(100, 256 * 1024)?;
    // Samples yield before aggregates: the newest stored window keeps its
    // aggregates but its `.smp` file was unlinked to make room for the tombstone.
    let newest = batch
        .iter()
        .find(|window| window.window_id == tombstoned - 1)
        .expect("the window before the tombstone is stored");
    assert_eq!(newest.aggregates.len(), 3, "aggregates outlive samples");
    assert!(
        newest.aggregates.iter().all(|row| row.sample_dropped),
        "the evicted samples are flagged sample_dropped"
    );
    let oldest = batch
        .iter()
        .find(|window| window.window_id == 1)
        .expect("the oldest window is stored");
    assert!(
        !oldest.aggregates.iter().any(|row| row.sample_dropped),
        "older windows keep their samples"
    );
    assert_eq!(oldest.samples.len(), 2);

    let tombstone = batch
        .iter()
        .find(|window| window.window_id == tombstoned)
        .expect("the degraded window is a tombstone");
    assert!(tombstone.truncated);
    assert!(tombstone.aggregates.is_empty());

    let stats = spool.stats();
    assert_eq!(stats.windows, committed + 1, "tombstones are windows too");
    assert_eq!(
        stats.sample_files,
        committed - 1,
        "exactly the newest stored window lost its sample file"
    );
    assert!(
        stats.sample_files < committed,
        "one sample file was evicted before any aggregate"
    );
    Ok(())
}
