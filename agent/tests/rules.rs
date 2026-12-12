//! E6-a rule execution on the agent side: the rule contract of the plan §3.2
//! (count, priority, ports), the ABI mapping of an applied rule table, the
//! `config_generation` counter, and the `rules_execution` capability.

use std::time::Duration;

use agent::{
    agent_loop::{AgentConfig, AgentLoop},
    client::tonic::TonicClient,
    clock::ClockOffset,
    mock::{MockConfig, MockControl, RecordingApply, config_document, wait_for},
    pb,
    report::ReportSink,
    spool::MemorySpool,
};
use probe_common::MAX_RULE_PORTS;

const WINDOW_NS: u64 = 1_000_000_000;

fn fast_mock() -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    }
}

struct Harness {
    mock: agent::mock::MockHandle,
    apply: RecordingApply,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Harness {
    async fn start(mock: agent::mock::MockHandle) -> anyhow::Result<Self> {
        let apply = RecordingApply::new();
        let sink = ReportSink::new(ClockOffset::sample()?, WINDOW_NS, MemorySpool::shared());
        let client = TonicClient::connect(&mock.client_config())?;
        let mut agent = AgentLoop::new(
            client,
            apply.clone(),
            AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
        )
        .with_spool(sink.spool());

        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            agent
                .run(async move {
                    let _ = rx.await;
                })
                .await?;
            Ok(())
        });
        Ok(Self {
            mock,
            apply,
            shutdown: Some(tx),
            task,
        })
    }

    fn shared(&self) -> &agent::mock::MockShared {
        self.mock.shared()
    }

    async fn wait_for_ack_count(&self, count: usize) -> anyhow::Result<()> {
        wait_for(Duration::from_secs(5), || {
            self.shared().acks().len() >= count
        })
        .await
    }

    async fn stop(mut self) -> anyhow::Result<()> {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.await?
    }
}

/// A rule matching every packet with `priority`, taking `ports` as destination
/// ports (empty = any port).
fn rule(index: u32, priority: u32, ports: Vec<u32>) -> pb::Rule {
    pb::Rule {
        rule_index: index,
        rule_id: format!("rule-{index}"),
        priority,
        enabled: true,
        r#match: Some(pb::RuleMatch {
            family: pb::Family::Ipv4 as i32,
            protocol: pb::L4Protocol::Tcp as i32,
            src_prefix: None,
            dst_addr: None,
            dst_ports: ports,
        }),
        action: pb::Action::Block as i32,
    }
}

/// `config_document()` plus `rules`, so the document still satisfies every
/// §6.2 field rule outside the rule list.
fn document_with(rules: Vec<pb::Rule>) -> pb::ConfigDocument {
    pb::ConfigDocument {
        rules,
        ..config_document()
    }
}

#[tokio::test]
async fn dst_ports_over_the_abi_limit_is_rejected() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    let ports = (1..=MAX_RULE_PORTS as u32 + 1).collect();
    mock.shared()
        .publish(1, document_with(vec![rule(1, 10, ports)]));
    let harness = Harness::start(mock).await?;

    harness.wait_for_ack_count(1).await?;
    let ack = harness.shared().acks()[0].clone();
    assert_eq!(ack.result, pb::AckResult::Rejected as i32);
    assert_eq!(ack.error_code, "config.invalid_document");
    assert!(
        ack.error_detail.contains("rules[0]") && ack.error_detail.contains("dst_ports"),
        "the detail points at the offending rule and field: {}",
        ack.error_detail
    );
    assert!(harness.apply.applied().is_empty(), "nothing was written");
    harness.stop().await
}

#[tokio::test]
async fn twenty_rules_are_applied_with_rule_execution() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    let rules: Vec<pb::Rule> = (1..=20)
        .map(|index| rule(index, index, vec![443]))
        .collect();
    mock.shared().publish(1, document_with(rules));
    let harness = Harness::start(mock).await?;

    wait_for(Duration::from_secs(5), || {
        !harness.shared().register_requests().is_empty()
    })
    .await?;
    let register = harness.shared().register_requests()[0].clone();
    assert!(
        register.capabilities.expect("capabilities").rules_execution,
        "the agent advertises rule execution"
    );

    harness.wait_for_ack_count(1).await?;
    let ack = harness.shared().acks()[0].clone();
    assert_eq!(ack.result, pb::AckResult::Applied as i32);
    assert!(
        ack.degraded_features.is_empty(),
        "an executed rule table is never degraded: {:?}",
        ack.degraded_features
    );

    let applied = harness.apply.applied_rules();
    assert_eq!(applied.len(), 1, "one apply");
    assert_eq!(applied[0].len(), 20, "all twenty rules reach the ABI");
    assert_eq!(
        applied[0]
            .iter()
            .map(|entry| entry.rule_index)
            .collect::<Vec<_>>(),
        (1..=20).collect::<Vec<_>>()
    );
    harness.stop().await
}

#[tokio::test]
async fn disabled_rule_leaves_a_hole_and_priority_order_is_kept() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    // Document order: 30, 10 (disabled), 20, 40 → ABI order 3, 1, 4.
    let mut first = rule(1, 30, vec![]);
    let mut second = rule(2, 10, vec![8080]);
    second.enabled = false;
    let third = rule(3, 20, vec![]);
    let fourth = rule(4, 40, vec![]);
    first.rule_id = "first".to_owned();
    second.rule_id = "second".to_owned();
    mock.shared()
        .publish(1, document_with(vec![first, second, third, fourth]));
    let harness = Harness::start(mock).await?;

    harness.wait_for_ack_count(1).await?;
    let ack = harness.shared().acks()[0].clone();
    assert_eq!(ack.result, pb::AckResult::Applied as i32);
    assert!(ack.degraded_features.is_empty());

    let applied = harness.apply.applied_rules();
    let entries = applied[0].as_slice();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.rule_index)
            .collect::<Vec<_>>(),
        vec![3, 1, 4],
        "disabled rule 2 is a hole; the others are ordered by priority"
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.priority)
            .collect::<Vec<_>>(),
        vec![20, 30, 40]
    );
    harness.stop().await
}

#[tokio::test]
async fn config_generation_increases_on_every_apply() -> anyhow::Result<()> {
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared()
        .publish(1, document_with(vec![rule(1, 10, vec![])]));
    let harness = Harness::start(mock).await?;
    harness.wait_for_ack_count(1).await?;

    // Two more documents, each with a different rule count so content differs.
    harness.shared().publish(
        2,
        document_with(vec![rule(1, 10, vec![]), rule(2, 20, vec![])]),
    );
    wait_for(Duration::from_secs(5), || {
        harness.shared().acks().len() >= 2
    })
    .await?;
    harness.shared().publish(3, document_with(vec![]));
    harness.wait_for_ack_count(3).await?;

    let generations: Vec<u32> = harness
        .apply
        .applied()
        .iter()
        .map(|cfg| cfg.config_generation)
        .collect();
    assert_eq!(
        generations,
        vec![1, 2, 3],
        "every apply advances the generation by one, independent of rule count"
    );
    harness.stop().await
}
