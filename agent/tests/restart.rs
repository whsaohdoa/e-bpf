//! E8-3 restart behaviour: the spool is the agent's memory across runs.
//!
//! A second run resumes where the control plane says it stopped (§5.6), reports
//! the windows the previous run could not get acknowledged, and never submits
//! the same window twice.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop, ReporterStats},
    client::{ControlClient, Rpc, tonic::TonicClient},
    epoch::{
        self as boot_epoch, EpochState, EpochStateMeta, read_epoch_state, resolve_epoch,
        write_epoch_state,
    },
    mock::{MockConfig, MockControl, MockHandle, RecordingApply, wait_for, window_report},
    pb,
    spool::{CommitOutcome, DiskSpool, Spool, SpoolConfig, SpoolIdentity, scan_max_epoch},
};
use tonic::Status;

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

/// A second "process" opens the same directory. The header records the boot
/// hash (from `os_boot_id`) and the boot epoch: a restart that passes the same
/// identity resumes, while a different identity quarantines the windows as
/// belonging to a previous boot (§4.4).
fn open_spool(dir: &Path) -> Arc<DiskSpool> {
    Arc::new(
        DiskSpool::open(SpoolConfig::new(dir), SpoolIdentity::new(Some("boot-a"), 1))
            .expect("open the disk spool"),
    )
}

type AgentTask = tokio::task::JoinHandle<anyhow::Result<()>>;

fn spawn_agent(
    mock: &MockHandle,
    spool: &Arc<DiskSpool>,
) -> anyhow::Result<(
    tokio::sync::oneshot::Sender<()>,
    AgentTask,
    Arc<ReporterStats>,
)> {
    let client = TonicClient::connect(&mock.client_config())?;
    let shared_spool: Arc<dyn Spool> = spool.clone();
    let mut agent = AgentLoop::new(
        client,
        RecordingApply::new(),
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(shared_spool)
    .with_deterministic_backoff();
    let reporter_stats = agent.reporter_stats();
    let (shutdown, wait_shutdown) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = wait_shutdown.await;
            })
            .await?;
        Ok::<(), anyhow::Error>(())
    });
    Ok((shutdown, task, reporter_stats))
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

/// Every window id the mock ever accepted, in submission order.
fn submitted_window_ids(mock: &MockHandle) -> Vec<u64> {
    mock.shared()
        .report_records()
        .into_iter()
        .flat_map(|(_, window_ids)| window_ids)
        .collect()
}

/// Drains the injected `ReportWindows` failures the offline run did not consume.
///
/// The mock queues one failure per call and has no "clear queue" knob, so the
/// next run would inherit them. An empty request is accepted and changes neither
/// the cursor nor any stored window; it only burns one queued failure.
async fn drain_report_failures(mock: &MockHandle) -> anyhow::Result<()> {
    let client = TonicClient::connect(&mock.client_config())?;
    for _ in 0..16 {
        let request = pb::ReportWindowsRequest {
            windows: Vec::new(),
        };
        if client.report_windows(request).await.is_ok() {
            return Ok(());
        }
    }
    anyhow::bail!("could not drain the injected ReportWindows failures")
}

#[tokio::test]
async fn a_second_run_resumes_from_the_cursor_and_reports_spooled_windows() -> anyhow::Result<()> {
    let dir = TempDir::new("restart-resume");
    let mock = MockControl::start(fast_mock()).await?;

    // The first run is offline: every report attempt fails, so nothing is acked.
    for _ in 0..10 {
        mock.shared()
            .fail_next(Rpc::ReportWindows, Status::unavailable("offline"));
    }
    let spool = open_spool(dir.path());
    let first = window_with_aggregates(1, 1);
    assert_eq!(
        spool.commit(&first, &[sample(&first.aggregates[0].key_hash)], true)?,
        CommitOutcome::Stored
    );
    let second = window_with_aggregates(2, 1);
    assert_eq!(
        spool.commit(&second, &[sample(&second.aggregates[0].key_hash)], true)?,
        CommitOutcome::Stored
    );

    let (shutdown, task, reporter) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || reporter.report_retries() >= 1).await?;
    stop(shutdown, task).await?;

    // The agent went down without an ack: both windows and their samples are
    // still on disk and the control plane never saw them.
    let stats = spool.stats();
    assert_eq!(stats.windows, 2, "the failed run keeps its windows");
    assert_eq!(
        stats.sample_files, 2,
        "the samples survive the failed run too"
    );
    assert!(mock.shared().reports().is_empty(), "no report was accepted");
    assert!(mock.shared().cursor().is_none());
    drop(spool);
    drain_report_failures(&mock).await?;

    // A fresh process re-opens the same directory: the scan finds both windows.
    let spool = open_spool(dir.path());
    assert_eq!(
        spool.stats().windows,
        2,
        "the restart scan recovers the spooled windows"
    );
    let (shutdown, task, _reporter) = spawn_agent(&mock, &spool)?;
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
        "the resumed run reports both spooled windows once"
    );
    let first = reported
        .iter()
        .find(|window| window.window_id == 1)
        .expect("window 1 was reported after the restart");
    assert_eq!(
        first.aggregates.len(),
        1,
        "window 1 keeps its aggregate across the restart"
    );
    assert!(
        !first.samples.is_empty(),
        "the samples are read back from the .smp file after the restart"
    );

    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;
    stop(shutdown, task).await
}

#[tokio::test]
async fn a_restart_with_a_cursor_drops_spooled_windows_without_resubmitting() -> anyhow::Result<()>
{
    let dir = TempDir::new("restart-cursor");
    // The control plane already committed up to window 3 while the agent was down.
    let mock = MockControl::start(MockConfig {
        initial_cursor: Some(3),
        ..fast_mock()
    })
    .await?;

    let spool = open_spool(dir.path());
    for window_id in 1..=3 {
        assert_eq!(
            spool.commit(&window_with_aggregates(window_id, 1), &[], false)?,
            CommitOutcome::Stored
        );
    }
    assert_eq!(spool.stats().windows, 3);

    let (shutdown, task, _reporter) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || {
        mock.shared().calls(Rpc::GetCursor) >= 1
    })
    .await?;
    // §5.6: the server cursor is authoritative, the spool is trimmed before the
    // reporter ever looks at it.
    wait_for(Duration::from_secs(10), || spool.stats().windows == 0).await?;
    assert!(
        mock.shared().reports().is_empty(),
        "windows at or below the cursor are dropped, not resubmitted"
    );

    stop(shutdown, task).await
}

#[tokio::test]
async fn two_runs_do_not_duplicate_a_window() -> anyhow::Result<()> {
    let dir = TempDir::new("restart-no-dup");
    let mock = MockControl::start(fast_mock()).await?;

    // First run: window 1 is committed by the control plane and deleted locally.
    let spool = open_spool(dir.path());
    assert_eq!(
        spool.commit(&window_with_aggregates(1, 1), &[], false)?,
        CommitOutcome::Stored
    );
    let (shutdown, task, _reporter) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(1)
    })
    .await?;
    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;
    stop(shutdown, task).await?;
    drop(spool);
    assert_eq!(submitted_window_ids(&mock), vec![1]);

    // Second run: same directory, same control plane whose cursor is already 1.
    // Re-committing window 1 simulates a crash between the server's commit and
    // the local deletion.
    let spool = open_spool(dir.path());
    assert_eq!(
        spool.commit(&window_with_aggregates(1, 1), &[], false)?,
        CommitOutcome::Stored
    );
    let (shutdown, task, _reporter) = spawn_agent(&mock, &spool)?;
    wait_for(Duration::from_secs(10), || {
        mock.shared().calls(Rpc::GetCursor) >= 2
    })
    .await?;
    wait_for(Duration::from_secs(10), || spool.stats().windows == 0).await?;

    // The window was already committed, so it must not appear on the wire twice.
    let mut seen = HashSet::new();
    for window_id in submitted_window_ids(&mock) {
        assert!(
            seen.insert(window_id),
            "window {window_id} was submitted more than once"
        );
    }
    assert!(seen.contains(&1), "the first run reported window 1");
    assert_eq!(
        mock.shared().committed_rows(),
        1,
        "the control plane stores the row once"
    );

    stop(shutdown, task).await
}

/// E8-4 D9: the persisted epoch survives a restart, and a simulated reboot
/// advances it instead of merging two boots into one window namespace.
#[test]
fn the_persisted_epoch_bumps_once_per_reboot_and_keeps_restarts_resuming() {
    let dir = TempDir::new("restart-epoch");
    let spool_dir = dir.path().join("spool");
    let state_dir = dir.path().join("state");
    let spool_config = || SpoolConfig::new(&spool_dir);

    // Boot A: the very first start resolves epoch 1 and persists it.
    let first = EpochState::new(
        EpochStateMeta {
            machine_id: "machine-1",
            os_boot_id: Some("boot-a"),
        },
        1,
    );
    write_epoch_state(&state_dir, &first).expect("persist the first epoch");
    let spool =
        DiskSpool::open(spool_config(), SpoolIdentity::new(Some("boot-a"), 1)).expect("open spool");
    spool
        .commit(&window_with_aggregates(1, 1), &[], false)
        .expect("commit");
    drop(spool);

    // A restart on the same boot: the state file answers, the epoch is reused
    // and the windows are still the same boot's.
    let persisted = read_epoch_state(&state_dir).expect("read the persisted epoch");
    let resumed = resolve_epoch(&boot_epoch::EpochInputs {
        state: Some(&persisted),
        current_os_boot_id: Some("boot-a"),
        machine_id: "machine-1",
        cursor: None,
        spool_max_epoch: scan_max_epoch(&spool_dir).expect("scan"),
    })
    .expect("resolve a restart");
    assert_eq!(resumed, 1);
    let spool = DiskSpool::open(spool_config(), SpoolIdentity::new(Some("boot-a"), resumed))
        .expect("reopen the spool");
    assert_eq!(
        spool.stats().windows,
        1,
        "the same boot resumes its windows"
    );
    assert_eq!(spool.stats().quarantined_total, 0);
    drop(spool);

    // A simulated reboot: rewrite `epoch.json` with another `os_boot_id`, as the
    // next bootstrap would after reading the new `/proc` boot id.
    let rebooted = EpochState::new(
        EpochStateMeta {
            machine_id: "machine-1",
            os_boot_id: Some("boot-b"),
        },
        2,
    );
    write_epoch_state(&state_dir, &rebooted).expect("persist the rebooted epoch");
    let persisted = read_epoch_state(&state_dir).expect("read the rebooted epoch");
    let next = resolve_epoch(&boot_epoch::EpochInputs {
        state: Some(&persisted),
        current_os_boot_id: Some("boot-b"),
        machine_id: "machine-1",
        cursor: None,
        spool_max_epoch: scan_max_epoch(&spool_dir).expect("scan"),
    })
    .expect("resolve the reboot");
    assert_eq!(next, 2, "a reboot keeps the epoch the bootstrap persisted");

    // The windows of the previous boot are not claimed under the new epoch.
    let spool = DiskSpool::open(spool_config(), SpoolIdentity::new(Some("boot-b"), next))
        .expect("open the spool after the reboot");
    assert_eq!(spool.stats().windows, 0);
    assert_eq!(spool.stats().quarantined_total, 1);
}
