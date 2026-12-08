//! S-B batching limits (§2.7, §5.5): ≥1001 windows go out in more than one
//! batch, a window larger than the message limit is *truncated* (E8-2, D2)
//! instead of being dropped, and the cursor handed back by `ReportWindows`
//! prevents a window from being submitted twice.

use std::time::Duration;

use agent::{
    agent_loop::{AgentConfig, AgentError, AgentLoop},
    client::tonic::TonicClient,
    clock::ClockOffset,
    mock::{MockConfig, MockControl, RecordingApply, wait_for, window_report},
    report::{MAX_WINDOWS_PER_BATCH, ReportSink},
    spool::MemorySpool,
};
use probe::{aggregate::AggRecord, sink::AggSink};
use probe_common::AggKey;

const WINDOW_NS: u64 = 1_000_000_000;

fn fast_mock(initial_cursor: Option<u64>) -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        initial_cursor,
        ..MockConfig::default()
    }
}

fn row(window_id: u64) -> AggRecord {
    AggRecord {
        window_id,
        key: AggKey {
            window_id,
            dst_port: 1000,
            ..AggKey::default()
        },
        count: 1,
        first_seen: window_id * WINDOW_NS,
        last_seen: window_id * WINDOW_NS + 1,
        sample_dropped: false,
        degraded: false,
        window_complete: true,
    }
}

fn agent(
    mock: &agent::mock::MockHandle,
    apply: RecordingApply,
    sink: &ReportSink,
) -> anyhow::Result<AgentLoop<TonicClient, RecordingApply>> {
    Ok(AgentLoop::new(
        TonicClient::connect(&mock.client_config())?,
        apply,
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(sink.spool()))
}

#[tokio::test]
async fn more_than_a_thousand_windows_are_split_into_batches() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock(None)).await?;
    let apply = RecordingApply::new();
    let mut sink = ReportSink::new(ClockOffset::sample()?, WINDOW_NS, MemorySpool::shared());
    let mut agent = agent(&mock, apply, &sink)?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    let rows: Vec<AggRecord> = (1..=1001).map(row).collect();
    sink.write_rows(&rows)?;

    wait_for(Duration::from_secs(20), || {
        mock.shared().cursor() == Some(agent::epoch::wire_window_id(1, 1001))
    })
    .await?;

    let reports = mock.shared().reports();
    assert!(reports.len() >= 2, "1001 windows cannot fit in one batch");
    let mut ids: Vec<u64> = Vec::new();
    for report in &reports {
        assert!(
            report.windows.len() <= MAX_WINDOWS_PER_BATCH,
            "a batch stays within the contract's window count"
        );
        ids.extend(report.windows.iter().map(|window| window.window_id));
    }
    assert_eq!(ids.len(), 1001, "every window is submitted exactly once");
    ids.sort_unstable();
    let expected: Vec<u64> = (1..=1001)
        .map(|window_id| agent::epoch::wire_window_id(1, window_id))
        .collect();
    assert_eq!(ids, expected);

    let _ = tx.send(());
    task.await??;
    Ok(())
}

#[tokio::test]
async fn an_oversize_window_is_truncated_and_the_rest_still_reports() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock(None)).await?;
    let apply = RecordingApply::new();
    let sink = ReportSink::new(ClockOffset::sample()?, WINDOW_NS, MemorySpool::shared());
    let mut agent = agent(&mock, apply, &sink)?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    // One window far beyond the 4 MiB message limit: ~150k aggregates of a
    // 32-byte key each.
    let mut oversize = window_report(1, 1000);
    oversize.aggregates = (0..150_000)
        .map(|index| agent::pb::Aggregate {
            key_hash: vec![(index % 251) as u8; 32],
            packets: 1,
            first_seen_offset_ns: 0,
            last_seen_offset_ns: 999_000_000,
            sample_dropped: false,
            degraded: false,
            direction: agent::pb::Direction::Ingress as i32,
            family: agent::pb::Family::Ipv4 as i32,
            action: agent::pb::Action::Pass as i32,
            reason: 0,
            rule_index: 0,
            src_prefix: vec![
                10,
                0,
                0,
                (index % 251) as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
            dst_addr: vec![10, 0, 2, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            dst_port: 8_080,
            protocol: u32::from(agent::pb::L4Protocol::Tcp as i32 as u8),
        })
        .collect();
    let encoded = prost::Message::encoded_len(&oversize);
    assert!(
        encoded > 4 * 1024 * 1024,
        "the fixture must exceed the 4 MiB limit, got {encoded} bytes"
    );

    sink.spool().commit(&oversize, &[], true)?;
    sink.spool().commit(&window_report(2, 1000), &[], true)?;

    wait_for(Duration::from_secs(20), || {
        mock.shared().cursor() == Some(2)
    })
    .await?;

    // E8-2 truncation moved into the reporter's pre-send fit check; the
    // assertion below verifies the same property end to end.
    let reported: Vec<agent::pb::WindowReport> = mock
        .shared()
        .reports()
        .iter()
        .flat_map(|report| report.windows.clone())
        .collect();
    let ids: Vec<u64> = reported.iter().map(|window| window.window_id).collect();
    assert_eq!(
        ids,
        vec![1, 2],
        "the oversize window is truncated and still reported, not dropped"
    );
    let first = &reported[0];
    assert!(
        first.truncated,
        "a window that lost rows to the byte budget is marked truncated"
    );
    assert!(
        !first.aggregates.is_empty(),
        "truncation keeps a prefix of the aggregates"
    );
    let wire = prost::Message::encoded_len(first);
    assert!(
        wire <= agent::report::MAX_BATCH_BYTES,
        "the truncated window fits the batch limit, got {wire} bytes"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}

#[tokio::test]
async fn windows_at_or_below_the_cursor_are_never_resubmitted() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock(Some(3))).await?;
    let apply = RecordingApply::new();
    let sink = ReportSink::new(ClockOffset::sample()?, WINDOW_NS, MemorySpool::shared());
    let mut agent = agent(&mock, apply, &sink)?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await?;
        Ok::<(), AgentError>(())
    });

    for window_id in 1..=5 {
        sink.spool()
            .commit(&window_report(window_id, 1000), &[], true)?;
    }

    wait_for(Duration::from_secs(10), || {
        mock.shared().cursor() == Some(5)
    })
    .await?;

    let ids: Vec<u64> = mock
        .shared()
        .reports()
        .iter()
        .flat_map(|report| report.windows.iter().map(|window| window.window_id))
        .collect();
    assert_eq!(
        ids,
        vec![4, 5],
        "§5.6: the control plane's cursor is authoritative, so 1..=3 are skipped"
    );

    let _ = tx.send(());
    task.await??;
    Ok(())
}
