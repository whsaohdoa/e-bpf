use std::{fs, path::Path};

use serde_json::{Value, json};

pub fn evidence(run: &Value, records: &[Value], root: &Path) -> std::io::Result<Vec<u8>> {
    let manifest = json!({"version":1,"run_id":run["run_id"],"config_digest":run["preview"]["config_digest"],"files":[{"name":"run.json","source":"console","bytes":run.to_string().len()}],"records":records});
    let path = root.join("evidence-manifest.json");
    fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
    let bytes = fs::read(&path)?;
    let _ = fs::remove_file(path);
    Ok(bytes)
}
