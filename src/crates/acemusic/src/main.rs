//! Native CLI. Model execution stays in the existing resident service.
mod args;
mod client;
mod daemon;
mod profile_report;
mod score;
mod service;
mod terminal;

use std::sync::atomic::{AtomicBool, Ordering};
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub struct Interrupted;
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Interrupted")
    }
}
impl std::error::Error for Interrupted {}

/// Some commands print their actionable failure to stdout before exiting.
#[derive(Debug)]
pub struct ReportedFailure;
impl std::fmt::Display for ReportedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Failure already reported")
    }
}
impl std::error::Error for ReportedFailure {}
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

/// `acemusic download`: the folders this computer's configuration loads, from Hugging
/// Face or ModelScope, into the models folder, which is then saved as the one to use.
fn download(options: &clap::ArgMatches, python: Option<&std::path::Path>) -> anyhow::Result<i32> {
    use acemusic::fetch::{self, Hub, Source};
    use acemusic::plan::{Precision, Runtime};
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let json = options.get_flag("json");
    let quiet = options.get_flag("quiet") || json;
    let saved = acemusic::settings::read();
    let plan = acemusic::plan::recommend(&acemusic::hardware::detect());
    let runtime = plan.as_ref().map_or(Runtime::Vllm, |plan| plan.runtime);
    // As the service decides: a flag, the saved manual choice, the recommendation.
    let precision = options
        .get_one::<String>("precision")
        .map(String::as_str)
        .or_else(|| {
            saved["launch"]["precision"]
                .as_str()
                .filter(|_| saved["launch"]["mode"] == "manual")
        })
        .and_then(Precision::parse)
        .or(plan.as_ref().map(|plan| plan.precision))
        .unwrap_or(Precision::Bf16);
    let root = options
        .get_one::<String>("models")
        .map(std::path::PathBuf::from)
        .or_else(|| saved["models"].as_str().map(std::path::PathBuf::from))
        .unwrap_or_else(fetch::default_directory);
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()?.join(root)
    };
    let preparing = python.is_some();
    // Concurrent setup processes must not share a partial download or conversion.
    let _setup_lock = if preparing {
        std::fs::create_dir_all(&root)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(".acemusic-setup.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        Some(lock)
    } else {
        None
    };
    let local_target = if runtime == Runtime::Mlx {
        Some(fetch::mlx_target(&root, precision))
    } else {
        acemusic::plan::resolve_target(&root, precision).0
    };
    let complete = |dir: &std::path::Path| {
        dir.join("model.safetensors").is_file() && dir.join("config.json").is_file()
    };
    // The drafter quantized like this language model, else the BF16 one.
    let drafter_for = |target: &std::path::Path, available: &dyn Fn(&str) -> bool| {
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("lm");
        fetch::drafter_folder(runtime, name, available)
    };
    // An existing installation can prepare its drafter with both hubs offline.
    let installed = local_target.filter(|dir| complete(dir));
    if let (Some(python), Some(target)) = (python, installed.as_ref()) {
        let drafter = drafter_for(target, &|_| true);
        if complete(&root.join(drafter)) {
            return finish_setup(
                python,
                runtime,
                &root,
                target,
                &root.join(drafter),
                quiet,
                json,
            );
        }
    }
    let hub = match options.get_one::<String>("source").map(String::as_str) {
        Some("huggingface") => Hub::new(Source::HuggingFace, None),
        Some("modelscope") => Hub::new(Source::ModelScope, None),
        _ => {
            let first = Hub::new(Source::HuggingFace, None);
            if first.reachable() {
                first
            } else {
                Hub::new(Source::ModelScope, None)
            }
        }
    };
    let remote = match hub.list() {
        Ok(remote) => remote,
        Err(error) => {
            // The matching drafter is not installed and the hub cannot say whether it is
            // published: a BF16 drafter already installed serves this language model too.
            if let (Some(python), Some(target)) = (python, installed.as_ref())
                && complete(&root.join("drafter"))
            {
                if !quiet {
                    eprintln!(
                        "{error}\nPreparing the drafter from the BF16 one already installed."
                    );
                }
                return finish_setup(
                    python,
                    runtime,
                    &root,
                    target,
                    &root.join("drafter"),
                    quiet,
                    json,
                );
            }
            if error.is::<fetch::Refused>() {
                anyhow::bail!(
                    "{error}\nSet {} to a token that can read the repository, or choose the other hub with --source.",
                    hub.source.token_variable()
                );
            }
            return Err(error);
        }
    };
    let mut folders = fetch::folders(
        fetch::folder_runtime(runtime, std::env::consts::OS),
        precision,
        &remote,
    );
    // Keep a working local LM, including its precision, when only the drafter is missing.
    let kept = installed.filter(|_| preparing);
    let target = kept.clone().unwrap_or_else(|| root.join(folders[0]));
    let drafter = drafter_for(&target, &|folder| fetch::published(&remote, folder));
    if preparing {
        folders = if kept.is_some() {
            vec![drafter]
        } else {
            vec![folders[0], drafter]
        };
    } else {
        fetch::include_installed(&mut folders, &remote, &root);
    }
    let files = fetch::select(&remote, &folders);
    let total: u64 = files.iter().map(|file| file.size).sum();
    let needed = fetch::remaining(&root, &files);
    if !quiet {
        eprintln!("Source   {} ({})", hub.endpoint, hub.repository);
        eprintln!("Folder   {}", root.display());
        eprintln!(
            "Models   {} · {:.1} GiB, {:.1} GiB still to download",
            folders.join(", "),
            gib(total),
            gib(needed)
        );
    }
    let report = |downloaded: bool| {
        serde_json::json!({
            "models": root, "source": hub.source, "repository": hub.repository, "folders": folders,
            "bytes": total, "remaining_bytes": if downloaded { 0 } else { needed }, "downloaded": downloaded,
        })
    };
    if !preparing && options.get_flag("dry-run") {
        if json {
            println!("{}", report(false));
        }
        return Ok(0);
    }
    let mut shown = std::time::Instant::now() - std::time::Duration::from_secs(1);
    // The rate over the last few seconds, from (time, bytes) a few lines back.
    let mut marks = std::collections::VecDeque::from([(std::time::Instant::now(), needed)]);
    let result = fetch::download(&hub, &files, &root, &INTERRUPTED, &mut |state| {
        if quiet || shown.elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        shown = std::time::Instant::now();
        let left = state.bytes.saturating_sub(state.bytes_done);
        marks.push_back((shown, left));
        if marks.len() > 10 {
            marks.pop_front();
        }
        let (then, before) = marks[0];
        let rate =
            before.saturating_sub(left) as f64 / shown.duration_since(then).as_secs_f64().max(0.5);
        eprint!(
            "\r\x1b[K{:5.1}%  {:.2} / {:.2} GiB  {:.1} MiB/s  {}{}",
            100.0 * state.bytes_done as f64 / state.bytes.max(1) as f64,
            gib(state.bytes_done),
            gib(state.bytes),
            rate / (1u64 << 20) as f64,
            if state.retries > 0 {
                format!("no data, trying again ({}) ", state.retries)
            } else if state.checking {
                "checking ".into()
            } else {
                String::new()
            },
            state.file
        );
    });
    if !quiet {
        eprintln!();
    }
    if let Err(error) = result {
        if error.is::<fetch::Cancelled>() {
            return Err(Interrupted.into());
        }
        return Err(error);
    }
    if let Some(python) = python {
        return finish_setup(
            python,
            runtime,
            &root,
            &target,
            &root.join(drafter),
            quiet,
            json,
        );
    }
    acemusic::settings::merge(&serde_json::json!({ "models": root }))?;
    if json {
        println!("{}", report(true));
    } else {
        println!("Models are in {}", root.display());
    }
    Ok(0)
}

/// Only activate a derived drafter after the conversion succeeds.
fn finish_setup(
    python: &std::path::Path,
    runtime: acemusic::plan::Runtime,
    root: &std::path::Path,
    target: &std::path::Path,
    drafter: &std::path::Path,
    quiet: bool,
    json: bool,
) -> anyhow::Result<i32> {
    for directory in [drafter.to_owned(), target.to_owned()] {
        for file in ["config.json", "model.safetensors"] {
            anyhow::ensure!(
                directory.join(file).is_file(),
                "Missing {}",
                directory.join(file).display()
            );
        }
    }
    let music = runtime == acemusic::plan::Runtime::Vllm;
    if music {
        let mut cmd = std::process::Command::new(python);
        acemusic::runtime::isolate(&mut cmd);
        cmd.args([
            "-I",
            "-u",
            "-m",
            "acemusic.backend.pytorch.lm_reduce_drafter",
        ])
        .arg(drafter)
        .arg(target);
        acemusic::runtime::run(&mut cmd, &mut |line| {
            if !quiet {
                eprintln!("{line}");
            }
        })?;
    }
    acemusic::settings::merge(&serde_json::json!({
        "models": root, "music_drafter_target": music.then_some(target),
    }))?;
    if json {
        println!(
            "{}",
            serde_json::json!({"python":python, "models":root,"ready":true})
        );
    } else {
        println!("Drafter ready for {}", target.display());
    }
    Ok(0)
}

fn run() -> anyhow::Result<i32> {
    let matches = args::parser().get_matches();
    if matches.get_flag("version") {
        println!(
            "acemusic {} (ACE Music V1 Flash)",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(0);
    }
    let Some((name, options)) = matches.subcommand() else {
        args::parser().print_help()?;
        println!();
        return Ok(0);
    };
    if name == "setup" {
        let python = acemusic::runtime::ensure(|line| {
            if !options.get_flag("quiet") {
                eprintln!("{line}");
            }
        })?;
        if options.get_flag("with-drafter") {
            ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Relaxed))?;
            return download(options, Some(&python));
        }
        if options.get_flag("json") {
            println!("{}", serde_json::json!({"python": python, "ready": true}));
        } else {
            println!("Python: {}", python.display());
        }
        return Ok(0);
    }
    if name == "hardware" {
        let hardware = acemusic::hardware::detect();
        let plan = acemusic::plan::recommend(&hardware);
        if options.get_flag("json") {
            println!(
                "{}",
                serde_json::json!({"hardware": hardware, "recommended": plan})
            );
            return Ok(0);
        }
        let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        println!("System    {} {}", hardware.os, hardware.arch);
        if let Some(ram) = hardware.ram_bytes {
            println!("Memory    {:.0} GiB", gib(ram));
        }
        if hardware.gpus.is_empty() {
            // Say where the search looked; a Radeon is not in nvidia-smi.
            println!(
                "GPU       none found ({})",
                match hardware.os {
                    "windows" => "nvidia-smi did not answer, no AMD adapter is listed",
                    "linux" => "nvidia-smi did not answer, no AMD card is in /sys/class/drm",
                    _ => "nvidia-smi did not answer",
                }
            );
        }
        for gpu in &hardware.gpus {
            let free = gpu
                .free_bytes
                .map(|bytes| format!(", {:.1} GiB free", gib(bytes)))
                .unwrap_or_default();
            let kind = if hardware.unified_memory {
                "unified memory"
            } else {
                "VRAM"
            };
            println!(
                "GPU {}     {} · {:.1} GiB {kind}{free}{}",
                gpu.index,
                gpu.name,
                gib(gpu.total_bytes),
                if hardware.simulated && gpu.index == 0 {
                    " (simulated)"
                } else {
                    ""
                }
            );
        }
        match plan {
            None => match hardware.musa() {
                // The MUSA stack is prepared by hand with pip, so there is no plan to apply.
                // Name the card and the document rather than the generic sentence.
                Some(gpu) => println!(
                    "No plan is measured for {name}: its MUSA PyTorch and vLLM builds are \
                     prepared by hand. The service still starts vLLM and PyTorch and uses \
                     the released drafter when drafter/ is installed. Steps and supported \
                     precisions: docs/MUSA.md.",
                    name = gpu.name
                ),
                None => println!(
                    "
No configuration is chosen automatically for this computer; the service uses its defaults."
                ),
            },
            Some(plan) => {
                use acemusic::plan::Runtime;
                let on = |value: bool| if value { "on" } else { "off" };
                println!(
                    "
Recommended ({} class{})",
                    plan.tier,
                    if plan.supported {
                        ""
                    } else {
                        ", below the supported sizes"
                    }
                );
                match plan.runtime {
                    Runtime::Mlx => {
                        println!(
                            "  Language model   4-bit unless --bits or the page asks for another"
                        )
                    }
                    Runtime::Rocm => {
                        let runtime = acemusic::plan::rocm_language_model(std::env::consts::OS);
                        println!(
                            "  Language model   {} on {runtime} (--lm-backend {runtime})",
                            plan.precision.name()
                        );
                        println!(
                            "  Audio models     PyTorch DiT and audio decoder (--backend pytorch)"
                        );
                    }
                    Runtime::Vllm => println!("  Language model   {}", plan.precision.name()),
                }
                println!(
                    "  Generation       {}",
                    if plan.staged {
                        "staged: the language model finishes before audio starts"
                    } else {
                        "streamed"
                    }
                );
                if plan.runtime != Runtime::Mlx {
                    println!("  Low-VRAM mode    {}", on(plan.low_vram));
                }
                if plan.runtime == Runtime::Vllm {
                    println!("  Vocabulary split {}", on(plan.split_vocab));
                    println!("  float16 decoder  {}", on(plan.decoder_half));
                    println!(
                        "  Draft model      {}",
                        match plan.drafter {
                            acemusic::plan::Drafter::Yes => "recommended",
                            acemusic::plan::Drafter::Untested => "not measured for this size",
                            acemusic::plan::Drafter::Unprofitable => "off: slower here",
                        }
                    );
                }
                for note in &plan.notes {
                    println!("  Note: {note}");
                }
                println!("
The service applies this by itself. Flags of `acemusic service start` (--staged, and --precision with an NVIDIA GPU, ...) override it for one launch.");
            }
        }
        return Ok(0);
    }
    if name == "download" {
        ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Relaxed))?;
        return download(options, None);
    }
    if name == "serve" {
        // Preserve explicit/legacy Python installations before automatic setup.
        if options.get_one::<u16>("upstream-port").is_none() {
            acemusic::runtime::prepare_for_launch(|line| eprintln!("{line}"))?;
        }
        // Pass the validated original arguments through without losing paths or flag spellings.
        return daemon::serve(options);
    }
    let (name, options) = if name == "service" {
        options
            .subcommand()
            .expect("clap requires a service action")
    } else {
        (name, options)
    };
    ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::Relaxed))?;
    // Service actions have their own dispatch names; top-level stop remains a song control.
    let action = if matches.subcommand_name() == Some("service") {
        match name {
            "start" => "service-start",
            "stop" => "service-stop",
            _ => unreachable!(),
        }
    } else {
        name
    };
    client::Client::new(options)?.execute(action)?;
    Ok(0)
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(error) if error.is::<Interrupted>() => 130,
        Err(error) if error.is::<ReportedFailure>() => 1,
        Err(error) => {
            eprintln!("Error: {error:#}");
            1
        }
    };
    std::process::exit(code);
}
