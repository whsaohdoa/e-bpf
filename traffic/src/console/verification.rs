use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationRequest {
    pub iface: Option<String>,
    pub window_ms: u64,
    pub start_ms: Option<u64>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    #[serde(default)]
    pub strict: bool,
    pub csv: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerificationRecord {
    pub verification_id: String,
    pub run_id: String,
    pub state: String,
    pub source: String,
    pub report: Option<Value>,
    pub bytes: u64,
    pub rows: u64,
    pub comparable: bool,
}

pub fn verify_csv(
    scenario: &crate::scenario::Scenario,
    count: u64,
    request: &VerificationRequest,
    root: &Path,
    max_bytes: u64,
) -> io::Result<(VerificationRecord, u8)> {
    if request.window_ms == 0 || request.csv.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "verification input exceeds limit",
        ));
    }
    let path = root.join(format!("verification-{}.csv", std::process::id()));
    let mut temp = TempFile {
        path: path.clone(),
        file: Some(File::create(&path)?),
    };
    temp.file
        .as_mut()
        .expect("created temp file")
        .write_all(request.csv.as_bytes())?;
    temp.file.take();
    let table = probe_testkit::csv::CsvTable::read_strict(path.to_str().unwrap())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let count_rows = table.rows.len() as u64;
    let options = crate::verify::Options {
        window_ms: request.window_ms,
        start_ms: request.start_ms,
        strict: request.strict,
        filter: crate::observed::Filter {
            iface: request.iface.clone(),
            from: request.from_ms,
            to: request.to_ms,
            action: None,
        },
    };
    let report = crate::verify::compare(scenario, count, &table, &options)?;
    let value = serde_json::to_value(&report).map_err(io::Error::other)?;
    Ok((
        VerificationRecord {
            verification_id: format!("verification-{}", std::process::id()),
            run_id: String::new(),
            state: if report.code() == 0 {
                "pass".into()
            } else if report.code() == 3 {
                "difference".into()
            } else {
                "error".into()
            },
            source: "browser_csv".into(),
            report: Some(value),
            bytes: request.csv.len() as u64,
            rows: count_rows,
            comparable: report.code() == 0 || report.code() == 3,
        },
        report.code(),
    ))
}

struct TempFile {
    path: std::path::PathBuf,
    file: Option<File>,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}
