//! E8-4 C: the graceful-shutdown order must be
//! `flush the data plane → final report → exit`.
//!
//! The data plane closes and commits its last open window inside
//! `DataPlane::shutdown` (`Session::shutdown`).  If the final report ran first,
//! that window would be committed to the spool *after* the one chance to report
//! it, and it would only be sent by the next process — the bug E8-4 fixes.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop, ApplyFailure, ConfigApply},
    client::tonic::TonicClient,
    driver::DataPlane,
    mock::{MockConfig, MockControl, RecordingApply, wait_for, window_report},
    spool::{MemorySpool, Spool},
};
use probe_common::ProbeConfig;

/// The reported window length of the synthetic window.
const WINDOW_MS: u32 = 1_000;

/// A data plane whose only effect is the one that caused the bug: it commits a
/// window to the spool from [`DataPlane::shutdown`], exactly like the real
/// session does with the window it closes at exit.
///
/// Everything else is delegated to [`RecordingApply`], so the loop's regular
/// config handling is unchanged.
#[derive(Default)]
struct FlushOnShutdown {
    inner: RecordingApply,
    spool: Option<Arc<dyn Spool>>,
    shutdowns: Arc<AtomicU64>,
}

impl FlushOnShutdown {
    fn new(spool: Arc<dyn Spool>) -> Self {
        Self {
            inner: RecordingApply::new(),
            spool: Some(spool),
            shutdowns: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl ConfigApply for FlushOnShutdown {
    fn apply(
        &mut self,
        cfg: &ProbeConfig,
        rules: &[probe_common::RuleEntry],
    ) -> Result<ProbeConfig, ApplyFailure> {
        self.inner.apply(cfg, rules)
    }

    fn applied_version(&self) -> u64 {
        self.inner.applied_version()
    }

    fn config_state(&self) -> agent::pb::ConfigState {
        self.inner.config_state()
    }
}

impl DataPlane for FlushOnShutdown {
    fn config(&self) -> ProbeConfig {
        self.inner.config()
    }

    fn drain(&mut self) {
        self.inner.drain();
    }

    fn tick(&mut self, now_ns: u64) -> anyhow::Result<()> {
        self.inner.tick(now_ns)
    }

    fn flush_pending(&mut self) -> anyhow::Result<()> {
        self.inner.flush_pending()
    }

    fn shutdown(&mut self) -> anyhow::Result<probe::pipeline::Summary> {
        self.shutdowns.fetch_add(1, Ordering::Relaxed);
        if let Some(spool) = &self.spool {
            spool
                .commit(&window_report(1, WINDOW_MS), &[], false)
                .expect("commit the window the data plane closes at exit");
        }
        Ok(probe::pipeline::Summary::default())
    }
}

#[tokio::test]
async fn shutdown_flushes_the_data_plane_before_the_final_report() -> anyhow::Result<()> {
    let mock = MockControl::start(MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    })
    .await?;
    let spool = MemorySpool::shared();
    let client = TonicClient::connect(&mock.client_config())?;
    let mut agent = AgentLoop::new(
        client,
        FlushOnShutdown::new(spool.clone()),
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(spool.clone())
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

    // Let the loop register before the shutdown; the final report needs a
    // client that is past the identity handshake.
    wait_for(Duration::from_secs(10), || {
        mock.shared().calls(agent::client::Rpc::Register) > 0
    })
    .await?;
    let _ = shutdown.send(());
    task.await??;

    let requests = mock.shared().reports();
    let reported: Vec<u64> = requests
        .iter()
        .flat_map(|request| request.windows.iter().map(|window| window.window_id))
        .collect();
    assert_eq!(
        reported,
        vec![1],
        "the window the data plane closed at exit must be in the final report"
    );
    let window = &requests.last().expect("the final report was sent").windows[0];
    assert!(!window.complete, "shutdown reports are partial by contract");
    assert_eq!(spool.stats().windows, 0, "the acknowledged window is gone");
    Ok(())
}
