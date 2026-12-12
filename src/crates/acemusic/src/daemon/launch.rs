//! Turn the computer's recommended plan, the saved choices and this launch's flags into
//! what the model executor is started with.
//!
//! Order of precedence, per setting: a flag of this launch, an environment variable the
//! user set, the saved manual choice, the recommendation. A setting nobody chose and no
//! plan covers stays at the executor's own default.
use acemusic::hardware::Hardware;
use acemusic::plan::{self, Plan, Precision, Runtime};
use serde_json::{Value, json};
use std::path::Path;

/// What the user gave on the command line for this launch.
#[derive(Default)]
pub struct Flags {
    pub precision: Option<Precision>,
    pub target: Option<std::path::PathBuf>,
    /// A --bits named on the command line: it wins over the plan's precision.
    pub explicit_bits: bool,
    pub explicit_drafter: bool,
    pub music_drafter_target: Option<std::path::PathBuf>,
    pub staged: bool,
    pub kv_cache: bool,
    pub gpu_memory_utilization: bool,
    /// A backend, worker commands or a proxy that the plan does not describe.
    pub other_runtime: bool,
}

pub struct Launch {
    /// Executor arguments to add to those the flags already give.
    pub arguments: Vec<String>,
    /// Environment variables for the executor and its workers.
    pub environment: Vec<(String, String)>,
    pub staged: bool,
    /// For `GET /api/launch` and the log: what was found, recommended and applied.
    pub report: Value,
}

/// Each depth uses its own cache layout. Resolve the choice before starting workers.
pub fn core_depth(
    flag: Option<u8>,
    env: Option<&str>,
    saved: &Value,
) -> anyhow::Result<(u8, &'static str)> {
    if let Some(depth) = flag {
        return Ok((depth, "cli"));
    }
    if let Some(text) = env {
        let depth = text
            .parse::<u8>()
            .ok()
            .filter(|n| (1..=3).contains(n))
            .ok_or_else(|| anyhow::anyhow!("ACEMUSIC_LOOP_DEPTH must be 1, 2 or 3"))?;
        return Ok((depth, "env"));
    }
    if let Some(value) = saved.get("loop_depth") {
        let depth = value
            .as_u64()
            .filter(|n| (1..=3).contains(n))
            .ok_or_else(|| anyhow::anyhow!("Saved loop_depth must be 1, 2 or 3"))?;
        return Ok((depth as u8, "settings"));
    }
    Ok((2, "default"))
}

/// The audio window the executor renders: the fixed 768-frame workers, or the adaptive
/// timeline when this node chose it. A --fixed-window flag of this launch wins; the saved
/// choice applies otherwise; fixed is the default, as it always has been.
pub fn fixed_window(flag: bool, saved: &Value) -> anyhow::Result<(bool, &'static str)> {
    if flag {
        return Ok((true, "cli"));
    }
    match saved.get("fixed_window") {
        Some(value) => Ok((
            value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("Saved fixed_window must be a boolean"))?,
            "settings",
        )),
        None => Ok((true, "default")),
    }
}

const SWITCHES: [(&str, &str); 3] = [
    ("low_vram", "ACEMUSIC_LOW_VRAM"),
    ("split_vocab", "ACEMUSIC_SPLIT_VOCAB"),
    ("decoder_half", "ACEMUSIC_DECODER_HALF"),
];

/// `saved` is the settings file's `launch` object: `{"mode": "auto" | "manual" | "off", ...}`
/// with, in manual mode, any of the plan's fields. `environment` reads a variable of this
/// process.
pub fn decide(
    hardware: &Hardware,
    flags: &Flags,
    saved: &Value,
    models: &Path,
    environment: &dyn Fn(&str) -> Option<String>,
) -> Launch {
    let recommended = plan::recommend(hardware);
    let mode = match saved["mode"].as_str() {
        Some("manual") => "manual",
        Some("off") => "off",
        _ => "auto",
    };
    let mut report = json!({
        "hardware": hardware,
        "recommended": recommended,
        "mode": mode,
        "applied": Value::Null,
        "notes": [],
    });
    let mut launch = Launch {
        arguments: vec![],
        environment: vec![],
        // An explicit --staged also applies when automatic configuration is off.
        staged: flags.staged,
        report: Value::Null,
    };
    // A Moore Threads card has no measured row to plan with, but its workers are known: the
    // MUSA build of vLLM, PyTorch audio, and the released drafter when `drafter/` is
    // installed. That is the configuration the MUSA measurements were taken with, so the
    // drafter is on by default here, unlike the NVIDIA rows whose plan decides. The
    // environment itself is prepared by hand; docs/MUSA.md has the steps.
    if recommended.is_none()
        && hardware.musa().is_some()
        && mode == "auto"
        && !flags.other_runtime
        && environment("ACEMUSIC_AUTO_CONFIG").as_deref() != Some("0")
    {
        let mut applied = serde_json::Map::new();
        let mut notes: Vec<String> = Vec::new();
        launch.arguments.extend([
            "--backend".into(),
            "pytorch".into(),
            "--lm-backend".into(),
            "vllm".into(),
        ]);
        applied.insert("language_model".into(), json!("vllm"));
        applied.insert("audio".into(), json!("pytorch"));
        let drafter = models.join("drafter");
        if flags.explicit_drafter {
            // The caller named one; the executor already has the flag.
        } else if drafter.join("model.safetensors").is_file()
            && drafter.join("config.json").is_file()
        {
            launch
                .arguments
                .extend(["--drafter".into(), drafter.to_string_lossy().into_owned()]);
            applied.insert("drafter".into(), json!(drafter));
        } else {
            notes.push(
                "No draft model in MODELS/drafter; the language model decodes alone.".into(),
            );
        }
        launch.staged = flags.staged;
        applied.insert("staged".into(), json!(launch.staged));
        report["applied"] = Value::Object(applied);
        report["notes"] = json!(notes);
        launch.report = report;
        return launch;
    }
    let off = mode == "off"
        || flags.other_runtime
        || environment("ACEMUSIC_AUTO_CONFIG").as_deref() == Some("0")
        || (recommended.is_none() && mode != "manual");
    if off {
        launch.report = report;
        return launch;
    }
    let mut notes: Vec<String> = recommended
        .as_ref()
        .map(|plan| plan.notes.clone())
        .unwrap_or_default();
    // The recommendation as a JSON object, with the saved manual choices laid over it.
    let mut chosen = recommended
        .as_ref()
        .map(|plan: &Plan| json!(plan))
        .unwrap_or_else(|| json!({}));
    if mode == "manual" {
        for (key, value) in saved.as_object().into_iter().flatten() {
            if key != "mode" && !value.is_null() {
                chosen[key] = value.clone();
            }
        }
    }
    let mut applied = serde_json::Map::new();

    if recommended
        .as_ref()
        .is_some_and(|plan| plan.runtime == Runtime::Mlx)
    {
        // MLX quantizes the language model as it loads, so the plan's precision becomes
        // the --bits the engine starts with; the page can still re-initialize at another,
        // and a --bits named on the command line wins over the plan.
        if !flags.explicit_bits {
            let wanted = flags
                .precision
                .or_else(|| chosen["precision"].as_str().and_then(Precision::parse));
            if let Some(wanted) = wanted {
                let bits = match wanted {
                    Precision::Bf16 => 16,
                    Precision::Int8 => 8,
                    _ => 4,
                };
                launch.arguments.extend(["--bits".into(), bits.to_string()]);
                applied.insert("precision".into(), json!(wanted.name()));
            }
        }
        launch.staged = flags.staged || chosen["staged"].as_bool().unwrap_or(false);
        applied.insert("staged".into(), json!(launch.staged));
        report["applied"] = Value::Object(applied);
        report["notes"] = json!(notes);
        launch.report = report;
        return launch;
    }
    if recommended
        .as_ref()
        .is_some_and(|plan| plan.runtime == Runtime::Rocm)
    {
        // Linux runs the ROCm build of vLLM; Windows has no vLLM build, so it runs the
        // captured-graph runtime from the released checkpoint. Both choices are stated, so
        // the executor cannot fall back to a runtime this host does not have.
        let language_model = plan::rocm_language_model(hardware.os);
        launch.arguments.extend([
            "--backend".into(),
            "pytorch".into(),
            "--lm-backend".into(),
            language_model.into(),
        ]);
        applied.insert("language_model".into(), json!(language_model));
        applied.insert("audio".into(), json!("pytorch"));
        launch.staged = flags.staged || chosen["staged"].as_bool().unwrap_or(false);
        applied.insert("staged".into(), json!(launch.staged));
        // vLLM's defaults assume it owns the card: its memory share is 0.92 and its cache
        // 12 GiB. The DiT and the decoder are resident beside it, so the plan's smaller
        // budgets are passed unless the caller named its own.
        if language_model == "vllm" {
            // vLLM reads the checkpoint of the wanted precision from its own folder, as it
            // does on an NVIDIA card; without --target the executor loads the bfloat16 one.
            let wanted = flags
                .precision
                .or_else(|| chosen["precision"].as_str().and_then(Precision::parse));
            if flags.target.is_none()
                && let Some(wanted) = wanted
            {
                let (folder, loaded, note) = plan::resolve_target(models, wanted);
                notes.extend(note);
                if let Some(folder) = folder {
                    if loaded != Some(Precision::Bf16) {
                        launch
                            .arguments
                            .extend(["--target".into(), folder.to_string_lossy().into_owned()]);
                    }
                    applied.insert("precision".into(), json!(loaded));
                    applied.insert("target".into(), json!(folder));
                }
            }
            if !flags.kv_cache
                && let Some(bytes) = chosen["kv_cache_memory_bytes"].as_u64()
                && bytes > 0
            {
                launch
                    .arguments
                    .extend(["--kv-cache-memory-bytes".into(), bytes.to_string()]);
                applied.insert("kv_cache_memory_bytes".into(), json!(bytes));
            }
            if !flags.gpu_memory_utilization
                && let Some(share) = chosen["gpu_memory_utilization"].as_f64()
                && share > 0.0
            {
                launch
                    .arguments
                    .extend(["--gpu-memory-utilization".into(), share.to_string()]);
                applied.insert("gpu_memory_utilization".into(), json!(share));
            }
        }
        let set = |name: &str, value: String, launch: &mut Launch| {
            if environment(name).is_none() {
                launch.environment.push((name.into(), value));
                true
            } else {
                false
            }
        };
        for (field, variable) in SWITCHES {
            // The decoder's float16 default already covers the card; only a small one
            // needs the models taking turns.
            if field == "decoder_half" {
                continue;
            }
            let wanted = chosen[field].as_bool().unwrap_or(false);
            let effective = match environment(variable) {
                Some(value) => value == "1",
                None => {
                    if wanted {
                        set(variable, "1".into(), &mut launch);
                    }
                    wanted
                }
            };
            applied.insert(field.into(), json!(effective));
        }
        if chosen["low_vram"].as_bool().unwrap_or(false)
            && let Some(gib) = chosen["audio_vram_gib"].as_f64()
            && set("ACEMUSIC_AUDIO_VRAM_GIB", gib.to_string(), &mut launch)
        {
            applied.insert("audio_vram_gib".into(), json!(gib));
        }
        report["applied"] = Value::Object(applied);
        report["notes"] = json!(notes);
        launch.report = report;
        return launch;
    }
    let mut target = flags.target.clone().unwrap_or_else(|| models.join("lm"));
    if flags.target.is_none() {
        let wanted = flags
            .precision
            .or_else(|| chosen["precision"].as_str().and_then(Precision::parse));
        if let Some(wanted) = wanted {
            let (folder, loaded, note) = plan::resolve_target(models, wanted);
            notes.extend(note);
            if let Some(folder) = folder {
                target = folder.clone();
                // The executor finds the full-precision model by itself.
                if loaded != Some(Precision::Bf16) {
                    launch
                        .arguments
                        .extend(["--target".into(), folder.to_string_lossy().into_owned()]);
                }
                applied.insert("precision".into(), json!(loaded));
                applied.insert("target".into(), json!(folder));
            }
        }
    }
    launch.staged = flags.staged || chosen["staged"].as_bool().unwrap_or(false);
    applied.insert("staged".into(), json!(launch.staged));
    let mut managed_drafter = false;
    if !flags.explicit_drafter
        && flags.music_drafter_target.as_ref().is_some_and(|prepared| {
            target == *prepared
                || target
                    .canonicalize()
                    .is_ok_and(|path| Some(path) == prepared.canonicalize().ok())
        })
    {
        let cache = target.join(".acemusic/drafter");
        if cache.join("model.safetensors").is_file() && cache.join("config.json").is_file() {
            launch
                .arguments
                .extend(["--drafter".into(), cache.to_string_lossy().into_owned()]);
            applied.insert("drafter".into(), json!(cache));
            managed_drafter = true;
        } else {
            notes.push(
                "The optional drafter cache is missing. Continuing with the language model alone."
                    .into(),
            );
        }
    }
    if !flags.kv_cache
        && let Some(bytes) = chosen["kv_cache_memory_bytes"].as_u64()
    {
        // DSpark verifies a block at a time and needs more than the 512 MiB plain-decoding preset.
        let bytes =
            if managed_drafter && !(mode == "manual" && saved["kv_cache_memory_bytes"].is_u64()) {
                bytes.max(1 << 30)
            } else {
                bytes
            };
        launch
            .arguments
            .extend(["--kv-cache-memory-bytes".into(), bytes.to_string()]);
        applied.insert("kv_cache_memory_bytes".into(), json!(bytes));
    }
    if !flags.gpu_memory_utilization
        && let Some(share) = chosen["gpu_memory_utilization"].as_f64()
    {
        launch
            .arguments
            .extend(["--gpu-memory-utilization".into(), share.to_string()]);
        applied.insert("gpu_memory_utilization".into(), json!(share));
    }
    // A variable the user set, to any value, is theirs.
    let set = |name: &str, value: String, launch: &mut Launch| {
        if environment(name).is_none() {
            launch.environment.push((name.into(), value));
            true
        } else {
            false
        }
    };
    for (field, variable) in SWITCHES {
        let wanted = chosen[field].as_bool().unwrap_or(false);
        let effective = match environment(variable) {
            Some(value) => value == "1",
            None => {
                if wanted {
                    set(variable, "1".into(), &mut launch);
                }
                wanted
            }
        };
        applied.insert(field.into(), json!(effective));
    }
    if chosen["low_vram"].as_bool().unwrap_or(false)
        && let Some(gib) = chosen["audio_vram_gib"].as_f64()
        && set("ACEMUSIC_AUDIO_VRAM_GIB", gib.to_string(), &mut launch)
    {
        applied.insert("audio_vram_gib".into(), json!(gib));
    }
    if cfg!(windows) {
        // The Windows build of vLLM has no FlashInfer sampler, and its logs are UTF-8.
        set("VLLM_USE_FLASHINFER_SAMPLER", "0".into(), &mut launch);
        set("PYTHONUTF8", "1".into(), &mut launch);
    }
    report["applied"] = Value::Object(applied);
    report["notes"] = json!(notes);
    launch.report = report;
    launch
}

/// One line for the service log.
pub fn summary(report: &Value) -> String {
    let gpus = report["hardware"]["gpus"].as_array();
    // Windows lists an integrated adapter before the discrete one; name the one that plans.
    let gpu = gpus
        .and_then(|gpus| {
            gpus.iter()
                .find(|gpu| matches!(gpu["vendor"].as_str(), Some("nvidia" | "apple" | "amd")))
        })
        .or_else(|| gpus.and_then(|gpus| gpus.first()))
        .unwrap_or(&Value::Null);
    let device = match gpu["name"].as_str() {
        Some(name) => format!(
            "{name}, {:.1} GiB",
            gpu["total_bytes"].as_f64().unwrap_or(0.0) / (1u64 << 30) as f64
        ),
        None => "no supported GPU found".into(),
    };
    let applied = &report["applied"];
    if applied.is_null() {
        return format!("Launch configuration: {device}; nothing chosen automatically");
    }
    if let Some(language) = applied["language_model"].as_str() {
        // A ROCm launch names both runtimes, because neither is the executor's default.
        let precision = match applied["precision"].as_str() {
            Some(precision) => format!(" at {precision}"),
            None => String::new(),
        };
        let drafter = applied["drafter"]
            .as_str()
            .map(|path| format!(", drafter {path}"))
            .unwrap_or_default();
        return format!(
            "Launch configuration ({}): {device}; language model on {language}{precision}{drafter}, audio on {}",
            report["mode"].as_str().unwrap_or("auto"),
            applied["audio"].as_str().unwrap_or("default"),
        );
    }
    let switches: Vec<&str> = SWITCHES
        .iter()
        .filter(|(field, _)| applied[*field] == true)
        .map(|(field, _)| *field)
        .collect();
    format!(
        "Launch configuration ({}): {device}; language model {}, {}{}",
        report["mode"].as_str().unwrap_or("auto"),
        applied["precision"].as_str().unwrap_or("default"),
        if applied["staged"] == true {
            "staged"
        } else {
            "streamed"
        },
        if switches.is_empty() {
            String::new()
        } else {
            format!(", {}", switches.join(", "))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use acemusic::hardware::{Family, Gpu};

    fn computer(gib: u64, family: Family) -> Hardware {
        Hardware {
            os: "windows",
            arch: "x86_64",
            ram_bytes: Some(32 << 30),
            unified_memory: false,
            gpus: vec![Gpu {
                index: 0,
                vendor: "nvidia",
                name: "Test GPU".into(),
                family,
                total_bytes: gib << 30,
                free_bytes: None,
                driver: None,
            }],
            simulated: false,
        }
    }

    fn models(names: &[&str]) -> std::path::PathBuf {
        // Tests run at once: each call gets a folder of its own.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "acemusic-launch-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            names.join("+")
        ));
        let _ = std::fs::remove_dir_all(&root);
        for name in names {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("config.json"), "{}").unwrap();
        }
        root
    }

    fn argument<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
        let at = launch.arguments.iter().position(|item| item == name)?;
        launch.arguments.get(at + 1).map(String::as_str)
    }

    fn moore_threads() -> Hardware {
        Hardware {
            os: "linux",
            arch: "x86_64",
            ram_bytes: Some(2 << 40),
            unified_memory: false,
            gpus: vec![Gpu {
                index: 0,
                vendor: "musa",
                name: "MTT S5000".into(),
                family: Family::Unknown,
                total_bytes: 80 << 30,
                free_bytes: None,
                driver: None,
            }],
            simulated: false,
        }
    }

    #[test]
    fn the_audio_window_follows_the_flag_then_the_saved_choice() {
        // The flag of this launch forces the fixed window and nothing overrides it.
        assert_eq!(fixed_window(true, &json!({"fixed_window": false})).unwrap(), (true, "cli"));
        // Without a flag the saved choice applies; nothing saved keeps the fixed default.
        assert_eq!(fixed_window(false, &json!({})).unwrap(), (true, "default"));
        assert_eq!(
            fixed_window(false, &json!({"fixed_window": false})).unwrap(),
            (false, "settings")
        );
        assert_eq!(
            fixed_window(false, &json!({"fixed_window": true})).unwrap(),
            (true, "settings")
        );
        // A hand-edited value that is not a boolean is refused, not silently ignored.
        assert!(fixed_window(false, &json!({"fixed_window": "yes"})).is_err());
    }

    #[test]
    fn a_moore_threads_card_runs_vllm_and_the_released_drafter() {
        let root = models(&["lm", "drafter"]);
        std::fs::write(root.join("drafter/model.safetensors"), b"weights").unwrap();
        let launch = decide(
            &moore_threads(),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(argument(&launch, "--backend"), Some("pytorch"));
        assert_eq!(argument(&launch, "--lm-backend"), Some("vllm"));
        assert_eq!(
            argument(&launch, "--drafter"),
            Some(root.join("drafter").to_str().unwrap())
        );
        assert_eq!(launch.report["applied"]["drafter"], json!(root.join("drafter")));

        // Without the drafter's weights the language model runs alone, and the note says so.
        let bare = models(&["lm", "drafter"]);
        let alone = decide(
            &moore_threads(),
            &Flags::default(),
            &json!({}),
            &bare,
            &|_| None,
        );
        assert_eq!(argument(&alone, "--drafter"), None);
        assert!(
            alone.report["notes"][0]
                .as_str()
                .unwrap_or_default()
                .contains("draft"),
            "{}",
            alone.report["notes"]
        );

        // A caller's own drafter is left in place, and the automatic choice can be turned off.
        let explicit = decide(
            &moore_threads(),
            &Flags {
                explicit_drafter: true,
                ..Flags::default()
            },
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(argument(&explicit, "--drafter"), None);
        let off = decide(&moore_threads(), &Flags::default(), &json!({}), &root, &|name| {
            (name == "ACEMUSIC_AUTO_CONFIG").then(|| "0".to_string())
        });
        assert_eq!(argument(&off, "--backend"), None);
    }

    fn variable<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
        launch
            .environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn a_ten_gigabyte_gpu_gets_its_row() {
        let root = models(&["lm", "lm-int8", "lm-int4"]);
        let launch = decide(
            &computer(10, Family::Ampere),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(
            argument(&launch, "--target"),
            Some(root.join("lm-int8").to_str().unwrap())
        );
        assert_eq!(
            argument(&launch, "--kv-cache-memory-bytes"),
            Some("536870912")
        );
        assert_eq!(argument(&launch, "--gpu-memory-utilization"), Some("0.3"));
        assert!(!launch.staged);
        for name in [
            "ACEMUSIC_LOW_VRAM",
            "ACEMUSIC_SPLIT_VOCAB",
            "ACEMUSIC_DECODER_HALF",
        ] {
            assert_eq!(variable(&launch, name), Some("1"), "{name}");
        }
        assert_eq!(variable(&launch, "ACEMUSIC_AUDIO_VRAM_GIB"), Some("4"));
        assert_eq!(launch.report["applied"]["precision"], "int8");
        assert_eq!(launch.report["mode"], "auto");
    }

    #[test]
    fn a_prepared_drafter_follows_its_target_and_respects_overrides() {
        let root = models(&["lm", "lm-int8"]);
        let target = root.join("lm-int8");
        let cache = target.join(".acemusic/drafter");
        std::fs::create_dir_all(&cache).unwrap();
        let mut flags = Flags {
            music_drafter_target: Some(target),
            ..Flags::default()
        };
        let launch = |flags: &Flags, saved: Value| {
            decide(&computer(10, Family::Ampere), flags, &saved, &root, &|_| {
                None
            })
        };
        std::fs::write(cache.join("model.safetensors"), []).unwrap();
        assert_eq!(argument(&launch(&flags, json!({})), "--drafter"), None);
        std::fs::write(cache.join("config.json"), "{}").unwrap();
        let ready = launch(&flags, json!({}));
        assert_eq!(argument(&ready, "--drafter"), cache.to_str());
        assert_eq!(
            argument(&ready, "--kv-cache-memory-bytes"),
            Some("1073741824")
        );
        let manual = launch(
            &flags,
            json!({"mode":"manual", "kv_cache_memory_bytes":12345}),
        );
        assert_eq!(argument(&manual, "--kv-cache-memory-bytes"), Some("12345"));
        flags.target = Some(root.join("lm"));
        assert_eq!(argument(&launch(&flags, json!({})), "--drafter"), None);
        flags.target = None;
        flags.explicit_drafter = true;
        assert_eq!(argument(&launch(&flags, json!({})), "--drafter"), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_large_gpu_gets_no_memory_switches() {
        let root = models(&["lm"]);
        let launch = decide(
            &computer(24, Family::Ada),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(argument(&launch, "--drafter"), None);
        let notes = launch.report["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .all(|note| !note.as_str().unwrap().contains("draft"))
        );
        assert_eq!(argument(&launch, "--target"), None); // the executor's own default: lm
        assert_eq!(variable(&launch, "ACEMUSIC_LOW_VRAM"), None);
        assert_eq!(launch.report["applied"]["precision"], "bf16");
        assert_eq!(launch.report["applied"]["low_vram"], false);
    }

    #[test]
    fn a_six_gigabyte_gpu_is_staged() {
        let root = models(&["lm-int4"]);
        let launch = decide(
            &computer(6, Family::Ampere),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert!(launch.staged);
        assert_eq!(launch.report["applied"]["precision"], "int4");
    }

    #[test]
    fn flags_and_the_users_environment_win() {
        let root = models(&["lm", "lm-int8", "lm-int4"]);
        let flags = Flags {
            precision: Some(Precision::Int4),
            staged: true,
            kv_cache: true,
            ..Flags::default()
        };
        let environment = |name: &str| (name == "ACEMUSIC_SPLIT_VOCAB").then(|| "0".to_string());
        let launch = decide(
            &computer(10, Family::Ampere),
            &flags,
            &json!({}),
            &root,
            &environment,
        );
        assert_eq!(
            argument(&launch, "--target"),
            Some(root.join("lm-int4").to_str().unwrap())
        );
        assert_eq!(argument(&launch, "--kv-cache-memory-bytes"), None);
        assert!(launch.staged);
        assert_eq!(variable(&launch, "ACEMUSIC_SPLIT_VOCAB"), None);
        assert_eq!(launch.report["applied"]["split_vocab"], false);
        // An explicit --target leaves the language model alone.
        let launch = decide(
            &computer(10, Family::Ampere),
            &Flags {
                target: Some(root.join("lm")),
                ..Flags::default()
            },
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(argument(&launch, "--target"), None);
        assert!(launch.report["applied"]["precision"].is_null());
    }

    #[test]
    fn saved_manual_choices_lie_over_the_recommendation() {
        let root = models(&["lm", "lm-int8", "lm-int4"]);
        let saved =
            json!({"mode": "manual", "precision": "int4", "staged": true, "split_vocab": false});
        let launch = decide(
            &computer(10, Family::Ampere),
            &Flags::default(),
            &saved,
            &root,
            &|_| None,
        );
        assert_eq!(launch.report["applied"]["precision"], "int4");
        assert!(launch.staged);
        assert_eq!(variable(&launch, "ACEMUSIC_SPLIT_VOCAB"), None);
        assert_eq!(variable(&launch, "ACEMUSIC_LOW_VRAM"), Some("1")); // kept from the row
        assert_eq!(launch.report["mode"], "manual");
    }

    #[test]
    fn nothing_is_chosen_where_the_plan_does_not_apply() {
        let root = models(&["lm", "lm-int8"]);
        let untouched = |launch: Launch| {
            assert!(launch.arguments.is_empty() && launch.environment.is_empty() && !launch.staged);
            assert!(launch.report["applied"].is_null());
        };
        untouched(decide(
            &computer(10, Family::Ampere),
            &Flags::default(),
            &json!({"mode": "off"}),
            &root,
            &|_| None,
        ));
        untouched(decide(
            &computer(10, Family::Ampere),
            &Flags {
                other_runtime: true,
                ..Flags::default()
            },
            &json!({}),
            &root,
            &|_| None,
        ));
        untouched(decide(
            &computer(10, Family::Ampere),
            &Flags::default(),
            &json!({}),
            &root,
            &|name| (name == "ACEMUSIC_AUTO_CONFIG").then(|| "0".to_string()),
        ));
        let mut none = computer(10, Family::Ampere);
        none.gpus.clear();
        untouched(decide(&none, &Flags::default(), &json!({}), &root, &|_| {
            None
        }));
    }

    #[test]
    fn apple_silicon_loads_the_largest_precision_the_memory_fits() {
        let root = models(&["lm", "drafter"]);
        let mac = |chip: &str, gib: u64| Hardware {
            os: "macos",
            arch: "aarch64",
            ram_bytes: Some(gib << 30),
            unified_memory: true,
            gpus: vec![Gpu {
                index: 0,
                vendor: "apple",
                name: chip.into(),
                family: Family::Unknown,
                total_bytes: gib << 30,
                free_bytes: None,
                driver: None,
            }],
            simulated: false,
        };
        let small = decide(
            &mac("Apple M2", 16),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert!(small.staged && small.environment.is_empty());
        // 16 GiB fits 8-bit but not bfloat16, so the engine starts at 8 bits.
        assert_eq!(argument(&small, "--bits"), Some("8"));
        assert_eq!(small.report["applied"], json!({"precision": "int8", "staged": true}));
        assert!(
            summary(&small.report).contains("Apple M2, 16.0 GiB; language model int8, staged")
        );
        // The measured M3 Ultra case: bfloat16 costs almost nothing in time there.
        let ultra = decide(
            &mac("Apple M3 Ultra", 512),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert!(!ultra.staged);
        assert_eq!(argument(&ultra, "--bits"), Some("16"));
        assert_eq!(ultra.report["applied"]["precision"], "bf16");
        let large = decide(
            &mac("Apple M5 Max", 16),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert!(!large.staged && large.environment.is_empty());
        assert_eq!(argument(&large, "--bits"), Some("8"));
        // A saved choice to stream anyway is kept; its precision is still honored.
        let saved =
            json!({"mode": "manual", "staged": false, "low_vram": true, "precision": "int8"});
        let streamed = decide(&mac("Apple M2", 16), &Flags::default(), &saved, &root, &|_| {
            None
        });
        assert!(!streamed.staged && streamed.environment.is_empty());
        assert_eq!(argument(&streamed, "--bits"), Some("8"));
        // A --bits named on the command line wins over the plan.
        let named = decide(
            &mac("Apple M3 Ultra", 512),
            &Flags {
                explicit_bits: true,
                ..Flags::default()
            },
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(argument(&named, "--bits"), None);
        assert!(named.report["applied"].get("precision").is_none());
    }

    #[test]
    fn an_amd_gpu_gets_pytorch_and_the_runtime_its_host_can_run() {
        let mut amd = computer(16, Family::Unknown);
        amd.gpus[0].vendor = "amd";
        amd.gpus[0].name = "AMD Radeon RX 9060 XT".into();
        let root = models(&["lm", "dit", "decoder"]);
        let launch = decide(&amd, &Flags::default(), &json!({}), &root, &|_| None);
        // Neither choice is the executor's default, so both are stated for the launch.
        assert_eq!(argument(&launch, "--backend"), Some("pytorch"));
        // Windows has no vLLM build here, so the captured-graph runtime runs the language model.
        assert_eq!(argument(&launch, "--lm-backend"), Some("nanovllm"));
        // That runtime packs the released weights itself, so it takes no vLLM budget.
        assert_eq!(argument(&launch, "--target"), None);
        assert_eq!(argument(&launch, "--kv-cache-memory-bytes"), None);
        assert_eq!(argument(&launch, "--gpu-memory-utilization"), None);
        assert!(
            !launch.staged
                && !launch
                    .environment
                    .iter()
                    .any(|(name, _)| name == "ACEMUSIC_LOW_VRAM")
        );
        assert_eq!(launch.report["applied"]["language_model"], "nanovllm");
        assert_eq!(launch.report["applied"]["audio"], "pytorch");
        let line = summary(&launch.report);
        assert!(line.contains("AMD Radeon RX 9060 XT"), "{line}");
        assert!(
            line.contains("language model on nanovllm, audio on pytorch"),
            "{line}"
        );
        // Linux runs the ROCm build of vLLM, and the audio models share the card with it.
        amd.os = "linux";
        let linux = decide(&amd, &Flags::default(), &json!({}), &root, &|_| None);
        assert_eq!(argument(&linux, "--lm-backend"), Some("vllm"));
        assert_eq!(linux.report["applied"]["language_model"], "vllm");
        assert_eq!(
            argument(&linux, "--kv-cache-memory-bytes"),
            Some("2147483648")
        );
        assert_eq!(argument(&linux, "--gpu-memory-utilization"), Some("0.5"));
        assert!(
            summary(&linux.report).contains("language model on vllm at bf16, audio on pytorch")
        );
        // A small AMD card takes turns, so the low-VRAM switch is passed too.
        let mut small_amd = computer(8, Family::Unknown);
        small_amd.gpus[0].vendor = "amd";
        let small = decide(&small_amd, &Flags::default(), &json!({}), &root, &|_| None);
        assert_eq!(variable(&small, "ACEMUSIC_LOW_VRAM"), Some("1"));
        assert_eq!(variable(&small, "ACEMUSIC_AUDIO_VRAM_GIB"), Some("4"));
    }

    #[test]
    fn an_amd_gpu_on_linux_loads_the_precision_asked_for() {
        let mut amd = computer(16, Family::Unknown);
        amd.gpus[0].vendor = "amd";
        amd.os = "linux";
        let root = models(&["lm", "lm-int4", "dit", "decoder"]);
        // Nothing asked: the released bfloat16 checkpoint, which the executor finds itself.
        let plain = decide(&amd, &Flags::default(), &json!({}), &root, &|_| None);
        assert_eq!(argument(&plain, "--target"), None);
        assert_eq!(plain.report["applied"]["precision"], "bf16");
        let flags = Flags {
            precision: Some(Precision::Int4),
            ..Flags::default()
        };
        let launch = decide(&amd, &flags, &json!({}), &root, &|_| None);
        assert_eq!(
            argument(&launch, "--target"),
            Some(root.join("lm-int4").to_str().unwrap())
        );
        assert_eq!(launch.report["applied"]["precision"], "int4");
        let line = summary(&launch.report);
        assert!(line.contains("language model on vllm at int4"), "{line}");
        // A saved manual choice counts when this launch has no flag.
        let saved = json!({"mode": "manual", "precision": "int4"});
        let manual = decide(&amd, &Flags::default(), &saved, &root, &|_| None);
        assert_eq!(
            argument(&manual, "--target"),
            Some(root.join("lm-int4").to_str().unwrap())
        );
        // A precision that is not installed is said so, and the installed one loads.
        let flags = Flags {
            precision: Some(Precision::Int8),
            ..Flags::default()
        };
        let missing = decide(&amd, &flags, &json!({}), &root, &|_| None);
        assert!(
            missing.report["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note.as_str().unwrap().contains("lm-int8 is missing")),
            "{}",
            missing.report["notes"]
        );
        // A folder the caller named is theirs.
        let flags = Flags {
            precision: Some(Precision::Int4),
            target: Some(root.join("lm")),
            ..Flags::default()
        };
        let named = decide(&amd, &flags, &json!({}), &root, &|_| None);
        assert_eq!(argument(&named, "--target"), None);
    }

    #[test]
    fn an_amd_gpu_keeps_the_budgets_the_caller_gave() {
        let mut amd = computer(16, Family::Unknown);
        amd.gpus[0].vendor = "amd";
        amd.os = "linux";
        let root = models(&["lm", "dit", "decoder"]);
        let flags = Flags {
            kv_cache: true,
            gpu_memory_utilization: true,
            ..Flags::default()
        };
        let launch = decide(&amd, &flags, &json!({}), &root, &|_| None);
        assert_eq!(argument(&launch, "--lm-backend"), Some("vllm"));
        assert_eq!(argument(&launch, "--kv-cache-memory-bytes"), None);
        assert_eq!(argument(&launch, "--gpu-memory-utilization"), None);
    }

    #[test]
    fn missing_quantized_weights_are_reported() {
        let root = models(&["lm"]);
        let launch = decide(
            &computer(10, Family::Ampere),
            &Flags::default(),
            &json!({}),
            &root,
            &|_| None,
        );
        assert_eq!(launch.report["applied"]["precision"], "bf16");
        assert!(
            launch.report["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note.as_str().unwrap().contains("needs more GPU memory"))
        );
        assert!(summary(&launch.report).contains("language model bf16, streamed, low_vram"));
    }
}
