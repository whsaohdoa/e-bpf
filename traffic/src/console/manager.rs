use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::mpsc::TryRecvError,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    batch::{Batch, BatchItem},
    child::{AckResult, Action, Event, ManagedChild, START_TIMEOUT, valid_id},
    events::Events,
    model::{Draft, Limits, Preset, PresetSummary, ProfileSourceError, RunSnapshot},
    preview::{Catalog, PreviewService},
    store::{RecordClass, WorkspaceStore},
};

pub(crate) struct ApiError(pub u16, pub &'static str);
pub(crate) type ApiResult = Result<Value, ApiError>;

fn draft_error(error: io::Error, fallback: &'static str) -> ApiError {
    let source_error = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<ProfileSourceError>());
    ApiError(400, source_error.map_or(fallback, |error| error.0))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartRequest {
    request_id: String,
    preview_id: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandRequest {
    command_id: String,
    control_revision: u64,
    action: Action,
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    command_id: String,
    status: &'static str,
    control_revision: u64,
    reason: Option<String>,
    evidence: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OfflineRequest {
    request_id: String,
    draft: Draft,
}

struct CommandRecord {
    request: CommandRequest,
    receipt: Receipt,
}

struct Run {
    snapshot: RunSnapshot,
    state: &'static str,
    revision: u64,
    sample: Option<Value>,
    active_ms: u64,
    reason: Option<String>,
    commands: BTreeMap<String, CommandRecord>,
}

impl Run {
    fn new(snapshot: RunSnapshot) -> Self {
        let offline = !snapshot.offline_results.is_empty();
        Self {
            snapshot,
            state: if offline { "completed" } else { "starting" },
            revision: 0,
            sample: offline.then(|| json!({"sent":0,"received":0,"attempted":0,"final":true})),
            active_ms: 0,
            reason: offline.then(|| "offline_validation".into()),
            commands: BTreeMap::new(),
        }
    }

    fn public(&self) -> Value {
        json!({
            "run_id":self.snapshot.run_id, "preview":self.snapshot.preview,
            "state":self.state, "control_revision":self.revision,
            "sample":self.sample, "active_ms":self.active_ms, "reason":self.reason,
            "offline_results":self.snapshot.offline_results,
            "final_statistics":self.sample.as_ref().is_some_and(|sample| sample["final"] == true),
            "receipts":self.commands.values().rev().take(16).map(|command| &command.receipt).collect::<Vec<_>>()
        })
    }
}

struct Active {
    id: String,
    child: ManagedChild,
    deadline: Instant,
    pending: Option<(String, Instant)>,
    stopping: bool,
    forced: bool,
    exited: Option<bool>,
}

pub(crate) struct Manager {
    previews: PreviewService,
    store: WorkspaceStore,
    binary: PathBuf,
    runs: BTreeMap<String, Run>,
    active: Option<Active>,
    locked: bool,
    events: Events,
    batches: BTreeMap<String, Batch>,
}

impl Manager {
    pub fn open(
        path: &Path,
        catalog: Catalog,
        limits: Limits,
        binary: PathBuf,
    ) -> io::Result<Self> {
        let store = WorkspaceStore::open(path, &limits)?;
        let mut runs = BTreeMap::new();
        let mut locked = false;
        for snapshot in store.list_runs()? {
            let mut run = Run::new(snapshot);
            for record in store.read_records(&run.snapshot.run_id)? {
                let record = &record["record"];
                match record["type"].as_str() {
                    Some("receipt") => {
                        if let (Ok(request), Some(receipt)) = (
                            serde_json::from_value::<CommandRequest>(record["request"].clone()),
                            restore_receipt(&record["receipt"]),
                        ) {
                            run.commands.insert(
                                request.command_id.clone(),
                                CommandRecord { request, receipt },
                            );
                        }
                    }
                    Some("run") => {
                        run.state = match record["run"]["state"].as_str() {
                            Some("completed") => "completed",
                            Some("failed") => "failed",
                            Some("stopped") => "stopped",
                            Some("interrupted") => "interrupted",
                            _ => "starting",
                        };
                        run.revision = record["run"]["control_revision"]
                            .as_u64()
                            .unwrap_or_default();
                        run.active_ms = record["run"]["active_ms"].as_u64().unwrap_or_default();
                        run.sample = record["run"]
                            .get("sample")
                            .filter(|v| !v.is_null())
                            .cloned();
                        run.reason = record["run"]["reason"].as_str().map(str::to_owned);
                    }
                    _ => {}
                }
            }
            if run.state == "starting" {
                locked = true;
                run.reason = Some("previous_exit_unconfirmed".into());
            }
            runs.insert(run.snapshot.run_id.clone(), run);
        }
        Ok(Self {
            previews: PreviewService::new(catalog, limits, 1),
            store,
            binary,
            runs,
            active: None,
            locked,
            events: Events::default(),
            batches: BTreeMap::new(),
        })
    }

    pub fn catalog(&self, role: Option<crate::web::Role>) -> ApiResult {
        let mut catalog = self
            .previews
            .catalog_json()
            .map_err(|_| ApiError(500, "catalog_unavailable"))?;
        let presets = self
            .store
            .list_presets()
            .map_err(|_| ApiError(500, "preset_store_unavailable"))?
            .into_iter()
            .map(|preset| PresetSummary {
                preset_id: preset.preset_id,
                name: preset.name,
                revision: preset.revision,
                updated_at: preset.updated_at,
                config_digest: preset.config_digest,
                scenario_id: preset.scenario_id,
                environment_id: preset.environment_id,
                source: preset.source,
            })
            .collect::<Vec<_>>();
        catalog["presets"] = json!(presets);
        catalog["role"] = json!(match role {
            Some(crate::web::Role::Operator) => "operator",
            Some(crate::web::Role::Viewer) => "viewer",
            None => "anonymous",
        });
        Ok(catalog)
    }

    pub fn preview(&mut self, draft: Draft) -> ApiResult {
        self.previews
            .preview(draft, now_ms())
            .map(|preview| json!(preview))
            .map_err(|error| draft_error(error, "invalid_draft"))
    }

    pub fn validate_offline(&mut self, request: OfflineRequest) -> ApiResult {
        if !valid_id(&request.request_id) {
            return Err(ApiError(400, "invalid_id"));
        }
        let snapshot = self
            .previews
            .offline_snapshot(&request.draft, now_ms(), request.request_id)
            .map_err(|error| draft_error(error, "invalid_offline_draft"))?;
        let snapshot = self.store.create_run(&snapshot).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                ApiError(409, "request_id_conflict")
            } else {
                ApiError(507, "workspace_storage")
            }
        })?;
        let id = snapshot.run_id.clone();
        let run = self.runs.entry(id).or_insert_with(|| Run::new(snapshot));
        let value = run.public();
        self.events.publish("evidence", value.clone());
        Ok(value)
    }

    pub fn list(&self) -> Value {
        json!({"runs": self.runs.values().rev().take(100).map(Run::public).collect::<Vec<_>>(),
            "active_run_id":self.active.as_ref().map(|active| &active.id), "isolated":self.locked})
    }

    pub fn run(&self, id: &str) -> ApiResult {
        self.runs
            .get(id)
            .map(Run::public)
            .ok_or(ApiError(404, "run_not_found"))
    }

    pub fn receipt(&self, id: &str, command: &str) -> ApiResult {
        self.runs
            .get(id)
            .and_then(|run| run.commands.get(command))
            .map(|record| json!(record.receipt))
            .ok_or(ApiError(404, "command_not_found"))
    }

    pub fn events(&self, after: Option<u64>) -> Vec<crate::web::SseEvent> {
        self.events.after(after, || self.list())
    }

    pub fn start(&mut self, request: StartRequest) -> ApiResult {
        if !valid_id(&request.request_id) || !valid_id(&request.preview_id) {
            return Err(ApiError(400, "invalid_id"));
        }
        if let Some(run) = self
            .runs
            .values()
            .find(|run| run.snapshot.idempotency_key == request.request_id)
        {
            return if run.snapshot.preview.preview_id == request.preview_id {
                Ok(run.public())
            } else {
                Err(ApiError(409, "request_id_conflict"))
            };
        }
        if self.active.is_some() || self.locked {
            return Err(ApiError(409, "environment_busy"));
        }
        let snapshot = self
            .previews
            .consume(&request.preview_id, now_ms(), 1, request.request_id)
            .map_err(|_| ApiError(409, "preview_unavailable"))?;
        if !snapshot.preview.live_eligible {
            return Err(ApiError(409, "offline_preview"));
        }
        let snapshot = self
            .store
            .create_run(&snapshot)
            .map_err(|_| ApiError(507, "workspace_storage"))?;
        let id = snapshot.run_id.clone();
        let child = ManagedChild::spawn(&self.binary, &snapshot);
        self.runs.insert(id.clone(), Run::new(snapshot));
        match child {
            Ok(child) => {
                self.active = Some(Active {
                    id: id.clone(),
                    child,
                    deadline: Instant::now() + START_TIMEOUT,
                    pending: None,
                    stopping: false,
                    forced: false,
                    exited: None,
                });
                self.publish_run(&id, RecordClass::Control);
            }
            Err(_) => {
                let run = self.runs.get_mut(&id).expect("new run");
                run.state = "failed";
                run.reason = Some("spawn_failed".into());
                self.publish_run(&id, RecordClass::Terminal);
            }
        }
        self.run(&id)
    }

    pub fn command(&mut self, id: &str, request: CommandRequest) -> ApiResult {
        if !valid_id(&request.command_id) {
            return Err(ApiError(400, "invalid_command_id"));
        }
        let run = self
            .runs
            .get_mut(id)
            .ok_or(ApiError(404, "run_not_found"))?;
        let command_id = request.command_id.clone();
        if let Some(record) = run.commands.get(&command_id) {
            return if request == record.request {
                Ok(json!(record.receipt))
            } else {
                Err(ApiError(409, "command_id_conflict"))
            };
        }
        let active = self
            .active
            .as_mut()
            .filter(|active| active.id == id)
            .ok_or(ApiError(409, "run_inactive"))?;
        let stop = request.action.stops();
        if (run.state != "running" && run.state != "paused")
            || (!matches!(request.action, Action::EmergencyStop)
                && request.control_revision != run.revision)
            || (!stop && active.pending.is_some())
        {
            return Err(ApiError(409, "control_conflict"));
        }
        let limit = if stop { 65 } else { 64 };
        if run.commands.len() >= limit {
            return Err(ApiError(409, "command_limit"));
        }
        if let Some((superseded, _)) = active.pending.take() {
            let receipt = &mut run
                .commands
                .get_mut(&superseded)
                .expect("pending receipt")
                .receipt;
            receipt.status = "unknown";
            receipt.reason = Some("superseded_by_stop".into());
        }
        let sent = active
            .child
            .command(command_id.clone(), request.action.clone())
            .is_ok();
        let mut receipt = Receipt {
            command_id: command_id.clone(),
            status: if sent { "accepted" } else { "unknown" },
            control_revision: run.revision,
            reason: (!sent).then(|| "sender_pipe_closed".into()),
            evidence: None,
        };
        if stop {
            active.stopping = true;
            active.deadline = Instant::now() + Duration::from_secs(2);
            run.state = "stopping";
            run.revision += 1;
            receipt.control_revision = run.revision;
            if !sent {
                active.child.close_input();
            }
        }
        if sent {
            active.pending = Some((command_id.clone(), Instant::now() + Duration::from_secs(2)));
        }
        run.commands.insert(
            command_id.clone(),
            CommandRecord {
                request,
                receipt: receipt.clone(),
            },
        );
        self.publish_receipt(id, &command_id);
        if stop {
            self.publish_run(id, RecordClass::Control);
        }
        Ok(json!(receipt))
    }

    pub fn batch(&mut self, request_id: String, item: BatchItem) -> ApiResult {
        if !valid_id(&request_id) {
            return Err(ApiError(400, "invalid_id"));
        }
        Batch::validate(&item, &Limits::default()).map_err(|_| ApiError(400, "invalid_batch"))?;
        if self.batches.values().any(|batch| batch.state == "running") {
            return Err(ApiError(409, "batch_active"));
        }
        let batch = Batch {
            batch_id: format!("batch-{}", now_ms()),
            state: "queued".into(),
            items: vec![item],
            current: 0,
            canceled: 0,
        };
        let result = serde_json::to_value(&batch).map_err(|_| ApiError(500, "batch_encode"))?;
        self.batches.insert(batch.batch_id.clone(), batch);
        Ok(result)
    }

    pub fn batch_action(&mut self, id: &str, action: &str) -> ApiResult {
        let batch = self
            .batches
            .get_mut(id)
            .ok_or(ApiError(404, "batch_not_found"))?;
        match action {
            "cancel_remaining" | "emergency_stop" => {
                batch.canceled = batch.items.len().saturating_sub(batch.current) as u32;
                batch.state = "canceled".into();
                if action == "emergency_stop"
                    && let Some(active) = self.active.as_mut()
                {
                    if let Some(run) = self.runs.get_mut(&active.id) {
                        run.state = "stopping";
                        run.reason = Some("emergency_stop".into());
                    }
                    active.stopping = true;
                    active.forced = true;
                    let _ = active.child.kill();
                }
            }
            "continue" if batch.state == "stopped" => batch.state = "queued".into(),
            _ => return Err(ApiError(400, "invalid_batch_action")),
        }
        serde_json::to_value(batch).map_err(|_| ApiError(500, "batch_encode"))
    }

    pub fn get_preset(&self, id: &str) -> ApiResult {
        self.store
            .read_preset(id)
            .map(|preset| json!(preset))
            .map_err(|error| {
                if error.kind() == io::ErrorKind::InvalidInput {
                    ApiError(400, "invalid_preset_id")
                } else if error.kind() == io::ErrorKind::NotFound {
                    ApiError(404, "preset_not_found")
                } else {
                    ApiError(500, "preset_store_unavailable")
                }
            })
    }

    pub fn preset(&mut self, id: String, name: String, draft: Draft) -> ApiResult {
        if !valid_id(&id) {
            return Err(ApiError(400, "invalid_preset_id"));
        }
        if name.trim().is_empty()
            || name.len() > 128
            || name.chars().any(|character| character.is_control())
        {
            return Err(ApiError(400, "invalid_preset_name"));
        }
        let config_digest = self
            .previews
            .preset_digest(&draft)
            .map_err(|error| draft_error(error, "invalid_draft"))?;
        let timestamp = now_ms().to_string();
        let preset = Preset {
            preset_id: id,
            name: name.trim().to_owned(),
            revision: 1,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            scenario_id: draft.scenario_id.clone(),
            environment_id: draft.environment_id.clone(),
            config_digest,
            draft,
            source: "console".into(),
        };
        self.store.create_preset(&preset).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                ApiError(409, "preset_exists")
            } else {
                ApiError(500, "preset_store_write_failed")
            }
        })?;
        Ok(json!(preset))
    }

    pub fn verifications(
        &mut self,
        id: &str,
        request: super::verification::VerificationRequest,
    ) -> ApiResult {
        let run = self.runs.get(id).ok_or(ApiError(404, "run_not_found"))?;
        if !run.snapshot.offline_results.is_empty() {
            return Err(ApiError(409, "no_sent_traffic"));
        }
        let scenario = super::child::snapshot_scenario(&run.snapshot)
            .map_err(|_| ApiError(500, "snapshot_invalid"))?;
        let profiles = &run.snapshot.preview.profiles;
        let destinations = profiles
            .iter()
            .enumerate()
            .filter_map(|(index, profile)| {
                profile.packet.as_ref().map(|p| p.message.ports(index).1)
            })
            .collect::<std::collections::BTreeSet<_>>();
        if !destinations.is_empty() && destinations.len() != profiles.len() {
            return Err(ApiError(409, "ambiguous_profile_destinations"));
        }
        let root = std::env::temp_dir();
        let (mut record, _) = super::verification::verify_csv(
            &scenario,
            run.snapshot.preview.planned,
            &request,
            &root,
            Limits::default().max_scenario_bytes,
        )
        .map_err(|_| ApiError(400, "verification_invalid"))?;
        record.run_id = id.into();
        serde_json::to_value(record).map_err(|_| ApiError(500, "verification_encode"))
    }

    pub fn export(&self, id: &str) -> ApiResult {
        let run = self.runs.get(id).ok_or(ApiError(404, "run_not_found"))?;
        let records = self
            .store
            .read_records(id)
            .map_err(|_| ApiError(404, "run_not_found"))?;
        super::export::evidence(&run.public(), &records, &std::env::temp_dir())
            .map(|bytes| json!({"run_id":id,"manifest":String::from_utf8_lossy(&bytes)}))
            .map_err(|_| ApiError(500, "export_failed"))
    }

    pub fn tick(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        let mut drained = false;
        for _ in 0..32 {
            match active.child.events.try_recv() {
                Ok(Ok(event)) => self.event(&mut active, event),
                Ok(Err(_)) => self.fail(&mut active, "sender_protocol"),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    drained = true;
                    break;
                }
            }
        }
        if let Some((id, deadline)) = &active.pending
            && Instant::now() >= *deadline
        {
            let id = id.clone();
            active.pending = None;
            let receipt = &mut self
                .runs
                .get_mut(&active.id)
                .expect("active run")
                .commands
                .get_mut(&id)
                .expect("pending command")
                .receipt;
            receipt.status = "unknown";
            receipt.reason = Some("ack_timeout".into());
            self.publish_receipt(&active.id, &id);
        }
        if active.exited.is_none() {
            match active.child.try_wait() {
                Ok(Some(status)) => active.exited = Some(status.success()),
                Ok(None) if Instant::now() >= active.deadline => {
                    self.fail(&mut active, "sender_deadline")
                }
                Ok(None) => {}
                Err(_) => self.fail(&mut active, "exit_unconfirmed"),
            }
        }
        if let Some(success) = active.exited.filter(|_| drained) {
            self.finish(&mut active, success);
        } else {
            self.active = Some(active);
        }
    }

    fn event(&mut self, active: &mut Active, event: Event) {
        let id = &active.id;
        let run = self.runs.get_mut(id).expect("active run");
        match event {
            Event::Ready { run_id }
                if run_id == *id && run.state == "starting" && !active.forced =>
            {
                if active.child.release().is_err() {
                    self.fail(active, "release_failed");
                    return;
                }
                active.deadline =
                    Instant::now() + Duration::from_secs(run.snapshot.preview.wall_secs + 1);
                run.state = "running";
                run.revision += 1;
                self.publish_run(id, RecordClass::Control);
            }
            Event::State {
                mut state,
                active_ms,
                end_reason,
            } if run.state != "starting" => {
                if !state["runtime_error"].is_null() {
                    state["runtime_error"] = json!("sender_io_error");
                }
                if let Some(seed) = state["run"]["seed"].as_u64() {
                    state["run"]["seed"] = json!(seed.to_string());
                }
                run.active_ms = active_ms;
                run.reason = end_reason.or(run.reason.take());
                run.sample = Some(state.clone());
                let data = json!({"run_id":id,"state":state,"active_ms":active_ms});
                self.record(
                    id,
                    RecordClass::Diagnostic,
                    json!({"type":"sample","data":data}),
                );
                self.events.publish("state", data);
            }
            Event::Ack {
                command_id,
                result,
                reason,
                effective_ms,
                active_ms,
                attempted,
                state,
                target_pps,
            } => {
                if active
                    .pending
                    .as_ref()
                    .is_none_or(|(pending, _)| *pending != command_id)
                {
                    return;
                }
                let record = run.commands.get_mut(&command_id).expect("pending receipt");
                active.pending = None;
                if result == AckResult::Applied && !active.stopping {
                    run.state = if state == "paused" {
                        "paused"
                    } else {
                        "running"
                    };
                    run.revision += 1;
                }
                run.active_ms = active_ms;
                record.receipt.status = if result == AckResult::Applied {
                    "applied"
                } else {
                    "rejected"
                };
                record.receipt.control_revision = run.revision;
                record.receipt.reason = reason;
                record.receipt.evidence =
                    Some(json!({"effective_ms":effective_ms,"active_ms":active_ms,
                    "attempted":attempted,"target_pps":target_pps,"state":state}));
                self.publish_receipt(id, &command_id);
                self.publish_run(id, RecordClass::Control);
            }
            _ => self.fail(active, "unexpected_sender_event"),
        }
    }

    fn fail(&mut self, active: &mut Active, reason: &'static str) {
        if active.forced {
            return;
        }
        active.forced = true;
        let run = self.runs.get_mut(&active.id).expect("active run");
        run.state = "stopping";
        run.reason = Some(reason.into());
        run.revision += 1;
        if active.child.kill().is_err() {
            run.reason = Some("exit_unconfirmed".into());
        }
        self.publish_run(&active.id, RecordClass::Control);
    }

    fn finish(&mut self, active: &mut Active, success: bool) {
        let id = &active.id;
        let run = self.runs.get_mut(id).expect("active run");
        let final_sample = run
            .sample
            .as_ref()
            .is_some_and(|sample| sample["final"] == true);
        let stopped = final_sample
            && run
                .sample
                .as_ref()
                .is_some_and(|sample| sample["stopped"] == true);
        run.state = if success && stopped {
            "stopped"
        } else if success && final_sample && !active.forced {
            "completed"
        } else {
            "failed"
        };
        if run.reason.is_none() {
            run.reason = Some(
                if final_sample {
                    "sender_exit"
                } else {
                    "final_statistics_missing"
                }
                .into(),
            );
        }
        run.revision += 1;
        let unresolved: Vec<_> = run
            .commands
            .values_mut()
            .filter(|entry| entry.receipt.status == "accepted" || entry.receipt.status == "unknown")
            .map(|entry| {
                let receipt = &mut entry.receipt;
                receipt.control_revision = run.revision;
                if stopped && entry.request.action.stops() && active.stopping && success {
                    receipt.status = "applied";
                    receipt.evidence = Some(json!({"sender_exited":true,"stopped":true}));
                    receipt.reason = None;
                } else {
                    receipt.status = "unknown";
                    receipt.reason = Some("sender_exited_without_ack".into());
                }
                receipt.command_id.clone()
            })
            .collect();
        if let Ok((prefix, omitted)) = active.child.diagnostics.try_recv()
            && (!prefix.is_empty() || omitted > 0)
        {
            self.record(
                id,
                RecordClass::Diagnostic,
                json!({"type":"stderr","bytes":prefix.len(),"omitted_bytes":omitted}),
            );
        }
        for command in unresolved {
            self.publish_receipt(id, &command);
        }
        self.publish_run(id, RecordClass::Terminal);
    }

    fn publish_receipt(&mut self, id: &str, command: &str) {
        let record = &self.runs[id].commands[command];
        let data = json!({"run_id":id,"receipt":record.receipt});
        self.record(id, RecordClass::Receipt, json!({"type":"receipt","request":record.request,"receipt":record.receipt,"at_ms":now_ms(),"role":"operator"}));
        self.events.publish("receipt", data);
    }

    fn publish_run(&mut self, id: &str, class: RecordClass) {
        let run = self.runs[id].public();
        self.record(id, class, json!({"type":"run","run":run,"at_ms":now_ms()}));
        self.events.publish("control", run);
    }

    fn record(&mut self, id: &str, class: RecordClass, value: Value) {
        if self
            .store
            .append_record(id, class, value.to_string().as_bytes())
            .is_err()
            && class != RecordClass::Diagnostic
        {
            self.locked = true;
        }
    }
}

fn restore_receipt(value: &Value) -> Option<Receipt> {
    Some(Receipt {
        command_id: value["command_id"].as_str()?.into(),
        status: match value["status"].as_str()? {
            "applied" => "applied",
            "rejected" => "rejected",
            _ => "unknown",
        },
        control_revision: value["control_revision"].as_u64()?,
        reason: value["reason"].as_str().map(str::to_owned),
        evidence: value.get("evidence").filter(|v| !v.is_null()).cloned(),
    })
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
