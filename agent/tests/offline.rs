//! E8-3 offline behaviour: an unreachable control plane must not lose windows.
//!
//! `ReportWindows` failures are retried with backoff while the disk spool keeps
//! the windows (§4.4, §6.3); what the control plane eventually sees is the
//! spool's ascending window order, not the order the windows were committed in;
//! and a shutdown taken while the control plane is down leaves the
//! unacknowledged windows on disk for the next run.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop, ReporterStats},
    client::{Rpc, tonic::TonicClient},
    mock::{MockConfig, MockControl, MockHandle, RecordingApply, wait_for, window_report},
    pb,
    spool::{CommitOutcome, DiskSpool, Spool, SpoolConfig, SpoolIdentity},
};
use tonic::Status;

/// Reported window length of the synthetic windows; only its presence in the
/// report matters here.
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

fn open_spool(dir: &Path) -> Arc<DiskSpool> {
    Arc::new(
        DiskSpool::open(SpoolConfig::new(dir), SpoolIdentity::new(Some("boot-a"), 1))
            .expect("open the disk spool"),
    )
}

type AgentTask = tokio::task::JoinHandle<anyhow::Result<()>>;

/// Runs an `AgentLoop` against `mock` that reports from `spool`.
///
/// The deterministic schedule turns the retry delays into 1s then 2s, so an
/// outage made of a couple of injected failures is bounded and cheap to wait
/// for.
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

/// Requests a graceful shutdown and surfaces a failure of the agent loop.
async fn stop(shutdown: tokio::sync::oneshot::Sender<()>, task: AgentTask) -> anyhow::Result<()> {
    let _ = shutdown.send(());
    task.await??;
    Ok(())
}

fn window_ids(mock: &MockHandle) -> Vec<u64> {
    mock.shared()
        .reports()
        .iter()
        .flat_map(|request| request.windows.iter().map(|window| window.window_id))
        .collect()
}

#[tokio::test]
async fn unavailable_reports_are_retried_and_the_spool_survives() -> anyhow::Result<()> {
    let dir = TempDir::new("offline-retry");
    let mock = MockControl::start(fast_mock()).await?;
    // §5.5/§6.3: the first two attempts fail; the window may only be deleted
    // once the control plane has accepted it.
    mock.shared()
        .fail_next(Rpc::ReportWindows, Status::unavailable("boom"));
    mock.shared()
        .fail_next(Rpc::ReportWindows, Status::unavailable("boom"));

    let spool = open_spool(dir.path());
    let (shutdown, task, reporter) = spawn_agent(&mock, &spool)?;
    assert_eq!(
        spool.commit(&window_report(1, WINDOW_MS), &[], false)?,
        CommitOutcome::Stored,
        "the spool accepts the window while the control plane is down"
    );
    assert_eq!(
        spool.stats().windows,
        1,
        "the window is durable before the ack"
    );

    // The two injected 503s cost the deterministic 1s + 2s backoff, so the
    // third attempt is the one that is accepted.
    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(1)
    })
    .await?;
    assert!(
        mock.shared().calls(Rpc::ReportWindows) >= 3,
        "expected at least three attempts, saw {}",
        mock.shared().calls(Rpc::ReportWindows)
    );
    assert!(
        reporter.report_retries() >= 2,
        "expected at least two retries, saw {}",
        reporter.report_retries()
    );

    // The acknowledged window is deleted from the spool.
    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;
    let aggregate_path = dir.path().join(format!("w{:020}.agg", 1));
    assert!(
        !aggregate_path.exists(),
        "the acked window is gone from disk: {}",
        aggregate_path.display()
    );

    // The retried batch was not mangled: the aggregate is still there.
    let reported: Vec<pb::WindowReport> = mock
        .shared()
        .reports()
        .into_iter()
        .flat_map(|request| request.windows)
        .collect();
    let window = reported
        .iter()
        .find(|window| window.window_id == 1)
        .expect("window 1 eventually reached the control plane");
    assert_eq!(
        window.aggregates.len(),
        1,
        "the aggregate survived the outage"
    );
    assert_eq!(
        window.aggregates[0].packets, 2,
        "`window_report(1, ..)` carries packets = window_id + 1"
    );
    assert!(!window.truncated);

    stop(shutdown, task).await
}

#[tokio::test]
async fn windows_are_reported_in_ascending_window_order_after_an_outage() -> anyhow::Result<()> {
    let dir = TempDir::new("offline-order");
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared()
        .fail_next(Rpc::ReportWindows, Status::unavailable("boom"));
    mock.shared()
        .fail_next(Rpc::ReportWindows, Status::unavailable("boom"));
    // Hold the reporter's start until all three windows are on disk: the
    // reporter task is spawned only after `Watch` answers, and the mock delays
    // that answer. Without the hold the reporter could legitimately submit
    // window 3 alone and the test would measure batching instead of the spool's
    // ordering.
    mock.shared()
        .delay_next(Rpc::Watch, Duration::from_millis(300));

    let spool = open_spool(dir.path());
    let (shutdown, task, _reporter) = spawn_agent(&mock, &spool)?;

    // Committed out of order, deliberately: 3, 1, 2.
    for window_id in [3, 1, 2] {
        assert_eq!(
            spool.commit(&window_report(window_id, WINDOW_MS), &[], false)?,
            CommitOutcome::Stored
        );
    }

    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(3)
    })
    .await?;
    assert_eq!(
        window_ids(&mock),
        vec![1, 2, 3],
        "the spool hands windows out in ascending id order, not commit order"
    );

    stop(shutdown, task).await
}

#[tokio::test]
async fn shutdown_while_offline_leaves_windows_on_disk() -> anyhow::Result<()> {
    let dir = TempDir::new("offline-shutdown");
    let mock = MockControl::start(fast_mock()).await?;
    // More failures than the shutdown path can consume: one for the retried
    // batch and one for the single, unretried final report.
    for _ in 0..5 {
        mock.shared()
            .fail_next(Rpc::ReportWindows, Status::unavailable("still down"));
    }

    let spool = open_spool(dir.path());
    let (shutdown, task, reporter) = spawn_agent(&mock, &spool)?;
    assert_eq!(
        spool.commit(&window_report(1, WINDOW_MS), &[], false)?,
        CommitOutcome::Stored
    );

    wait_for(Duration::from_secs(10), || reporter.report_retries() >= 1).await?;
    // The reporter is in its 1s backoff; shutdown ends it, and the final report
    // is a single attempt (never retried) that the injected failures make fail.
    stop(shutdown, task).await?;

    assert_eq!(
        spool.stats().windows,
        1,
        "the unacknowledged window stays in the spool"
    );
    let aggregate_path = dir.path().join(format!("w{:020}.agg", 1));
    assert!(
        aggregate_path.is_file(),
        "the window file is still on disk: {}",
        aggregate_path.display()
    );
    assert!(
        mock.shared().cursor().is_none(),
        "the control plane never committed the window"
    );
    Ok(())
}
