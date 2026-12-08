//! S-B cursor reconciliation (§5.6, §6.4 #6/#7) and §5.5's accounting
//! invariant: the server's cursor is authoritative, including when it moved
//! backwards, and a response whose sums do not add up deletes nothing.
//!
//! `TonicClient` talking to the mock covers "server rejects old windows"; the
//! answers the mock cannot produce (a sum mismatch, a cursor rollback) are
//! tested through a thin scripted wrapper around the real client.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use agent::{
    agent_loop::{AgentConfig, AgentError, AgentLoop},
    client::{ClientError, ControlClient, Rpc, WatchStream, tonic::TonicClient},
    clock::{ManualSleeper, Sleeper},
    mock::{
        MockConfig, MockControl, MockHandle, RecordingApply, config_document, wait_for,
        window_report,
    },
    pb,
    spool::{MemorySpool, Spool},
};
use async_trait::async_trait;

const WINDOW_MS: u32 = 1_000;

fn fast_mock() -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    }
}

/// Scripted `ReportWindows`/`GetCursor` answers; everything else is the mock
/// server.  An empty queue falls through to the real client.
struct ScriptedClient {
    inner: TonicClient,
    script: Arc<Mutex<Script>>,
}

#[derive(Default)]
struct Script {
    reports: VecDeque<pb::ReportWindowsResponse>,
    cursors: VecDeque<pb::GetCursorResponse>,
    /// Answer for the startup handshake.  A test that wants a local
    /// acknowledgement of zero while the mock server's cursor is much higher
    /// (so the agent reports the windows instead of trimming them on resume)
    /// scripts it explicitly.
    startup_cursor: Option<pb::GetCursorResponse>,
    /// The window ids of every `ReportWindows` request, in order.
    sent: Vec<Vec<u64>>,
    /// `GetCursor` calls seen; the startup handshake is the first one.
    cursor_calls: u32,
}

impl Script {
    fn lock(script: &Arc<Mutex<Script>>) -> MutexGuard<'_, Script> {
        script.lock().expect("script lock")
    }
}

#[async_trait]
impl ControlClient for ScriptedClient {
    async fn register(
        &self,
        req: pb::RegisterRequest,
    ) -> Result<pb::RegisterResponse, ClientError> {
        self.inner.register(req).await
    }

    async fn heartbeat(
        &self,
        req: pb::HeartbeatRequest,
    ) -> Result<pb::HeartbeatResponse, ClientError> {
        self.inner.heartbeat(req).await
    }

    async fn get_cursor(
        &self,
        req: pb::GetCursorRequest,
    ) -> Result<pb::GetCursorResponse, ClientError> {
        let scripted = {
            let mut script = Script::lock(&self.script);
            script.cursor_calls += 1;
            if script.cursor_calls == 1 {
                script.startup_cursor.take()
            } else {
                script.cursors.pop_front()
            }
        };
        match scripted {
            Some(response) => Ok(response),
            None => self.inner.get_cursor(req).await,
        }
    }

    async fn get_config(
        &self,
        req: pb::GetConfigRequest,
    ) -> Result<pb::GetConfigResponse, ClientError> {
        self.inner.get_config(req).await
    }

    async fn ack_config(
        &self,
        req: pb::AckConfigRequest,
    ) -> Result<pb::AckConfigResponse, ClientError> {
        self.inner.ack_config(req).await
    }

    async fn report_windows(
        &self,
        req: pb::ReportWindowsRequest,
    ) -> Result<pb::ReportWindowsResponse, ClientError> {
        let ids: Vec<u64> = req.windows.iter().map(|window| window.window_id).collect();
        let response = {
            let mut script = Script::lock(&self.script);
            script.sent.push(ids);
            script.reports.pop_front()
        };
        match response {
            Some(response) => Ok(response),
            None => self.inner.report_windows(req).await,
        }
    }

    async fn watch(&self, req: pb::WatchRequest) -> Result<Option<WatchStream>, ClientError> {
        self.inner.watch(req).await
    }
}

fn build(
    mock: &MockHandle,
    spool: Arc<dyn Spool>,
    script: Arc<Mutex<Script>>,
) -> anyhow::Result<AgentLoop<ScriptedClient, RecordingApply>> {
    let client = ScriptedClient {
        inner: TonicClient::connect(&mock.client_config())?,
        script,
    };
    Ok(AgentLoop::new(
        client,
        RecordingApply::new(),
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(spool)
    .with_deterministic_backoff()
    .with_sleeper(Arc::new(ManualSleeper::new()) as Arc<dyn Sleeper>))
}

fn seed(spool: &dyn Spool, windows: &[u64]) -> anyhow::Result<()> {
    for &window_id in windows {
        spool.commit(&window_report(window_id, WINDOW_MS), &[], false)?;
    }
    Ok(())
}

fn spawn(
    mut agent: AgentLoop<ScriptedClient, RecordingApply>,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), AgentError>>,
) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok(())
    });
    (tx, task)
}

/// §5.5/§6.4 #6 + §12.2: windows the control plane rejects as
/// `report.window_too_old` are deleted one by one and counted as gaps, while the
/// cursor still advances to the server's value.
#[tokio::test]
async fn windows_behind_the_server_cursor_are_deleted_and_counted_as_gaps() -> anyhow::Result<()> {
    let mock = MockControl::start(MockConfig {
        initial_cursor: Some(5_000),
        ..fast_mock()
    })
    .await?;
    mock.shared().publish(1, config_document());

    let script = Arc::new(Mutex::new(Script::default()));
    // The startup handshake answers "nothing committed yet" so the agent does
    // not trim the windows it is about to be handed; the mock server's cursor
    // is still 5000, which makes it reject them as too old.
    Script::lock(&script).startup_cursor = Some(pb::GetCursorResponse {
        last_window_id: Some(0),
        ..Default::default()
    });
    let spool = MemorySpool::shared();
    let agent = build(&mock, spool.clone() as Arc<dyn Spool>, script)?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    // The startup handshake is scripted, so a register call proves the agent is
    // past it.
    wait_for(Duration::from_secs(5), || {
        mock.shared().calls(Rpc::Register) >= 1
    })
    .await?;
    seed(&*spool, &[100, 200])?;

    wait_for(Duration::from_secs(5), || {
        stats.rejected() >= 2 && spool.stats().windows == 0
    })
    .await?;

    assert_eq!(stats.rejected(), 2);
    assert_eq!(
        stats.too_old(),
        2,
        "both rejections say report.window_too_old"
    );
    assert_eq!(stats.gap_windows(), 2);
    assert_eq!(stats.accepted(), 0);
    assert_eq!(stats.malformed_batches(), 0);
    assert_eq!(stats.response_mismatch(), 0);
    assert_eq!(
        mock.shared().calls(Rpc::GetCursor),
        0,
        "only the startup handshake, which was scripted: nothing had to be reconciled"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §5.5: when `accepted + duplicates + rejected != submitted` nothing may be
/// deleted on the response's word; the reporter reconciles through
/// `GetCursor` and resends what the cursor did not cover.
#[tokio::test]
async fn an_inconsistent_response_deletes_nothing_and_reconciles() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let script = Arc::new(Mutex::new(Script::default()));
    {
        let mut script = Script::lock(&script);
        // Submitted 2, accounted for 1: untrustworthy per §5.5.
        script.reports.push_back(pb::ReportWindowsResponse {
            accepted: 1,
            duplicates: 0,
            rejected: 0,
            last_window_id: 1,
            ..Default::default()
        });
        // The authoritative answer: window 1 was committed, send 2 again.
        script.cursors.push_back(pb::GetCursorResponse {
            last_window_id: Some(1),
            ..Default::default()
        });
    }

    let spool = MemorySpool::shared();
    seed(&*spool, &[1, 2])?;
    let agent = build(&mock, spool.clone() as Arc<dyn Spool>, script.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || spool.stats().windows == 0).await?;

    assert_eq!(stats.response_mismatch(), 1);
    assert_eq!(
        stats.batches_reported(),
        1,
        "only the consistent resend counts as a reported batch"
    );
    assert_eq!(stats.accepted(), 1);
    assert_eq!(stats.gap_windows(), 0);
    assert_eq!(
        Script::lock(&script).sent,
        vec![vec![1, 2], vec![2]],
        "nothing was deleted before GetCursor answered; only window 2 is resent"
    );
    assert_eq!(
        mock.shared().cursor(),
        Some(2),
        "the resent window reached the control plane"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §5.6/§6.4 #7: a cursor that moved backwards is a database rollback.  The
/// agent honours it, resends from `cursor + 1` and loses no window.
#[tokio::test]
async fn a_rolled_back_cursor_resends_from_the_server_value() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let script = Arc::new(Mutex::new(Script::default()));
    {
        let mut script = Script::lock(&script);
        script.reports.push_back(pb::ReportWindowsResponse {
            accepted: 1,
            duplicates: 0,
            rejected: 0,
            last_window_id: 1,
            ..Default::default()
        });
        // Committed, but the server then rolls its cursor back to 0.
        script.reports.push_back(pb::ReportWindowsResponse {
            accepted: 1,
            duplicates: 0,
            rejected: 0,
            last_window_id: 0,
            ..Default::default()
        });
        script.cursors.push_back(pb::GetCursorResponse {
            last_window_id: Some(0),
            ..Default::default()
        });
    }

    let spool = MemorySpool::shared();
    seed(&*spool, &[1])?;
    let agent = build(&mock, spool.clone() as Arc<dyn Spool>, script.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    // Window 1 is committed and acknowledged.
    wait_for(Duration::from_secs(5), || {
        stats.batches_reported() >= 1 && spool.stats().windows == 0
    })
    .await?;

    // Window 2 is committed, the server rolls the cursor back, and the
    // rollback must make window 2 pending again.
    seed(&*spool, &[2])?;
    wait_for(Duration::from_secs(5), || {
        stats.batches_reported() >= 3 && spool.stats().windows == 0
    })
    .await?;

    assert_eq!(stats.response_mismatch(), 0, "the sums added up");
    assert_eq!(stats.gap_windows(), 0);
    assert_eq!(
        Script::lock(&script).sent,
        vec![vec![1], vec![2], vec![2]],
        "window 2 is resent with the server's cursor back at 0"
    );
    assert_eq!(
        mock.shared().cursor(),
        Some(2),
        "the resent window reached the control plane"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}
