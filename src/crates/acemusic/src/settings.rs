//! The settings file shared by the service, the command line and the desktop launcher:
//! the model and song folders, the launch choices and whether setup has been completed.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{fs, io, path::PathBuf};

pub fn path() -> PathBuf {
    crate::address::config_dir().join("settings.json")
}

fn read_file(path: &std::path::Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The saved settings; an empty object when none were saved.
pub fn read() -> Value {
    read_file(&path())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Replace the given top-level fields and keep the others; a null removes a field.
pub fn merge(values: &Value) -> io::Result<()> {
    let path = path();
    fs::create_dir_all(path.parent().expect("the settings file has a folder"))?;
    let mut saved = read();
    for (key, value) in values.as_object().into_iter().flatten() {
        if value.is_null() {
            saved
                .as_object_mut()
                .expect("settings are an object")
                .remove(key);
        } else {
            saved[key] = value.clone();
        }
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec_pretty(&saved)?)?;
    fs::rename(temporary, path)
}

/// Check the launch choices the page sends before they are saved: `{"mode": "auto"}`, or
/// `"manual"` with any of the plan's fields. Unknown fields and wrong types are refused,
/// so the settings file never holds something the service would silently ignore.
pub fn checked_launch(launch: &Value) -> Result<Value> {
    let fields = launch
        .as_object()
        .context("The launch choices must be an object")?;
    let mode = fields.get("mode").and_then(Value::as_str).unwrap_or("auto");
    if !matches!(mode, "auto" | "manual" | "off") {
        bail!("Unknown mode {mode}");
    }
    let mut checked = serde_json::Map::new();
    checked.insert("mode".into(), mode.into());
    // Core depth is independent of hardware tuning and applies in every launch mode.
    if let Some(depth) = fields.get("loop_depth") {
        if !depth.as_u64().is_some_and(|n| (1..=3).contains(&n)) {
            bail!("loop_depth must be an integer from 1 to 3");
        }
        checked.insert("loop_depth".into(), depth.clone());
    }
    // The audio window is this node's choice too: fixed workers or the adaptive timeline,
    // in every launch mode.
    if let Some(fixed) = fields.get("fixed_window") {
        if !fixed.is_boolean() {
            bail!("fixed_window must be a boolean");
        }
        checked.insert("fixed_window".into(), fixed.clone());
    }
    if mode != "manual" {
        return Ok(Value::Object(checked));
    }
    for (name, value) in fields {
        let valid = match name.as_str() {
            "mode" | "loop_depth" | "fixed_window" => continue,
            "precision" => value
                .as_str()
                .and_then(crate::plan::Precision::parse)
                .is_some(),
            "staged" | "low_vram" | "split_vocab" | "decoder_half" => value.is_boolean(),
            "audio_vram_gib" | "gpu_memory_utilization" => value.as_f64().is_some_and(|n| n > 0.0),
            "kv_cache_memory_bytes" => value.as_u64().is_some_and(|n| n > 0),
            _ => bail!("Unknown launch choice {name}"),
        };
        if !valid {
            bail!("Invalid value for {name}");
        }
        checked.insert(name.clone(), value.clone());
    }
    Ok(Value::Object(checked))
}
