//! Setup-time peer copying: the models step can take files from another node on the
//! local network instead of downloading them. Thin wrappers over the same library the
//! service uses — presence, catalog and the verified copy — pointed at the folder the
//! setup chose. The setup node only listens; it never serves its own API.

use acemusic::{address, hardware, lan, models};
use serde_json::{Value, json};

/// The setup phase's presence node: it announces on the default service port's beacon
/// slot, so a node still in setup and a node already running hear each other.
fn setup_node() -> lan::Node {
    lan::Node {
        id: lan::fresh_token(),
        name: lan::hostname(),
        port: address::DEFAULT_PORT,
        mem_gib: hardware::detect().ram_bytes.unwrap_or(0) / (1024 * 1024 * 1024),
        ver: env!("CARGO_PKG_VERSION").to_string(),
        lan: false,
    }
}

/// Start listening (once) and report this node plus the peers heard so far.
#[tauri::command]
pub fn peer_scan() -> Value {
    if lan::shared().is_none() {
        lan::spawn(setup_node());
    }
    match lan::shared() {
        Some(lan) => json!({"enabled": true, "node": lan.self_view(), "peers": lan.list()}),
        None => json!({"enabled": false, "node": Value::Null, "peers": []}),
    }
}

/// A peer's installed catalog, fetched through this machine.
#[tauri::command]
pub fn peer_catalog(source: String, token: String) -> Result<Value, String> {
    models::peer_catalog(&source, &token).map_err(|error| error.to_string())
}

/// Copy the selected items from a peer into the setup's models folder, verified by
/// hash. One copy at a time, like the service's own.
#[tauri::command]
pub fn peer_copy(source: String, token: String, items: Value, path: String) -> Result<Value, String> {
    // An empty or relative folder once resolved against the app's working directory
    // — a copy into whatever that happened to be. The destination is absolute, or
    // the copy does not start.
    let path = path.trim();
    if path.is_empty() {
        return Err("the models folder is not set — choose one before copying".into());
    }
    if !std::path::Path::new(path).is_absolute() {
        return Err(format!("the models folder must be an absolute path: {path}"));
    }
    let items: Vec<models::CopyItem> =
        serde_json::from_value(items).map_err(|error| error.to_string())?;
    let roots = models::Roots {
        hf: None,
        models: Some(std::path::PathBuf::from(path)),
        extra: vec![],
    };
    models::start(models::CopyRequest { source, token, items }, roots)
        .map_err(|error| error.to_string())?;
    Ok(models::status())
}

/// The copy's progress, for the page to poll.
#[tauri::command]
pub fn peer_copy_status() -> Value {
    models::status()
}