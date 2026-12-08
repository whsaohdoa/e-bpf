//! S-B retry behaviour (§2.6, §12.1): retryable statuses back off along the
//! contract's table, `x-retry-after-ms` wins over the local schedule, and a
//! fatal status stops the agent without further requests.

use std::{sync::Arc, time::Duration};

use agent::{
    agent_loop::{AgentConfig, AgentError, AgentLoop},
    client::{Rpc, tonic::TonicClient},
    clock::{ClockOffset, ManualSleeper, Sleeper},
    error::ServerErrorCode,
    mock::{MockConfig, MockControl, RecordingApply, config_document, wait_for, window_report},
    report::ReportSink,
    spool::{MemorySpool, Spool},
};

const WINDOW_NS: u64 = 1_000_000_000;
const WINDOW_MS: u32 = 1_000;

fn fast_mock() -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    }
}

fn spooled_agent(
    mock: &agent::mock::MockHandle,
    apply: RecordingApply,
    sleeper: Arc<ManualSleeper>,
    spool: Arc<dyn Spool>,
) -> anyhow::Result<AgentLoop<TonicClient, RecordingApply>> {
    Ok(AgentLoop::new(
        TonicClient::connect(&mock.client_config())?,
        apply,
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(spool)
    // The contract's milliseconds are asserted below, so the §2.6 jitter is
    // off here only; a deployed agent keeps the jitter on.
    .with_deterministic_backoff()
    .with_sleeper(sleeper as Arc<dyn Sleeper>))
}

fn agent(
    mock: &agent::mock::MockHandle,
    apply: RecordingApply,
    sleeper: Arc<ManualSleeper>,
) -> anyhow::Result<AgentLoop<TonicClient, RecordingApply>> {
    let sink = ReportSink::new(ClockOffset::sample()?, WINDOW_NS, MemorySpool::shared());
    spooled_agent(mock, apply, sleeper, sink.spool())
}

/// Puts `windows` on the spool before the agent starts, as an offline agent
/// would have left them.
fn seed(spool: &dyn Spool, windows: &[u64]) -> anyhow::Result<()> {
    for &window_id in windows {
        spool.commit(&window_report(window_id, WINDOW_MS), &[], false)?;
    }
    Ok(())
}

fn spawn(
    mut agent: AgentLoop<TonicClient, RecordingApply>,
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

#[tokio::test]
async fn unavailable_is_retried_along_the_register_schedule() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());
    // The first two Register attempts fail; the third succeeds.
    mock.shared()
        .fail_next(Rpc::Register, tonic::Status::unavailable("try again"));
    mock.shared()
        .fail_next(Rpc::Register, tonic::Status::unavailable("try again"));

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let mut agent = agent(&mock, apply.clone(), sleeper.clone())?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    wait_for(Duration::from_secs(5), || !apply.applied().is_empty()).await?;
    assert_eq!(mock.shared().calls(Rpc::Register), 3);

    // §2.6: Register backs off 1s, 2s, 4s, capped at 10s.
    let delays = sleeper.requested();
    assert_eq!(
        delays,
        vec![Duration::from_secs(1), Duration::from_secs(2)],
        "the register schedule is transcribed from the contract, not invented"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

#[tokio::test]
async fn deadline_exceeded_is_retried_along_the_get_config_schedule() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());
    mock.shared()
        .fail_next(Rpc::GetConfig, tonic::Status::deadline_exceeded("too slow"));

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let mut agent = agent(&mock, apply.clone(), sleeper.clone())?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    wait_for(Duration::from_secs(5), || !apply.applied().is_empty()).await?;
    assert_eq!(mock.shared().calls(Rpc::GetConfig), 2);
    assert_eq!(
        sleeper.requested(),
        vec![Duration::from_secs(2)],
        "GetConfig starts at 2s per §2.6"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

#[tokio::test]
async fn retry_after_ms_wins_over_the_local_schedule() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let mut status = tonic::Status::unavailable("busy, come back later");
    status
        .metadata_mut()
        .insert("x-retry-after-ms", "3000".parse().unwrap());
    mock.shared().fail_next(Rpc::Register, status);

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let mut agent = agent(&mock, apply.clone(), sleeper.clone())?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    wait_for(Duration::from_secs(5), || !apply.applied().is_empty()).await?;
    assert_eq!(
        sleeper.requested().first().copied(),
        Some(Duration::from_secs(3)),
        "the server's hint replaces the local backoff, as §5 of the stage spec requires"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

#[tokio::test]
async fn a_revoked_agent_stops_without_further_requests() -> anyhow::Result<()> {
    let mock = MockControl::start(MockConfig {
        revoked: true,
        ..fast_mock()
    })
    .await?;
    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let mut agent = agent(&mock, apply.clone(), sleeper)?;

    let error = agent
        .run(std::future::pending::<()>())
        .await
        .expect_err("a revoked agent must exit non-zero instead of reporting");

    match error {
        AgentError::Fatal { code, .. } => {
            assert_eq!(code, ServerErrorCode::AgentRevoked);
        }
        other => panic!("expected a fatal error, got {other:?}"),
    }
    assert_eq!(mock.shared().calls(Rpc::GetCursor), 0);
    assert_eq!(mock.shared().calls(Rpc::GetConfig), 0);
    assert_eq!(mock.shared().calls(Rpc::Heartbeat), 0);
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 0);
    assert_eq!(apply.calls(), 0);

    Ok(())
}

/// §12.2: `x-retry-after-ms` on `ReportWindows` wins over the local schedule.
#[tokio::test]
async fn report_retry_after_ms_wins_over_the_local_schedule() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let spool = MemorySpool::shared();
    seed(&*spool, &[1])?;
    let mut status = tonic::Status::unavailable("busy, come back later");
    status
        .metadata_mut()
        .insert("x-retry-after-ms", "3000".parse().unwrap());
    mock.shared().fail_next(Rpc::ReportWindows, status);

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let agent = spooled_agent(&mock, apply, sleeper.clone(), spool)?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || stats.batches_reported() >= 1).await?;
    assert_eq!(
        sleeper.requested().first().copied(),
        Some(Duration::from_secs(3)),
        "the server's hint replaces the local backoff"
    );
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 2);

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §6.2: `INTERNAL` is retried a bounded number of times; the windows stay on
/// the spool instead of being dead-lettered.
#[tokio::test]
async fn internal_is_retried_five_times_then_the_windows_stay_on_the_spool() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());
    for _ in 0..5 {
        mock.shared()
            .fail_next(Rpc::ReportWindows, tonic::Status::internal("boom"));
    }

    let spool = MemorySpool::shared();
    seed(&*spool, &[1])?;

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let agent = spooled_agent(&mock, apply, sleeper.clone(), spool.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || stats.batches_reported() >= 1).await?;
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 6);
    assert_eq!(stats.report_retries(), 5);
    assert_eq!(
        sleeper.requested(),
        vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            // The fifth `INTERNAL` hits the attempt limit, so the bounded hold
            // replaces the 16s step of the regular schedule.
            Duration::from_secs(30),
        ],
        "the report schedule is 1/2/4/…/30s per §2.6"
    );
    assert_eq!(stats.deadlettered(), 0);
    assert_eq!(stats.gap_windows(), 0);
    assert_eq!(spool.stats().windows, 0);

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §12.2: `report.malformed` is never retried; the whole batch is moved to
/// `deadletter/` without being counted as a gap.
#[tokio::test]
async fn report_malformed_dead_letters_the_batch_without_retrying() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let spool = MemorySpool::shared();
    seed(&*spool, &[1, 2])?;
    let mut status = tonic::Status::invalid_argument("bad bytes");
    status
        .metadata_mut()
        .insert("x-error-code", "report.malformed".parse().unwrap());
    mock.shared().fail_next(Rpc::ReportWindows, status);

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let agent = spooled_agent(&mock, apply, sleeper.clone(), spool.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || stats.deadlettered() >= 2).await?;
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 1, "no retry");
    assert_eq!(stats.malformed_batches(), 1);
    assert_eq!(stats.gap_windows(), 0);
    assert_eq!(stats.report_retries(), 0);
    assert_eq!(spool.stats().windows, 0);

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §6.2: `report.batch_too_large` halves the batch window count first and
/// resends, without losing a window.
#[tokio::test]
async fn batch_too_large_is_split_and_resent() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let spool = MemorySpool::shared();
    seed(&*spool, &[1, 2, 3, 4])?;
    let mut status = tonic::Status::resource_exhausted("too large");
    status
        .metadata_mut()
        .insert("x-error-code", "report.batch_too_large".parse().unwrap());
    mock.shared().fail_next(Rpc::ReportWindows, status);

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let agent = spooled_agent(&mock, apply, sleeper.clone(), spool.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || {
        stats.batches_reported() >= 2 && spool.stats().windows == 0
    })
    .await?;

    let batches: Vec<Vec<u64>> = mock
        .shared()
        .reports()
        .iter()
        .map(|request| {
            request
                .windows
                .iter()
                .map(|window| window.window_id)
                .collect()
        })
        .collect();
    assert_eq!(
        batches,
        vec![vec![1, 2], vec![3, 4]],
        "the refused batch is halved; the failed attempt is not a report"
    );
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 3);
    assert_eq!(stats.malformed_batches(), 0);
    assert_eq!(stats.deadlettered(), 0);

    let _ = tx.send(());
    task.await??;
    Ok(())
}

/// §6.2: an unrecognised error is retried three times, then dead-lettered with
/// the gap counted.
#[tokio::test]
async fn an_unknown_error_is_bounded_then_dead_lettered() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());
    for _ in 0..3 {
        mock.shared()
            .fail_next(Rpc::ReportWindows, tonic::Status::unknown("who knows"));
    }

    let spool = MemorySpool::shared();
    seed(&*spool, &[1, 2])?;

    let apply = RecordingApply::new();
    let sleeper = Arc::new(ManualSleeper::new());
    let agent = spooled_agent(&mock, apply, sleeper.clone(), spool.clone())?;
    let stats = agent.reporter_stats();
    let (tx, task) = spawn(agent);

    wait_for(Duration::from_secs(5), || stats.deadlettered() >= 2).await?;
    assert_eq!(mock.shared().calls(Rpc::ReportWindows), 3);
    assert_eq!(stats.report_retries(), 3);
    assert_eq!(stats.deadlettered(), 2);
    assert_eq!(stats.gap_windows(), 2);
    assert_eq!(stats.malformed_batches(), 0);
    assert_eq!(spool.stats().windows, 0);

    let _ = tx.send(());
    task.await??;
    Ok(())
}
