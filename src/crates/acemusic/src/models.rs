//! What a models folder holds, read from the file system only — and what a node has
//! installed across all of its model places, for a peer on the local network to copy
//! from instead of downloading.
use crate::plan::{self, Precision};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Inspection {
    pub path: String,
    pub exists: bool,
    /// Installed language-model precisions, as folders `lm`, `lm-int8`, ...
    pub precisions: Vec<Precision>,
    /// Precisions with a language model MLX quantized ahead of time: `lm-mlx-4bit`, ...
    pub mlx: Vec<Precision>,
    pub dit: bool,
    pub decoder: bool,
    pub drafter: bool,
    /// Enough to make a song: a language model, the DiT and the audio decoder.
    pub complete: bool,
    /// For a wanted precision: what would be loaded, and why when it is something else.
    pub loads: Option<Precision>,
    pub note: Option<String>,
}

pub fn inspect(folder: &Path, wanted: Option<Precision>) -> Inspection {
    let has = |name: &str| folder.join(name).join("config.json").is_file();
    let precisions: Vec<Precision> = Precision::ALL
        .into_iter()
        .filter(|precision| has(precision.directory()))
        .collect();
    let mlx: Vec<Precision> = Precision::ALL
        .into_iter()
        .filter(|precision| crate::fetch::mlx_folder(*precision).is_some_and(has))
        .collect();
    let decoder = has("decoder");
    let dit = has("dit");
    let (loads, note) = match wanted {
        Some(wanted) => {
            let (_, loads, note) = plan::resolve_target(folder, wanted);
            (loads, note)
        }
        None => (None, None),
    };
    Inspection {
        path: folder.to_string_lossy().into_owned(),
        exists: folder.is_dir(),
        complete: (!precisions.is_empty() || !mlx.is_empty()) && dit && decoder,
        precisions,
        mlx,
        dit,
        decoder,
        drafter: has("drafter"),
        loads,
        note,
    }
}

/// The places a node keeps models: the Hugging Face cache, the app's models folder
/// and any extra folders settings name (SheetSage2 & co).
pub struct Roots {
    pub hf: Option<PathBuf>,
    pub models: Option<PathBuf>,
    pub extra: Vec<PathBuf>,
}

/// The Hugging Face hub cache: `$HF_HOME/hub` when the environment names it, else the
/// default cache folder. None when neither exists.
pub fn hf_hub_root() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HF_HOME") {
        let hub = PathBuf::from(home).join("hub");
        if hub.is_dir() {
            return Some(hub);
        }
    }
    let hub = crate::address::home().join(".cache/huggingface/hub");
    hub.is_dir().then_some(hub)
}

#[derive(Serialize)]
struct FileRow {
    path: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Serialize)]
struct Item {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    bytes: u64,
    files: Vec<FileRow>,
}

#[derive(Serialize)]
struct Root {
    kind: &'static str,
    path: String,
    bytes: u64,
    items: Vec<Item>,
}

/// What this node has installed, as one document a peer can show and select from:
/// every Hugging Face repository revision with a snapshot, the models-folder
/// components, and the extra settings-named folders. Listing only — copying files
/// between nodes is a separate, user-initiated step.
pub fn catalog(roots: &Roots) -> Value {
    let mut listed = Vec::new();
    if let Some(root) = roots.hf.as_deref().and_then(hf_root_json) {
        listed.push(root);
    }
    if let Some(root) = roots
        .models
        .as_deref()
        .and_then(|dir| folder_root_json("models", dir))
    {
        listed.push(root);
    }
    for dir in &roots.extra {
        if let Some(root) = folder_root_json("dir", dir) {
            listed.push(root);
        }
    }
    let bytes: u64 = listed.iter().map(|root| root.bytes).sum();
    json!({"roots": listed, "bytes": bytes})
}

fn hf_root_json(hub: &Path) -> Option<Root> {
    let mut items = Vec::new();
    for entry in fs::read_dir(hub).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(repo) = name.strip_prefix("models--") else {
            continue;
        };
        // A repository without snapshots is a stub (refs only) — not installed, skipped.
        let Ok(revisions) = fs::read_dir(entry.path().join("snapshots")) else {
            continue;
        };
        for revision in revisions.flatten() {
            let files = walk_files(&revision.path());
            if files.is_empty() {
                continue;
            }
            let bytes: u64 = files.iter().map(|file| file.size).sum();
            items.push(Item {
                name: repo_display(repo),
                revision: Some(revision.file_name().to_string_lossy().into_owned()),
                bytes,
                files,
            });
        }
    }
    if items.is_empty() {
        return None;
    }
    items.sort_by(|a, b| (&a.name, &a.revision).cmp(&(&b.name, &b.revision)));
    let bytes: u64 = items.iter().map(|item| item.bytes).sum();
    Some(Root {
        kind: "hf",
        path: hub.to_string_lossy().into_owned(),
        bytes,
        items,
    })
}

/// `models--ACE-Step--Ace-Step1.5` reads as `ACE-Step/Ace-Step1.5`; a name without
/// the org separator is shown as it stands.
fn repo_display(stripped: &str) -> String {
    match stripped.split_once("--") {
        Some((org, repo)) => format!("{org}/{repo}"),
        None => stripped.to_string(),
    }
}

fn folder_root_json(kind: &'static str, dir: &Path) -> Option<Root> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Dot-names are lock files, virtualenvs and .DS_Store — never shareable
        // content, and walking a .venv costs thousands of entries for nothing.
        if name.starts_with('.') {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let files = if metadata.is_dir() {
            walk_files(&path)
        } else {
            vec![FileRow {
                path: name.clone(),
                size: metadata.len(),
                sha256: None,
            }]
        };
        if files.is_empty() {
            continue;
        }
        let bytes: u64 = files.iter().map(|file| file.size).sum();
        items.push(Item {
            name,
            revision: None,
            bytes,
            files,
        });
    }
    if items.is_empty() {
        return None;
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    let bytes: u64 = items.iter().map(|item| item.bytes).sum();
    Some(Root {
        kind,
        path: dir.to_string_lossy().into_owned(),
        bytes,
        items,
    })
}

/// Every file under `dir`, with its path relative to `dir`. Metadata follows links, so
/// a Hugging Face snapshot reports the size of the blob it points at.
fn walk_files(dir: &Path) -> Vec<FileRow> {
    let mut rows = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            rows.push(FileRow {
                path: relative,
                size: metadata.len(),
                sha256: blob_hash(&path),
            });
        }
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows
}

/// The Hugging Face cache names blobs by their sha256, so a snapshot file that links
/// to one carries its hash for free. A plain file has none.
fn blob_hash(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    let name = target.file_name()?.to_string_lossy().into_owned();
    (name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit())).then_some(name)
}

/// One path segment that can never escape its place: no `.`/`..`, no separators of
/// either kind, no colon (drive/protocol), no control bytes, bounded length.
fn safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 512
        && segment != "."
        && segment != ".."
        && !segment.contains('/')
        && !segment.contains('\\')
        && !segment.contains(':')
        && !segment.contains('\0')
}

/// A relative path made of safe segments; `allow_slashes` admits the multi-segment
/// form (a file inside a repository), the single-component form is for names.
fn safe_relative(part: &str, allow_slashes: bool) -> bool {
    if part.is_empty()
        || part.len() > 4096
        || part.starts_with('/')
        || part.starts_with('~')
        || part.contains('\\')
        || part.contains('\0')
    {
        return false;
    }
    part.split('/').all(safe_segment) && (allow_slashes || !part.contains('/'))
}

/// An item name: `org/repo` for the Hugging Face kind, one plain name for folders.
fn item_safe(kind: &str, item: &str) -> bool {
    match kind {
        "hf" => {
            let mut halves = item.split('/');
            matches!(
                (halves.next(), halves.next(), halves.next()),
                (Some(org), Some(repo), None) if safe_segment(org) && safe_segment(repo)
            )
        }
        _ => safe_relative(item, false),
    }
}

/// Resolve a catalog selection to the file to serve. Every part is checked and the
/// result must canonicalize inside its root, so a request can never walk out — not
/// even through a symlinked snapshot.
pub fn resolve_served(
    kind: &str,
    item: &str,
    revision: Option<&str>,
    file: &str,
    roots: &Roots,
) -> Option<PathBuf> {
    if !item_safe(kind, item) || !safe_relative(file, true) {
        return None;
    }
    match kind {
        "hf" => {
            let revision = revision.filter(|revision| safe_relative(revision, false))?;
            let hub = roots.hf.as_deref()?;
            let repo = hub.join(format!("models--{}", item.replace('/', "--")));
            confined(repo.join("snapshots").join(revision).join(file), hub)
        }
        "models" => {
            let dir = roots.models.as_deref()?;
            confined(dir.join(item).join(file), dir)
        }
        "dir" => {
            let dir = roots.extra.first()?;
            confined(dir.join(item).join(file), dir)
        }
        _ => None,
    }
}

/// The canonical path must exist and live inside the canonical root.
fn confined(path: PathBuf, root: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let candidate = path.canonicalize().ok()?;
    candidate.starts_with(&root).then_some(candidate)
}

/// Fetch a peer's model catalog through this node: the browser never talks to the
/// peer directly, and the token never sits in a URL.
pub fn peer_catalog(source: &str, token: &str) -> Result<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut request = agent.get(&format!("{}/api/models", source.trim_end_matches('/')));
    if !token.is_empty() {
        request = request.header("x-acemusic-token", token);
    }
    let response = request.call()?;
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let text = body.read_to_string()?;
    if status != 200 {
        bail!("the peer answered {status}");
    }
    serde_json::from_str(&text).context("the peer's catalog was not JSON")
}

/// One file a peer asks to receive: its catalog path, its size and — for Hugging
/// Face cache files — the hash its blob name already carries.
#[derive(Debug, Clone, Deserialize)]
pub struct CopyFile {
    pub path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CopyItem {
    pub root: String,
    pub item: String,
    #[serde(default)]
    pub revision: Option<String>,
    pub files: Vec<CopyFile>,
}

#[derive(Debug, Deserialize)]
pub struct CopyRequest {
    pub source: String,
    #[serde(default)]
    pub token: String,
    pub items: Vec<CopyItem>,
}

#[derive(Default)]
struct CopyProgress {
    running: bool,
    total_files: usize,
    done_files: usize,
    total_bytes: u64,
    done_bytes: u64,
    current: String,
    errors: Vec<String>,
}

static COPY: OnceLock<Mutex<CopyProgress>> = OnceLock::new();
static PARTS: AtomicUsize = AtomicUsize::new(0);

fn progress() -> &'static Mutex<CopyProgress> {
    COPY.get_or_init(Default::default)
}

/// The copy's progress, for the UI to poll: files and bytes done, what is being
/// fetched now, and every error collected so far.
pub fn status() -> Value {
    let p = progress().lock().unwrap();
    json!({
        "running": p.running,
        "total_files": p.total_files,
        "done_files": p.done_files,
        "total_bytes": p.total_bytes,
        "done_bytes": p.done_bytes,
        "current": p.current,
        "errors": p.errors,
    })
}

/// Start a copy on a background thread. One copy runs at a time: progress stays
/// readable and no two copies race for the same destination.
pub fn start(request: CopyRequest, roots: Roots) -> Result<()> {
    {
        let mut p = progress().lock().unwrap();
        if p.running {
            bail!("A model copy is already running");
        }
        p.total_files = request.items.iter().map(|item| item.files.len()).sum();
        p.total_bytes = request
            .items
            .iter()
            .flat_map(|item| item.files.iter())
            .map(|file| file.size)
            .sum();
        p.done_files = 0;
        p.done_bytes = 0;
        p.current = String::new();
        p.errors = Vec::new();
        p.running = true;
    }
    let spawned = std::thread::Builder::new()
        .name("model-copy".into())
        .spawn(move || {
            let outcome = run_copy(&request, &roots);
            let mut p = progress().lock().unwrap();
            p.running = false;
            if let Err(error) = outcome {
                p.errors.push(error.to_string());
            }
        });
    match spawned {
        Ok(_) => Ok(()),
        Err(error) => {
            progress().lock().unwrap().running = false;
            Err(error.into())
        }
    }
}

/// Fail before transferring anything when a destination cannot be written: every
/// root the request needs is created when missing and probed, and any reason comes
/// back with the full path instead of once per file.
fn prepare_roots(request: &CopyRequest, roots: &Roots) -> Result<(), String> {
    let mut bases: Vec<PathBuf> = Vec::new();
    for item in &request.items {
        let base = match item.root.as_str() {
            "hf" => roots.hf.clone(),
            "models" => roots.models.clone(),
            "dir" => roots.extra.first().cloned(),
            _ => None,
        };
        let Some(base) = base else {
            return Err(format!(
                "this node has no {} folder — set it in its settings",
                item.root
            ));
        };
        if !base.is_absolute() {
            return Err(format!(
                "the {} folder is not an absolute path: {}",
                item.root,
                base.display()
            ));
        }
        if !bases.contains(&base) {
            bases.push(base);
        }
    }
    for base in &bases {
        fs::create_dir_all(base)
            .map_err(|error| format!("cannot create {}: {error}", base.display()))?;
        let probe = base.join(".ace-music-write-test");
        fs::write(&probe, b"")
            .map_err(|error| format!("cannot write to {}: {error}", base.display()))?;
        let _ = fs::remove_file(&probe);
    }
    Ok(())
}

fn run_copy(request: &CopyRequest, roots: &Roots) -> Result<()> {
    // Every destination is checked before a byte moves.
    prepare_roots(request, roots).map_err(anyhow::Error::msg)?;
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_per_read(Some(Duration::from_secs(600)))
        .build()
        .into();
    let source = request.source.trim_end_matches('/').to_string();
    for item in &request.items {
        let label = match &item.revision {
            Some(revision) => format!("{}/{}@{}", item.root, item.item, revision),
            None => format!("{}/{}", item.root, item.item),
        };
        for file in &item.files {
            match copy_one(&agent, &source, &request.token, item, file, &label, roots) {
                Ok(Installed::Copied) => note_done(1, 0),
                Ok(Installed::Skipped(size)) => note_done(1, size),
                Err(message) => progress().lock().unwrap().errors.push(message),
            }
        }
    }
    Ok(())
}

enum Installed {
    /// Copied; the bytes were counted while streaming.
    Copied,
    /// Already installed; its size counts now.
    Skipped(u64),
}

fn note_done(files: usize, bytes: u64) {
    let mut p = progress().lock().unwrap();
    p.done_files += files;
    p.done_bytes = p.done_bytes.saturating_add(bytes);
    p.current = String::new();
}

/// Fetch one file, verify it and place it. Errors come back as strings: one bad
/// file never stops the rest of the copy.
fn copy_one(
    agent: &ureq::Agent,
    source: &str,
    token: &str,
    item: &CopyItem,
    file: &CopyFile,
    label: &str,
    roots: &Roots,
) -> std::result::Result<Installed, String> {
    if !item_safe(&item.root, &item.item) || !safe_relative(&file.path, true) {
        return Err(format!("{label}/{}: unsafe path", file.path));
    }
    if item
        .revision
        .as_deref()
        .is_some_and(|revision| !safe_relative(revision, false))
    {
        return Err(format!("{label}: unsafe revision"));
    }
    // A blob named by its hash is verified by name; anything else skips on size.
    if existing_destination(item, file, roots).is_some_and(|destination| installed(&destination, file))
    {
        return Ok(Installed::Skipped(file.size));
    }
    let mut url = format!(
        "{source}/api/models/file?root={}&item={}",
        percent_encoding::utf8_percent_encode(&item.root, percent_encoding::NON_ALPHANUMERIC),
        percent_encoding::utf8_percent_encode(&item.item, percent_encoding::NON_ALPHANUMERIC)
    );
    if let Some(revision) = &item.revision {
        url.push_str("&revision=");
        url.push_str(
            &percent_encoding::utf8_percent_encode(revision, percent_encoding::NON_ALPHANUMERIC)
                .to_string(),
        );
    }
    url.push_str("&file=");
    url.push_str(
        &percent_encoding::utf8_percent_encode(&file.path, percent_encoding::NON_ALPHANUMERIC)
            .to_string(),
    );
    let mut request = agent.get(&url);
    if !token.is_empty() {
        request = request.header("x-acemusic-token", token);
    }
    let response = request
        .call()
        .map_err(|error| format!("{label}/{}: {error}", file.path))?;
    if response.status() != 200 {
        // The peer's own words travel back with the status: a refusal or a 404
        // says more than the number alone.
        let status = response.status();
        let text = response.into_body().read_to_string().unwrap_or_default();
        let snippet: String = text.chars().take(200).collect();
        return Err(format!(
            "{label}/{}: the peer answered {status} — {snippet}",
            file.path
        ));
    }
    progress().lock().unwrap().current = format!("{label}/{}", file.path);

    // Stream into a part file in the destination's own folder (the rename stays on
    // one filesystem), hashing as it goes.
    let stage = stage_directory(item, roots)
        .ok_or_else(|| format!("{label}: this node has no place for {} files", item.root))?;
    fs::create_dir_all(&stage)
        .map_err(|error| format!("{label}: {}: {error}", stage.display()))?;
    let part = stage.join(format!(
        ".part-{}-{}",
        std::process::id(),
        PARTS.fetch_add(1, Ordering::Relaxed)
    ));
    let mut reader = response.into_body().into_reader();
    let mut out =
        fs::File::create(&part).map_err(|error| format!("{label}: {}: {error}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut written = 0u64;
    let outcome: std::result::Result<(), String> = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                hasher.update(&buffer[..read]);
                if let Err(error) = out.write_all(&buffer[..read]) {
                    break Err(format!("{label}: {}: {error}", part.display()));
                }
                written += read as u64;
                let mut p = progress().lock().unwrap();
                p.done_bytes = p.done_bytes.saturating_add(read as u64);
            }
            Err(error) => break Err(format!("{label}/{}: {error}", file.path)),
        }
    };
    drop(out);
    if let Err(message) = outcome {
        let _ = fs::remove_file(&part);
        let mut p = progress().lock().unwrap();
        p.done_bytes = p.done_bytes.saturating_sub(written);
        return Err(message);
    }
    let hash = format!("{:x}", hasher.finalize());
    if let Some(expected) = file.sha256.as_deref().filter(|expected| *expected != hash) {
        let _ = fs::remove_file(&part);
        let mut p = progress().lock().unwrap();
        p.done_bytes = p.done_bytes.saturating_sub(written);
        return Err(format!(
            "{label}/{}: hash mismatch (expected {expected}, got {hash})",
            file.path
        ));
    }
    if file.size > 0 && written != file.size {
        let _ = fs::remove_file(&part);
        let mut p = progress().lock().unwrap();
        p.done_bytes = p.done_bytes.saturating_sub(written);
        return Err(format!(
            "{label}/{}: size mismatch (expected {}, got {written})",
            file.path, file.size
        ));
    }
    place(item, file, &hash, &part, roots).inspect_err(|_| {
        let _ = fs::remove_file(&part);
        let mut p = progress().lock().unwrap();
        p.done_bytes = p.done_bytes.saturating_sub(written);
    })?;
    Ok(Installed::Copied)
}

/// The folder a received file is staged in: the destination's own home, so placing
/// it is a rename on one filesystem.
fn stage_directory(item: &CopyItem, roots: &Roots) -> Option<PathBuf> {
    match item.root.as_str() {
        "hf" => {
            let hub = roots.hf.as_deref()?;
            Some(hub.join(format!("models--{}", item.item.replace('/', "--"))).join("blobs"))
        }
        "models" => roots.models.as_deref().map(|dir| dir.join(&item.item)),
        "dir" => roots.extra.first().map(|dir| dir.join(&item.item)),
        _ => None,
    }
}

/// Where a file already installed would live — the skip check before downloading.
fn existing_destination(item: &CopyItem, file: &CopyFile, roots: &Roots) -> Option<PathBuf> {
    match item.root.as_str() {
        "hf" => {
            // Only a hash-named blob can be checked before downloading; the hash of
            // anything else is not known until it arrives.
            let sha = file.sha256.as_deref()?;
            let hub = roots.hf.as_deref()?;
            Some(
                hub.join(format!("models--{}", item.item.replace('/', "--")))
                    .join("blobs")
                    .join(sha),
            )
        }
        "models" => roots
            .models
            .as_deref()
            .map(|dir| dir.join(&item.item).join(&file.path)),
        "dir" => roots
            .extra
            .first()
            .map(|dir| dir.join(&item.item).join(&file.path)),
        _ => None,
    }
}

fn installed(destination: &Path, file: &CopyFile) -> bool {
    let Ok(metadata) = fs::metadata(destination) else {
        return false;
    };
    metadata.is_file() && (file.size == 0 || metadata.len() == file.size)
}

/// Move the received part into place: an HF file becomes a blob named by its hash
/// with a snapshot link, exactly the layout the engine already reads; the folder
/// kinds mirror the sender's layout.
fn place(
    item: &CopyItem,
    file: &CopyFile,
    hash: &str,
    part: &Path,
    roots: &Roots,
) -> std::result::Result<(), String> {
    match item.root.as_str() {
        "hf" => {
            let hub = roots
                .hf
                .as_deref()
                .ok_or("no Hugging Face cache folder on this node")?;
            let repo = hub.join(format!("models--{}", item.item.replace('/', "--")));
            let blob = repo.join("blobs").join(hash);
            fs::rename(part, &blob)
                .map_err(|error| format!("cannot place blob: {error}"))?;
            if let Some(link) = item
                .revision
                .as_deref()
                .map(|revision| repo.join("snapshots").join(revision).join(&file.path))
                .filter(|link| !link.exists())
            {
                if let Some(parent) = link.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| format!("cannot create snapshot folder: {error}"))?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(format!("../../blobs/{hash}"), &link)
                    .map_err(|error| format!("cannot link snapshot: {error}"))?;
                #[cfg(not(unix))]
                fs::copy(&blob, &link)
                    .map_err(|error| format!("cannot place snapshot copy: {error}"))?;
            }
            Ok(())
        }
        "models" | "dir" => {
            let base = if item.root == "models" {
                roots.models.as_deref()
            } else {
                roots.extra.first().map(|dir| dir.as_path())
            }
            .ok_or("this node has no folder of that kind")?;
            let destination = base.join(&item.item).join(&file.path);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create folder: {error}"))?;
            }
            fs::rename(part, &destination)
                .map_err(|error| format!("cannot place file: {error}"))?;
            Ok(())
        }
        _ => Err("unknown root kind".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_complete_with_a_language_model_the_dit_and_the_decoder() {
        let root = std::env::temp_dir().join(format!("acemusic-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = |name: &str| {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("config.json"), "{}").unwrap();
        };
        assert!(!inspect(&root, None).exists);
        install("lm-int8");
        install("dit");
        let partial = inspect(&root, Some(Precision::Int8));
        assert!(partial.exists && !partial.complete && !partial.decoder);
        assert_eq!(partial.precisions, vec![Precision::Int8]);
        install("decoder");
        let complete = inspect(&root, Some(Precision::Bf16));
        assert!(complete.complete);
        // BF16 was wanted and only INT8 is installed: the substitution is reported.
        assert_eq!(complete.loads, Some(Precision::Int8));
        assert!(complete.note.unwrap().contains("loading int8 instead"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("acemusic-catalog-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_hf_root_lists_repository_revisions_with_their_free_hashes() {
        let root = temp_root("hf");
        let repo = root.join("models--m-a-p--SheetSage2");
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::create_dir_all(repo.join("blobs")).unwrap();
        fs::create_dir_all(repo.join("snapshots").join("rev1")).unwrap();
        let hash = "a".repeat(64);
        fs::write(repo.join("blobs").join(&hash), b"hello").unwrap();
        std::os::unix::fs::symlink(
            repo.join("blobs").join(&hash),
            repo.join("snapshots").join("rev1").join("model.safetensors"),
        )
        .unwrap();
        fs::write(repo.join("snapshots").join("rev1").join("notes.txt"), b"hi").unwrap();
        // A stub repository (refs only, no snapshots) is not installed and is skipped.
        fs::create_dir_all(root.join("models--x--stub").join("refs")).unwrap();

        let listed = catalog(&Roots {
            hf: Some(root.clone()),
            models: None,
            extra: vec![],
        });
        let roots = listed["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["kind"], "hf");
        let items = roots[0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "m-a-p/SheetSage2");
        assert_eq!(items[0]["revision"], "rev1");
        let files = items[0]["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "model.safetensors");
        assert_eq!(files[0]["size"], 5);
        assert_eq!(files[0]["sha256"], hash);
        assert_eq!(files[1]["path"], "notes.txt");
        assert!(files[1].get("sha256").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_models_folder_lists_its_components() {
        let root = temp_root("models");
        fs::create_dir_all(root.join("lm")).unwrap();
        fs::write(root.join("lm").join("config.json"), "{}").unwrap();
        fs::write(root.join("dit.bin"), b"12345").unwrap();

        let listed = catalog(&Roots {
            hf: None,
            models: Some(root.clone()),
            extra: vec![],
        });
        assert_eq!(listed["roots"][0]["kind"], "models");
        let items = listed["roots"][0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        // Sorted by name: the loose file before the component folder.
        assert_eq!(items[0]["name"], "dit.bin");
        assert_eq!(items[0]["files"][0]["path"], "dit.bin");
        assert_eq!(items[1]["name"], "lm");
        assert_eq!(items[1]["files"][0]["path"], "config.json");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extra_folders_are_listed_and_absent_roots_are_omitted() {
        let root = temp_root("extra");
        fs::create_dir_all(root.join("SheetSage2")).unwrap();
        fs::write(root.join("SheetSage2").join("model.bin"), b"abc").unwrap();

        let listed = catalog(&Roots {
            hf: None,
            models: Some(temp_root("absent")),
            extra: vec![root.clone()],
        });
        let roots = listed["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["kind"], "dir");
        assert_eq!(roots[0]["items"][0]["name"], "SheetSage2");
        assert_eq!(listed["bytes"], 3);

        let empty = catalog(&Roots {
            hf: None,
            models: None,
            extra: vec![],
        });
        assert_eq!(empty["roots"].as_array().unwrap().len(), 0);
        assert_eq!(empty["bytes"], 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// A pair of fake nodes: a hub cache with one real repository (blob, snapshot
    /// link, nested plain file), a models folder and an extra tool folder.
    fn fake_nodes(name: &str) -> (Roots, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("acemusic-transfer-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let hub = root.join("hub");
        let models = root.join("models");
        let extra = root.join("sheetsage2");
        let repo = hub.join("models--m-a-p--SheetSage2");
        fs::create_dir_all(repo.join("blobs")).unwrap();
        fs::create_dir_all(repo.join("snapshots/rev1/sub")).unwrap();
        fs::write(repo.join("blobs").join("a".repeat(64)), b"weights").unwrap();
        fs::write(repo.join("snapshots/rev1/sub/nested.txt"), b"n").unwrap();
        fs::create_dir_all(models.join("lm")).unwrap();
        fs::write(models.join("lm/config.json"), "{}").unwrap();
        fs::create_dir_all(extra.join("SheetSage2")).unwrap();
        fs::write(extra.join("SheetSage2/model.bin"), b"m").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            repo.join("blobs").join("a".repeat(64)),
            repo.join("snapshots/rev1/model.safetensors"),
        )
        .unwrap();
        // The temp folder sits behind the /var -> /private/var symlink on macOS; the
        // resolver canonicalizes, so roots and assertions share canonical paths.
        let root = root.canonicalize().unwrap_or(root);
        let roots = Roots {
            hf: Some(root.join("hub")),
            models: Some(root.join("models")),
            extra: vec![root.join("sheetsage2")],
        };
        (roots, root)
    }

    #[test]
    fn the_served_path_resolves_inside_its_root() {
        let (roots, root) = fake_nodes("served");
        let resolved = resolve_served("models", "lm", None, "config.json", &roots).unwrap();
        assert!(resolved.starts_with(root.join("models")));
        let nested =
            resolve_served("hf", "m-a-p/SheetSage2", Some("rev1"), "sub/nested.txt", &roots)
                .unwrap();
        assert!(nested.starts_with(root.join("hub")));
        let dir = resolve_served("dir", "SheetSage2", None, "model.bin", &roots).unwrap();
        assert!(dir.starts_with(root.join("sheetsage2")));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_link_serves_its_blob_inside_the_hub() {
        let (roots, root) = fake_nodes("link");
        let resolved =
            resolve_served("hf", "m-a-p/SheetSage2", Some("rev1"), "model.safetensors", &roots)
                .unwrap();
        assert!(resolved.starts_with(root.join("hub")));
        assert_eq!(fs::read(&resolved).unwrap(), b"weights");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn every_escape_route_is_refused() {
        let (roots, root) = fake_nodes("escapes");
        assert!(resolve_served("models", "lm", None, "../hub", &roots).is_none());
        assert!(resolve_served("models", "../lm", None, "config.json", &roots).is_none());
        assert!(resolve_served("models", "lm", None, "/etc/passwd", &roots).is_none());
        assert!(resolve_served("models", "lm", None, "a/../../b", &roots).is_none());
        assert!(resolve_served("hf", "m-a-p/SheetSage2", Some("../.."), "x", &roots).is_none());
        assert!(resolve_served("hf", "onewhere", Some("rev1"), "x", &roots).is_none());
        assert!(resolve_served("hf", "a/b/c", Some("rev1"), "x", &roots).is_none());
        assert!(resolve_served("nope", "lm", None, "config.json", &roots).is_none());
        assert!(resolve_served("models", "lm", None, "missing.json", &roots).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unsafe_shapes_never_pass_the_guard() {
        assert!(safe_relative("lm", false));
        assert!(safe_relative("sub/nested.txt", true));
        assert!(!safe_relative("sub/nested.txt", false));
        assert!(!safe_relative("../x", true));
        assert!(!safe_relative("a/../../b", true));
        assert!(!safe_relative("/abs", true));
        assert!(!safe_relative("a\\b", true));
        assert!(!safe_relative("", true));
        assert!(!safe_segment(".."));
        assert!(!safe_segment(""));
        assert!(item_safe("hf", "org/repo"));
        assert!(!item_safe("hf", "onewhere"));
        assert!(!item_safe("hf", "a/b/c"));
        assert!(!item_safe("models", "a/b"));
        assert!(item_safe("models", "lm"));
    }

    #[test]
    fn staging_and_skip_check_mirror_the_sender_layout() {
        let (roots, root) = fake_nodes("layout");
        let mk_item = |root_kind: &str, name: &str| CopyItem {
            root: root_kind.into(),
            item: name.into(),
            revision: Some("rev1".into()),
            files: vec![],
        };
        let blob = root.join("hub/models--m-a-p--SheetSage2/blobs").join("a".repeat(64));
        let hf = mk_item("hf", "m-a-p/SheetSage2");
        assert_eq!(stage_directory(&hf, &roots).unwrap(), blob.parent().unwrap());
        let with_sha = CopyFile {
            path: "model.safetensors".into(),
            size: 7,
            sha256: Some("a".repeat(64)),
        };
        assert_eq!(existing_destination(&hf, &with_sha, &roots).unwrap(), blob);
        assert!(installed(&blob, &with_sha));
        let wrong_size = CopyFile { size: 8, ..with_sha.clone() };
        assert!(!installed(&blob, &wrong_size));
        let plain = CopyFile {
            path: "model.bin".into(),
            size: 1,
            sha256: None,
        };
        let dir_item = mk_item("dir", "SheetSage2");
        assert_eq!(
            stage_directory(&dir_item, &roots).unwrap(),
            root.join("sheetsage2/SheetSage2")
        );
        assert_eq!(
            existing_destination(&dir_item, &plain, &roots).unwrap(),
            root.join("sheetsage2/SheetSage2/model.bin")
        );
        let models_item = mk_item("models", "lm");
        assert_eq!(stage_directory(&models_item, &roots).unwrap(), root.join("models/lm"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_copy_is_refused_before_it_moves_when_the_destination_is_not_sane() {
        let request = |kind: &str| CopyRequest {
            source: "http://x".into(),
            token: String::new(),
            items: vec![CopyItem {
                root: kind.into(),
                item: "lm".into(),
                revision: None,
                files: vec![CopyFile {
                    path: "config.json".into(),
                    size: 1,
                    sha256: None,
                }],
            }],
        };
        // A relative destination is refused outright — never again resolved against
        // the working directory.
        let relative = Roots {
            hf: None,
            models: Some(PathBuf::from("decoder")),
            extra: vec![],
        };
        let error = prepare_roots(&request("models"), &relative).unwrap_err();
        assert!(error.contains("absolute"), "{error}");
        // A root kind this node has no folder for is refused with the kind named.
        let empty = Roots {
            hf: None,
            models: Some(PathBuf::from("/tmp/whatever")),
            extra: vec![],
        };
        let error = prepare_roots(&request("hf"), &empty).unwrap_err();
        assert!(error.contains("hf"), "{error}");
        // A writable absolute destination passes, and the probe leaves nothing.
        let dir = std::env::temp_dir().join(format!("acemusic-prepare-{}", std::process::id()));
        let writable = Roots {
            hf: None,
            models: Some(dir.clone()),
            extra: vec![],
        };
        prepare_roots(&request("models"), &writable).unwrap();
        assert!(!dir.join(".ace-music-write-test").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_mlx_language_model_completes_a_folder() {
        let root = std::env::temp_dir().join(format!("acemusic-models-mlx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for name in ["lm-mlx-4bit", "dit", "decoder"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("config.json"), "{}").unwrap();
        }
        let found = inspect(&root, None);
        assert!(found.complete && found.precisions.is_empty());
        assert_eq!(found.mlx, vec![Precision::Int4]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
