//! §4.6: a configuration envelope that arrives while a data-path window is open
//! becomes pending; it is applied, and only then acknowledged, when that window
//! closes.  With no window open it is applied immediately.
//!
//! The data plane is a [`RecordingApply`] plus a controllable "window is open"
//! flag so the tests can hold the window open across several agent iterations.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop, ApplyFailure, ConfigApply},
    client::tonic::TonicClient,
    driver::DataPlane,
    mock::{MockConfig, MockControl, RecordingApply, config_document, wait_for, window_report},
    pb,
    spool::{MemorySpool, Spool},
};
use probe_common::ProbeConfig;

/// The synthetic windows the fake data plane emits.
const WINDOW_MS: u32 = 1_000;
const WINDOW_NS: u64 = WINDOW_MS as u64 * 1_000_000;

/// Observable order of the two events that must not be inverted: the window is
/// emitted before the deferred config is applied, and the ACK follows the apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    WindowClosed(u64),
    Applied,
}

/// A [`DataPlane`] whose window can be held open from the test.
#[derive(Clone)]
struct DeferredPlane {
    inner: RecordingApply,
    open: Arc<AtomicBool>,
    emitted: Arc<AtomicBool>,
    next_window: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<Event>>>,
    /// Emit an aggregate-less window when the close is observed (test c sets
    /// this to `false` to model a window that closes with no rows at all).
    emit_window: Arc<AtomicBool>,
    spool: Arc<dyn Spool>,
}

impl DeferredPlane {
    fn new(spool: Arc<dyn Spool>, window_open: bool) -> Self {
        Self {
            inner: RecordingApply::new(),
            open: Arc::new(AtomicBool::new(window_open)),
            emitted: Arc::new(AtomicBool::new(!window_open)),
            next_window: Arc::new(AtomicU64::new(1)),
            events: Arc::new(Mutex::new(Vec::new())),
            emit_window: Arc::new(AtomicBool::new(true)),
            spool,
        }
    }

    fn open_window(&self) {
        self.open.store(true, Ordering::Relaxed);
        self.emitted.store(false, Ordering::Relaxed);
    }

    fn close_window(&self) {
        self.open.store(false, Ordering::Relaxed);
    }

    fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn apply_calls(&self) -> usize {
        self.inner.calls()
    }

    fn applied_window_ns(&self) -> Vec<u64> {
        self.inner
            .applied()
            .iter()
            .map(|config| config.window_ns)
            .collect()
    }

    fn push_event(&self, event: Event) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }

    /// Emits the closed window exactly once after the window flag drops.
    fn emit_close_if_due(&self) {
        if self.open.load(Ordering::Relaxed) || self.emitted.swap(true, Ordering::Relaxed) {
            return;
        }
        let window_id = self.next_window.fetch_add(1, Ordering::Relaxed);
        if self.emit_window.load(Ordering::Relaxed) {
            self.spool
                .commit(&window_report(window_id, WINDOW_MS), &[], false)
                .expect("commit the window the data plane closed");
        }
        self.push_event(Event::WindowClosed(window_id));
    }
}

impl ConfigApply for DeferredPlane {
    fn apply(
        &mut self,
        cfg: &ProbeConfig,
        rules: &[probe_common::RuleEntry],
    ) -> Result<ProbeConfig, ApplyFailure> {
        let applied = self.inner.apply(cfg, rules)?;
        self.push_event(Event::Applied);
        Ok(applied)
    }

    fn applied_version(&self) -> u64 {
        self.inner.applied_version()
    }

    fn config_state(&self) -> pb::ConfigState {
        self.inner.config_state()
    }

    fn set_config_state(&mut self, state: pb::ConfigState) {
        self.inner.set_config_state(state);
    }
}

impl DataPlane for DeferredPlane {
    fn config(&self) -> ProbeConfig {
        self.inner.config()
    }

    fn open_window_deadline(&mut self, now_ns: u64) -> Option<u64> {
        if self.open.load(Ordering::Relaxed) {
            Some(now_ns + WINDOW_NS)
        } else {
            None
        }
    }

    fn drain(&mut self) {
        self.inner.drain();
    }

    fn tick(&mut self, now_ns: u64) -> anyhow::Result<()> {
        self.inner.tick(now_ns)?;
        self.emit_close_if_due();
        Ok(())
    }

    fn flush_pending(&mut self) -> anyhow::Result<()> {
        self.inner.flush_pending()
    }

    fn shutdown(&mut self) -> anyhow::Result<probe::pipeline::Summary> {
        self.inner.shutdown()
    }
}

struct Harness {
    mock: agent::mock::MockHandle,
    plane: DeferredPlane,
    spool: Arc<dyn Spool>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Harness {
    async fn start(window_open: bool) -> anyhow::Result<Self> {
        let mock = MockControl::start(MockConfig {
            heartbeat_interval_ms: 40,
            idle_heartbeat_interval_ms: 40,
            ..MockConfig::default()
        })
        .await?;
        let spool = MemorySpool::shared();
        let spool_handle: Arc<dyn Spool> = spool.clone();
        let plane = DeferredPlane::new(spool_handle, window_open);
        let client = TonicClient::connect(&mock.client_config())?;
        let mut agent = AgentLoop::new(
            client,
            plane.clone(),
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
        wait_for(Duration::from_secs(10), || {
            mock.shared().calls(agent::client::Rpc::Register) > 0
        })
        .await?;
        Ok(Self {
            mock,
            plane,
            spool,
            shutdown: Some(shutdown),
            task,
        })
    }

    fn heartbeats_reporting(&self, state: pb::ConfigState, version: u64) -> bool {
        self.mock.shared().heartbeats().iter().any(|heartbeat| {
            heartbeat.config_state == state as i32 && heartbeat.current_version == version
        })
    }

    fn acks(&self) -> Vec<pb::AckConfigRequest> {
        self.mock.shared().acks()
    }

    async fn stop(mut self) -> anyhow::Result<()> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.await?
    }
}

/// (a) an envelope that arrives mid-window is not applied and not acked until
/// the window closes; the ACK comes after the window emission.
#[tokio::test]
async fn config_arriving_mid_window_is_applied_and_acked_after_the_window_closes()
-> anyhow::Result<()> {
    let harness = Harness::start(true).await?;
    harness.mock.shared().publish(1, config_document());

    // The heartbeat keeps reporting APPLYING while the config is pending.
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applying, 0)
    })
    .await?;
    assert_eq!(harness.plane.apply_calls(), 0, "nothing may be applied yet");
    assert!(
        harness.acks().is_empty(),
        "a pending config must not be acked"
    );
    assert_eq!(harness.spool.stats().windows, 0, "no window closed yet");
    assert!(harness.plane.events().is_empty());

    // Close the window: the loop sees the boundary, emits it, applies, then acks.
    harness.plane.close_window();
    wait_for(Duration::from_secs(5), || !harness.acks().is_empty()).await?;

    let acks = harness.acks();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].version, 1);
    assert_eq!(acks[0].result, pb::AckResult::Applied as i32);
    assert_eq!(
        harness.plane.applied_window_ns(),
        vec![WINDOW_NS],
        "the published config reaches the data path only after the window closed"
    );
    assert_eq!(
        harness.plane.events(),
        vec![Event::WindowClosed(1), Event::Applied],
        "the window must be emitted before the deferred config is applied (and acked)"
    );
    // The reporter picks the committed window up and sends it to the mock.
    wait_for(Duration::from_secs(5), || {
        !harness.mock.shared().reports().is_empty()
    })
    .await?;
    let reported: Vec<u64> = harness
        .mock
        .shared()
        .reports()
        .iter()
        .flat_map(|request| request.windows.iter().map(|window| window.window_id))
        .collect();
    assert!(
        reported.contains(&1),
        "the window emitted before the ACK reaches the control plane: {reported:?}"
    );
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applied, 1)
    })
    .await?;

    harness.stop().await
}

/// (b) a `window_ms` change is deferred exactly like any other field.
#[tokio::test]
async fn window_ms_change_is_deferred_until_the_window_closes() -> anyhow::Result<()> {
    let harness = Harness::start(false).await?;
    harness.mock.shared().publish(1, config_document());
    wait_for(Duration::from_secs(5), || !harness.acks().is_empty()).await?;
    assert_eq!(harness.plane.applied_window_ns(), vec![WINDOW_NS]);

    // Open a window, then push a config that changes the window length.
    harness.plane.open_window();
    let mut longer = config_document();
    longer.window_ms = 2_000;
    longer.src_prefix_v4 = 24;
    longer.src_prefix_v6 = 64;
    harness.mock.shared().publish(2, longer);

    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applying, 1)
    })
    .await?;
    assert_eq!(
        harness.acks().len(),
        1,
        "version 2 is still pending and must not be acked"
    );
    assert_eq!(
        harness.plane.apply_calls(),
        1,
        "the open window keeps the old width"
    );

    harness.plane.close_window();
    wait_for(Duration::from_secs(5), || harness.acks().len() == 2).await?;
    let acks = harness.acks();
    assert_eq!(acks[1].version, 2);
    assert_eq!(acks[1].result, pb::AckResult::Applied as i32);
    assert_eq!(
        harness.plane.applied_window_ns(),
        vec![WINDOW_NS, 2 * WINDOW_NS],
        "the new window_ms reaches the data path after the window closes"
    );
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applied, 2)
    })
    .await?;

    harness.stop().await
}

/// (c) a window that closes with no aggregate rows still rotates and still
/// releases the pending configuration.
#[tokio::test]
async fn an_empty_window_close_still_applies_the_pending_config() -> anyhow::Result<()> {
    let harness = Harness::start(false).await?;
    harness.plane.emit_window.store(false, Ordering::Relaxed);
    harness.mock.shared().publish(1, config_document());
    wait_for(Duration::from_secs(5), || !harness.acks().is_empty()).await?;

    harness.plane.open_window();
    let mut second = config_document();
    second.window_ms = 2_000;
    second.src_prefix_v4 = 16;
    harness.mock.shared().publish(2, second);
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applying, 1)
    })
    .await?;
    assert_eq!(harness.acks().len(), 1);

    // The window closes without, and commits, any row: the pending config still
    // applies because the boundary itself is the trigger.
    harness.plane.close_window();
    wait_for(Duration::from_secs(5), || harness.acks().len() == 2).await?;
    assert_eq!(harness.acks()[1].version, 2);
    assert_eq!(
        harness.plane.applied_window_ns(),
        vec![WINDOW_NS, 2 * WINDOW_NS]
    );
    assert_eq!(
        harness.spool.stats().windows,
        0,
        "an empty window emits no spool entry"
    );
    assert_eq!(
        harness.plane.events(),
        vec![Event::Applied, Event::WindowClosed(1), Event::Applied],
        "the first apply is the immediate one; the empty close is still a boundary \
         before the deferred apply"
    );

    harness.stop().await
}

/// (d) with no window open, the config is applied and acked immediately.
#[tokio::test]
async fn config_without_an_open_window_is_applied_immediately() -> anyhow::Result<()> {
    let harness = Harness::start(false).await?;
    harness.mock.shared().publish(1, config_document());
    wait_for(Duration::from_secs(5), || !harness.acks().is_empty()).await?;

    assert_eq!(harness.plane.apply_calls(), 1);
    assert_eq!(
        harness.plane.events(),
        vec![Event::Applied],
        "no window was open, so no window emission precedes the apply"
    );
    assert_eq!(harness.plane.applied_window_ns(), vec![WINDOW_NS]);
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applied, 1)
    })
    .await?;

    harness.stop().await
}

/// (e) shutdown with a pending config does not lose it silently: it is neither
/// applied nor acked, and the control plane resends it to the next process.
#[tokio::test]
async fn shutdown_with_a_pending_config_drops_it_without_acking() -> anyhow::Result<()> {
    let harness = Harness::start(true).await?;
    harness.mock.shared().publish(1, config_document());
    wait_for(Duration::from_secs(5), || {
        harness.heartbeats_reporting(pb::ConfigState::Applying, 0)
    })
    .await?;
    assert_eq!(harness.plane.apply_calls(), 0);

    // Keep observing the doubles after the loop consumed its own copies.
    let plane = harness.plane.clone();
    let shared = harness.mock.shared().clone();
    harness.stop().await?;

    assert!(
        shared.acks().is_empty(),
        "a config that was never applied must not be acked"
    );
    assert_eq!(
        plane.apply_calls(),
        0,
        "the pending config is dropped, not applied during shutdown"
    );
    Ok(())
}
