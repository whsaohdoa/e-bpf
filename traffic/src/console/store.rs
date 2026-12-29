use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use sha2::Digest;

use super::model::{Limits, Preset, ProfileSource, RunSnapshot};

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 256;
static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordClass {
    Control,
    Receipt,
    Terminal,
    Diagnostic,
}

impl RecordClass {
    fn file_name(self) -> &'static str {
        match self {
            Self::Control | Self::Receipt | Self::Terminal => "events.ndjson",
            Self::Diagnostic => "diagnostics.ndjson",
        }
    }

    fn can_use_reserve(self) -> bool {
        matches!(self, Self::Receipt | Self::Terminal)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Receipt => "receipt",
            Self::Terminal => "terminal",
            Self::Diagnostic => "diagnostic",
        }
    }
}

#[derive(Debug)]
pub struct WorkspaceStore {
    root: PathBuf,
    limits: Limits,
    _lock: File,
    omitted_diagnostics: BTreeMap<String, u64>,
}

impl WorkspaceStore {
    pub fn open(path: &Path, limits: &Limits) -> io::Result<Self> {
        fs::create_dir_all(path)?;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(invalid("workspace root must be a real directory"));
        }
        set_private_directory(path)?;
        let root = fs::canonicalize(path)?;
        let lock_path = root.join(".console.lock");
        let mut lock = private_file(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)?,
        )?;
        if let Err(error) =
            writeln!(lock, "pid={}", std::process::id()).and_then(|()| lock.sync_all())
        {
            let _ = fs::remove_file(lock_path);
            return Err(error);
        }
        if let Err(error) = fs::create_dir_all(root.join("runs"))
            .and_then(|()| fs::create_dir_all(root.join("idempotency")))
            .and_then(|()| fs::create_dir_all(root.join("presets")))
        {
            let _ = fs::remove_file(lock_path);
            return Err(error);
        }
        Ok(Self {
            root,
            limits: limits.clone(),
            _lock: lock,
            omitted_diagnostics: BTreeMap::new(),
        })
    }

    pub fn create_run(&self, snapshot: &RunSnapshot) -> io::Result<RunSnapshot> {
        if snapshot.version != 1
            || !valid_component(&snapshot.run_id)
            || snapshot.idempotency_key.is_empty()
            || snapshot.idempotency_key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        {
            return Err(invalid("run snapshot metadata is invalid"));
        }
        let key_path = self.idempotency_path(&snapshot.idempotency_key);
        match File::open(&key_path) {
            Ok(mut file) => {
                let mut raw = Vec::new();
                file.read_to_end(&mut raw)?;
                if let Ok(entry) = serde_json::from_slice::<IdempotencyEntry>(&raw)
                    && let Ok(existing) = self.read_run(&entry.run_id)
                {
                    if existing.preview.config_digest == snapshot.preview.config_digest {
                        return Ok(existing);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "idempotency key conflicts with another configuration",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(existing) = self.find_idempotent_run(&snapshot.idempotency_key)? {
            if existing.preview.config_digest == snapshot.preview.config_digest {
                self.write_idempotency_entry(&key_path, &existing)?;
                return Ok(existing);
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "idempotency key conflicts with another configuration",
            ));
        }
        let directory = self.run_directory(&snapshot.run_id);
        if directory.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "run id already exists",
            ));
        }
        let manifest = serde_json::to_vec(snapshot)?;
        let index_entry = serde_json::to_vec(&IdempotencyEntry {
            run_id: snapshot.run_id.clone(),
        })?;
        let reserve = self.limits.terminal_reserve_bytes;
        if manifest.len() as u64 + reserve > self.limits.max_run_bytes {
            return Err(storage_full("run snapshot exceeds per-run quota"));
        }
        let required = manifest.len() as u64 + index_entry.len() as u64 + reserve;
        if self.workspace_usage()?.saturating_add(required) > self.limits.max_workspace_bytes {
            return Err(storage_full("workspace quota exceeded"));
        }
        let temporary_directory = directory.with_extension("creating");
        if temporary_directory.exists() {
            fs::remove_dir_all(&temporary_directory)?;
        }
        fs::create_dir(&temporary_directory)?;
        if let Err(error) = write_atomic(&temporary_directory.join("manifest.json"), &manifest) {
            let _ = fs::remove_dir_all(&temporary_directory);
            return Err(error);
        }
        fs::rename(&temporary_directory, &directory)?;
        File::open(self.root.join("runs"))?.sync_all()?;
        // A retry can recover this run from its manifest by idempotency key.
        self.write_idempotency_entry(&key_path, snapshot)?;
        Ok(snapshot.clone())
    }

    pub fn append_record(
        &mut self,
        run_id: &str,
        class: RecordClass,
        json: &[u8],
    ) -> io::Result<bool> {
        if !valid_component(run_id) {
            return Err(invalid("run id is invalid"));
        }
        let value = serde_json::from_slice::<serde_json::Value>(json)?;
        let omitted_diagnostics = if class == RecordClass::Terminal {
            self.omitted_diagnostics(run_id)
        } else {
            0
        };
        let value = serde_json::json!({
            "version": 1,
            "class": class.as_str(),
            "omitted_diagnostics": omitted_diagnostics,
            "record": value,
        });
        let json = serde_json::to_vec(&value)?;
        let run_directory = self.run_directory(run_id);
        if !run_directory.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "run not found"));
        }
        let path = run_directory.join(class.file_name());
        recover_trailing_partial_line(&path)?;
        let mut line = Vec::with_capacity(json.len() + 1);
        line.extend_from_slice(&json);
        line.push(b'\n');
        let run_usage = directory_usage(&run_directory)?;
        let workspace_usage = self.workspace_usage()?;
        let reserve = self.limits.terminal_reserve_bytes;
        let run_limit = if class.can_use_reserve() {
            self.limits.max_run_bytes
        } else {
            self.limits.max_run_bytes.saturating_sub(reserve)
        };
        let workspace_limit = if class.can_use_reserve() {
            self.limits.max_workspace_bytes
        } else {
            self.limits.max_workspace_bytes.saturating_sub(reserve)
        };
        if run_usage.saturating_add(line.len() as u64) > run_limit
            || workspace_usage.saturating_add(line.len() as u64) > workspace_limit
        {
            if class == RecordClass::Diagnostic {
                *self
                    .omitted_diagnostics
                    .entry(run_id.to_owned())
                    .or_default() += 1;
                return Ok(false);
            }
            return Err(storage_full("reserved console storage is exhausted"));
        }
        let mut file = private_file(OpenOptions::new().append(true).create(true).open(path)?)?;
        file.write_all(&line)?;
        file.sync_data()?;
        Ok(true)
    }

    pub fn omitted_diagnostics(&self, run_id: &str) -> u64 {
        self.omitted_diagnostics
            .get(run_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn read_records(&self, run_id: &str) -> io::Result<Vec<serde_json::Value>> {
        let path = self.run_directory(run_id).join("events.ndjson");
        recover_trailing_partial_line(&path)?;
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        raw.split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(io::Error::other))
            .collect()
    }

    pub(crate) fn list_runs(&self) -> io::Result<Vec<RunSnapshot>> {
        let mut runs = Vec::new();
        for entry in fs::read_dir(self.root.join("runs"))? {
            let entry = entry?;
            let id = entry.file_name();
            let Some(id) = id.to_str().filter(|id| valid_component(id)) else {
                continue;
            };
            if entry.file_type()?.is_dir() {
                runs.push(self.read_run(id)?);
            }
        }
        Ok(runs)
    }

    pub(crate) fn read_run(&self, run_id: &str) -> io::Result<RunSnapshot> {
        if !valid_component(run_id) {
            return Err(invalid("run id is invalid"));
        }
        let raw = fs::read(self.run_directory(run_id).join("manifest.json"))?;
        serde_json::from_slice(&raw).map_err(io::Error::other)
    }

    pub(crate) fn list_presets(&self) -> io::Result<Vec<Preset>> {
        let mut presets = Vec::new();
        for entry in fs::read_dir(self.root.join("presets"))? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = id.strip_suffix(".json").filter(|id| valid_component(id)) else {
                continue;
            };
            let preset = self.read_preset(id)?;
            if preset.preset_id != id {
                return Err(invalid("preset id does not match its file name"));
            }
            presets.push(preset);
        }
        presets.sort_by(|left, right| left.preset_id.cmp(&right.preset_id));
        Ok(presets)
    }

    pub(crate) fn read_preset(&self, preset_id: &str) -> io::Result<Preset> {
        if !valid_component(preset_id) {
            return Err(invalid("preset id is invalid"));
        }
        let raw = fs::read(self.root.join("presets").join(format!("{preset_id}.json")))?;
        match serde_json::from_slice(&raw) {
            Ok(preset) => Ok(preset),
            Err(error) => {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&raw).map_err(io::Error::other)?;
                let Some(draft) = value
                    .get_mut("draft")
                    .and_then(|draft| draft.as_object_mut())
                else {
                    return Err(io::Error::other(error));
                };
                if draft.contains_key("profile_source") {
                    return Err(io::Error::other(error));
                }
                let source = match draft
                    .get("packet_profiles")
                    .and_then(|profiles| profiles.as_array())
                {
                    Some(profiles) if !profiles.is_empty() => ProfileSource::Custom,
                    _ => ProfileSource::Scenario,
                };
                draft.insert("profile_source".into(), serde_json::to_value(source)?);
                serde_json::from_value(value).map_err(io::Error::other)
            }
        }
    }

    pub(crate) fn create_preset(&self, preset: &Preset) -> io::Result<()> {
        if !valid_component(&preset.preset_id) || preset.revision != 1 {
            return Err(invalid("preset metadata is invalid"));
        }
        let path = self
            .root
            .join("presets")
            .join(format!("{}.json", preset.preset_id));
        if path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "preset already exists",
            ));
        }
        write_atomic_new(&path, &serde_json::to_vec(preset)?)
    }

    fn find_idempotent_run(&self, key: &str) -> io::Result<Option<RunSnapshot>> {
        for entry in fs::read_dir(self.root.join("runs"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(snapshot) = self.read_run(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            if snapshot.idempotency_key == key {
                return Ok(Some(snapshot));
            }
        }
        Ok(None)
    }

    fn write_idempotency_entry(&self, path: &Path, snapshot: &RunSnapshot) -> io::Result<()> {
        write_atomic(
            path,
            &serde_json::to_vec(&IdempotencyEntry {
                run_id: snapshot.run_id.clone(),
            })?,
        )
    }

    fn run_directory(&self, run_id: &str) -> PathBuf {
        self.root.join("runs").join(run_id)
    }

    fn idempotency_path(&self, key: &str) -> PathBuf {
        let digest = sha2::Sha256::digest(key.as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.root.join("idempotency").join(format!("{name}.json"))
    }

    fn workspace_usage(&self) -> io::Result<u64> {
        directory_usage(&self.root)
    }
}

impl Drop for WorkspaceStore {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.root.join(".console.lock"));
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct IdempotencyEntry {
    run_id: String,
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn storage_full(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, message)
}

fn set_private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn private_file(file: File) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("workspace path is invalid"))?;
    let temporary = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = private_file(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?,
    )?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn write_atomic_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("workspace path is invalid"))?;
    let temporary = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = private_file(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?,
    )?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::hard_link(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    fs::remove_file(&temporary)?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn directory_usage(path: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.file_type()?;
        if metadata.is_symlink() {
            return Err(invalid("workspace may not contain symbolic links"));
        }
        if metadata.is_dir() {
            total = total.saturating_add(directory_usage(&entry.path())?);
        } else {
            total = total.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(total)
}

fn recover_trailing_partial_line(path: &Path) -> io::Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        file.set_len(complete as u64)?;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::console::{
        model::Draft,
        preview::{Catalog, PreviewService},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("traffic-console-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn snapshot(run_id: &str, key: &str) -> RunSnapshot {
        let mut service = PreviewService::new(Catalog::new(), Limits::default(), 1);
        let preview = service
            .preview(
                Draft {
                    profile_source: ProfileSource::Scenario,
                    packet_profiles: Vec::new(),
                    scenario_id: "local".into(),
                    environment_id: Some("loopback".into()),
                    seed: Some(42),
                    weights: BTreeMap::new(),
                    target_pps: Some(100),
                    active_secs: 1,
                    wall_secs: 2,
                    max_attempts: 100,
                },
                10,
            )
            .unwrap();
        RunSnapshot {
            offline_results: Vec::new(),
            version: 1,
            run_id: run_id.into(),
            preview,
            scenario_toml: include_str!("../../examples/local.toml").into(),
            idempotency_key: key.into(),
        }
    }

    #[test]
    fn workspace_lock_is_exclusive_and_released_on_drop() {
        let root = temp_dir("lock");
        let limits = Limits::default();
        let first = WorkspaceStore::open(&root, &limits).unwrap();
        assert_eq!(
            WorkspaceStore::open(&root, &limits).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(first);
        assert!(WorkspaceStore::open(&root, &limits).is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn snapshots_are_atomic_and_idempotent() {
        let root = temp_dir("idempotency");
        let store = WorkspaceStore::open(&root, &Limits::default()).unwrap();
        let first = snapshot("run-first", "same-key");
        store.create_run(&first).unwrap();
        let duplicate = snapshot("run-second", "same-key");
        assert_eq!(store.create_run(&duplicate).unwrap().run_id, "run-first");
        let conflict = snapshot("run-third", "same-key");
        let mut changed = conflict;
        changed.preview.config_digest = "different".into();
        assert_eq!(
            store.create_run(&changed).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(root.join("runs/run-first/manifest.json").is_file());
        assert!(!root.join("runs/run-first/manifest.json.tmp").exists());
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn low_quota_refuses_run_without_partial_manifest() {
        let root = temp_dir("quota");
        let limits = Limits {
            max_run_bytes: 64,
            max_workspace_bytes: 256,
            terminal_reserve_bytes: 32,
            ..Limits::default()
        };
        let store = WorkspaceStore::open(&root, &limits).unwrap();
        assert_eq!(
            store
                .create_run(&snapshot("run-low", "low"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert!(!root.join("runs/run-low/manifest.json").exists());
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn partial_log_tail_is_recovered_and_diagnostics_yield_to_terminal_records() {
        let root = temp_dir("records");
        let limits = Limits {
            max_run_bytes: 2_048,
            max_workspace_bytes: 4_096,
            terminal_reserve_bytes: 256,
            ..Limits::default()
        };
        let mut store = WorkspaceStore::open(&root, &limits).unwrap();
        store
            .create_run(&snapshot("run-records", "records"))
            .unwrap();
        let log = root.join("runs/run-records/events.ndjson");
        fs::write(&log, b"{\"kind\":\"partial\"").unwrap();
        assert!(
            store
                .append_record(
                    "run-records",
                    RecordClass::Control,
                    br#"{"kind":"control"}"#
                )
                .unwrap()
        );
        let records = store.read_records("run-records").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["version"], 1);
        assert_eq!(records[0]["class"], "control");
        assert_eq!(records[0]["omitted_diagnostics"], 0);
        assert_eq!(records[0]["record"]["kind"], "control");
        let diagnostic = format!("{{\"payload\":\"{}\"}}", "x".repeat(2_048));
        assert!(
            !store
                .append_record(
                    "run-records",
                    RecordClass::Diagnostic,
                    diagnostic.as_bytes()
                )
                .unwrap()
        );
        assert!(store.omitted_diagnostics("run-records") > 0);
        let ordinary_control = format!("{{\"payload\":\"{}\"}}", "x".repeat(1_500));
        assert_eq!(
            store
                .append_record(
                    "run-records",
                    RecordClass::Control,
                    ordinary_control.as_bytes()
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert!(
            store
                .append_record(
                    "run-records",
                    RecordClass::Terminal,
                    br#"{"kind":"terminal"}"#
                )
                .unwrap()
        );
        let records = store.read_records("run-records").unwrap();
        assert_eq!(records[1]["class"], "terminal");
        assert_eq!(records[1]["omitted_diagnostics"], 1);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }
}
