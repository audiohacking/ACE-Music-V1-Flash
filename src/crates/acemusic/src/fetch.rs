//! Download the model files a launch configuration needs, from Hugging Face or ModelScope,
//! without Python: the command line and the desktop launcher fetch them before the
//! environment exists. A file is written beside its final name and renamed once its size
//! and SHA-256 match, so an interrupted download resumes and a folder never holds a
//! half-written model under its real name.
use crate::plan::{Precision, Runtime};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    HuggingFace,
    ModelScope,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::HuggingFace => "huggingface",
            Source::ModelScope => "modelscope",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Source::HuggingFace, Source::ModelScope]
            .into_iter()
            .find(|source| source.name() == text)
    }

    /// The models' repository on this hub: the organization is named differently on each.
    /// ACEMUSIC_MODEL_REPOSITORY names another.
    pub fn repository(self) -> &'static str {
        match self {
            Source::HuggingFace => "ACE-Music/ACE-Music-V1-Flash",
            Source::ModelScope => "ACEMusic/ACE-Music-V1-Flash",
        }
    }

    /// The variable a token for this hub is read from.
    pub fn token_variable(self) -> &'static str {
        match self {
            Source::HuggingFace => "HF_TOKEN",
            Source::ModelScope => "MODELSCOPE_API_TOKEN",
        }
    }
}

fn home() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Where models are downloaded when no folder was chosen or saved.
pub fn default_directory() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("acemusic")
        .join("models")
}

/// One hub, one repository and the token to read it with.
#[derive(Clone, Debug)]
pub struct Hub {
    pub source: Source,
    pub endpoint: String,
    pub repository: String,
    pub token: Option<String>,
}

impl Hub {
    /// The hub as the user's environment describes it: HF_ENDPOINT or MODELSCOPE_DOMAIN for
    /// a mirror, and a token from the hub's variable or, for Hugging Face, the file its
    /// own tools save after a login. `token` replaces what the environment gives.
    pub fn new(source: Source, token: Option<String>) -> Self {
        let variable = |name: &str| env::var(name).ok().filter(|value| !value.trim().is_empty());
        let endpoint = match source {
            Source::HuggingFace => {
                variable("HF_ENDPOINT").unwrap_or_else(|| "https://huggingface.co".into())
            }
            Source::ModelScope => variable("MODELSCOPE_DOMAIN")
                .map(|domain| format!("https://{domain}"))
                .unwrap_or_else(|| "https://modelscope.cn".into()),
        };
        let saved = || {
            if source != Source::HuggingFace {
                return None;
            }
            let file = variable("HF_TOKEN_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    variable("HF_HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| home().join(".cache/huggingface"))
                        .join("token")
                });
            fs::read_to_string(file).ok()
        };
        let token = token
            .or_else(|| variable(source.token_variable()))
            .or_else(saved)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        Hub {
            source,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            repository: variable("ACEMUSIC_MODEL_REPOSITORY")
                .unwrap_or_else(|| source.repository().into()),
            token,
        }
    }

    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .proxy(proxy())
            .build()
            .into()
    }

    fn get(&self, url: &str, from: u64) -> Result<ureq::http::Response<ureq::Body>> {
        let mut request = self.agent().get(url);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        if from > 0 {
            request = request.header("Range", format!("bytes={from}-"));
        }
        let response = request.call().map_err(|error| Unreachable {
            endpoint: self.endpoint.clone(),
            reason: error.to_string(),
        })?;
        match response.status().as_u16() {
            200 | 206 => Ok(response),
            status @ (401 | 403 | 404) => Err(Refused {
                endpoint: self.endpoint.clone(),
                repository: self.repository.clone(),
                status,
                token: self.token.is_some(),
            }
            .into()),
            status => bail!("{} answered HTTP {status}", self.endpoint),
        }
    }

    /// Whether the hub answers at all, asked briefly: for choosing between the two.
    pub fn reachable(&self) -> bool {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .proxy(proxy())
            .build()
            .into();
        agent.head(&self.endpoint).call().is_ok()
    }

    /// Every file of the repository, with its size and, where the hub gives one, SHA-256.
    pub fn list(&self) -> Result<Vec<RemoteFile>> {
        let url = match self.source {
            Source::HuggingFace => format!(
                "{}/api/models/{}/tree/main?recursive=true",
                self.endpoint, self.repository
            ),
            Source::ModelScope => format!(
                "{}/api/v1/models/{}/repo/files?Revision=master&Recursive=true",
                self.endpoint, self.repository
            ),
        };
        let listing: Value = self
            .get(&url, 0)?
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_json()
            .context("The hub's file list could not be read")?;
        let files = match self.source {
            Source::HuggingFace => parse_hugging_face(&listing),
            Source::ModelScope => parse_model_scope(&listing),
        };
        if files.is_empty() {
            bail!("{} lists no files for {}", self.endpoint, self.repository);
        }
        Ok(files)
    }

    fn url(&self, path: &str) -> String {
        let encoded = |text: &str| {
            percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC)
                .to_string()
        };
        match self.source {
            Source::HuggingFace => format!(
                "{}/{}/resolve/main/{}",
                self.endpoint,
                self.repository,
                path.split('/').map(encoded).collect::<Vec<_>>().join("/")
            ),
            Source::ModelScope => format!(
                "{}/api/v1/models/{}/repo?Revision=master&FilePath={}",
                self.endpoint,
                self.repository,
                encoded(path)
            ),
        }
    }
}

/// The hub answered that this repository may not be read: it is private and the token is
/// missing or not allowed, or it does not exist there.
#[derive(Debug)]
pub struct Refused {
    pub endpoint: String,
    pub repository: String,
    pub status: u16,
    /// Whether a token was sent.
    pub token: bool,
}
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} did not give access to {} (HTTP {}). {}",
            self.endpoint,
            self.repository,
            self.status,
            if self.token {
                "The token may not be allowed to read this repository."
            } else {
                "The repository is private or does not exist there; a token is needed."
            }
        )
    }
}
impl std::error::Error for Refused {}

/// No answer from the hub: no connection, a proxy that is not used, a name that does not
/// resolve.
#[derive(Debug)]
pub struct Unreachable {
    pub endpoint: String,
    pub reason: String,
}
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Could not reach {}: {}", self.endpoint, self.reason)
    }
}
impl std::error::Error for Unreachable {}

/// "host:port" out of the Windows setting, which is that or "http=host:port;https=…".
/// Tested on every platform; used on Windows only.
#[cfg(any(windows, test))]
fn proxy_server(setting: &str) -> Option<String> {
    let entries: Vec<&str> = setting.split(';').map(str::trim).collect();
    let named = |scheme: &str| {
        entries
            .iter()
            .find_map(|entry| entry.strip_prefix(scheme)?.strip_prefix('='))
    };
    let server = named("https").or(named("http")).or(entries
        .first()
        .copied()
        .filter(|entry| !entry.contains('=')))?;
    let server = server.trim_start_matches("http://");
    (!server.is_empty()).then(|| format!("http://{server}"))
}

#[cfg(windows)]
fn system_proxy() -> Option<ureq::Proxy> {
    use std::os::windows::process::CommandExt;
    // The proxy set in Windows' settings: a program started from the desktop has no
    // HTTPS_PROXY, and the browser the user downloads with follows this one.
    let output = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ])
        .creation_flags(0x0800_0000) // no console window
        .output()
        .ok()?;
    let listing = String::from_utf8_lossy(&output.stdout);
    let value = |name: &str| {
        listing.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next()? == name).then(|| fields.nth(1).map(str::to_string))?
        })
    };
    if value("ProxyEnable")?
        .trim_start_matches("0x")
        .parse::<u32>()
        .ok()?
        == 0
    {
        return None;
    }
    ureq::Proxy::new(&proxy_server(&value("ProxyServer")?)?).ok()
}

#[cfg(not(windows))]
fn system_proxy() -> Option<ureq::Proxy> {
    None
}

/// The proxy to download through: the usual variables, else the system's setting.
fn proxy() -> Option<ureq::Proxy> {
    static FOUND: std::sync::OnceLock<Option<ureq::Proxy>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| ureq::Proxy::try_from_env().or_else(system_proxy))
        .clone()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemoteFile {
    /// Relative to the repository and to the models folder, with forward slashes.
    pub path: String,
    pub size: u64,
    pub sha256: Option<String>,
    /// Hugging Face identifies small (non-LFS) files by their Git blob hash.
    pub git_oid: Option<String>,
}

fn parse_hugging_face(listing: &Value) -> Vec<RemoteFile> {
    listing
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "file")
        .filter_map(|entry| {
            Some(RemoteFile {
                path: entry["path"].as_str()?.to_string(),
                size: entry["lfs"]["size"].as_u64().or(entry["size"].as_u64())?,
                git_oid: entry["oid"]
                    .as_str()
                    .filter(|oid| oid.len() == 40)
                    .map(str::to_owned),
                sha256: entry["lfs"]["oid"].as_str().map(str::to_string),
            })
        })
        .collect()
}

fn parse_model_scope(listing: &Value) -> Vec<RemoteFile> {
    listing["Data"]["Files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["Type"] == "blob")
        .filter_map(|entry| {
            Some(RemoteFile {
                path: entry["Path"].as_str()?.to_string(),
                size: entry["Size"].as_u64()?,
                git_oid: None,
                sha256: entry["Sha256"]
                    .as_str()
                    .filter(|text| text.len() == 64)
                    .map(str::to_string),
            })
        })
        .collect()
}

/// The language models MLX quantized ahead of time, one per width (`src/tools/quantize_lm_mlx.py`).
pub const MLX_FOLDERS: [&str; 2] = ["lm-mlx-4bit", "lm-mlx-8bit"];

/// The folder MLX quantized ahead of time for this precision, if it has one: 4 and 8 bits.
/// At any other precision MLX loads the BF16 `lm`.
pub fn mlx_folder(precision: Precision) -> Option<&'static str> {
    match precision {
        Precision::Int4 => Some(MLX_FOLDERS[0]),
        Precision::Int8 => Some(MLX_FOLDERS[1]),
        _ => None,
    }
}

/// The language model MLX loads at this precision from `root`, as the executor chooses it:
/// the folder quantized ahead of time when it is installed, otherwise `lm`.
pub fn mlx_target(root: &Path, precision: Precision) -> PathBuf {
    mlx_folder(precision)
        .map(|name| root.join(name))
        .filter(|folder| folder.join("config.json").is_file())
        .unwrap_or_else(|| root.join("lm"))
}

/// The runtime whose folders a download fetches on this system.
///
/// An AMD GPU on Linux samples the language model in vLLM, which reads a checkpoint
/// quantized beforehand (`lm-int4`, `lm-int8`) exactly as it does on an NVIDIA GPU. Without
/// this, `acemusic download --precision int4` fetched the bfloat16 `lm` there and the
/// 4-bit benchmark still had nothing to load. On Windows the captured-graph runtime packs
/// the released `lm` as it loads, so that folder is the right one at every precision.
pub fn folder_runtime(runtime: Runtime, os: &str) -> Runtime {
    if runtime == Runtime::Rocm && crate::plan::rocm_language_model(os) == "vllm" {
        Runtime::Vllm
    } else {
        runtime
    }
}

/// Whether the hub holds a folder of that name.
pub fn published(remote: &[RemoteFile], folder: &str) -> bool {
    remote.iter().any(|file| {
        file.path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// The draft model that goes with a language-model folder. With vLLM the FP8 and MXFP8
/// language models have drafters quantized the same way (`drafter-fp8`, `drafter-mxfp8`);
/// every other one, and MLX, which quantizes as it loads, uses the BF16 `drafter`. The BF16
/// one stands in when the matching one is not `available` (published, or installed).
pub fn drafter_folder(
    runtime: Runtime,
    lm: &str,
    available: impl Fn(&str) -> bool,
) -> &'static str {
    let matching = match (runtime, lm) {
        (Runtime::Vllm, "lm-fp8") => "drafter-fp8",
        (Runtime::Vllm, "lm-mxfp8") => "drafter-mxfp8",
        _ => "drafter",
    };
    if available(matching) {
        matching
    } else {
        "drafter"
    }
}

/// The repository folders a configuration loads, given what the repository holds: the
/// language model at the wanted precision or the nearest published one, the DiT and the
/// audio decoder; on Apple silicon the language model MLX quantized ahead of time for the
/// precision (`lm` at 16 bits, or when it is not published) and the draft model MLX
/// decodes with.
pub fn folders(runtime: Runtime, precision: Precision, remote: &[RemoteFile]) -> Vec<&'static str> {
    let published = |folder: &str| published(remote, folder);
    match runtime {
        Runtime::Mlx => {
            // 1.1 GB at 4 bits and 2.1 GB at 8 bits, against 3.9 GB for `lm`.
            let lm = mlx_folder(precision)
                .filter(|folder| published(folder))
                .unwrap_or("lm");
            vec![lm, "drafter", "dit", "decoder"]
        }
        // The captured-graph runtime packs the released checkpoint as it loads. Linux, where
        // vLLM samples instead, arrives here as `Runtime::Vllm` (`folder_runtime`).
        Runtime::Rocm => vec!["lm", "dit", "decoder"],
        Runtime::Vllm => {
            let lm = std::iter::once(precision)
                .chain(precision.substitutes().iter().copied())
                .map(Precision::directory)
                .find(|folder| published(folder))
                .unwrap_or("lm");
            vec![lm, "dit", "decoder"]
        }
    }
}

/// Keep already-installed precision variants and draft models on the same release.
/// A new installation still downloads only the hardware-recommended folders.
pub fn include_installed(folders: &mut Vec<&'static str>, remote: &[RemoteFile], root: &Path) {
    let names = Precision::ALL
        .into_iter()
        .map(|precision| precision.directory())
        .chain(MLX_FOLDERS)
        .chain(["drafter", "drafter-fp8", "drafter-mxfp8"]);
    for name in names {
        if !folders.contains(&name)
            && root.join(name).join("model.safetensors").is_file()
            && published(remote, name)
        {
            folders.push(name);
        }
    }
}

/// The files of the chosen folders.
pub fn select(remote: &[RemoteFile], folders: &[&str]) -> Vec<RemoteFile> {
    remote
        .iter()
        .filter(|file| {
            folders.iter().any(|folder| {
                file.path
                    .strip_prefix(folder)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .cloned()
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Progress {
    /// The file being fetched or checked.
    pub file: String,
    pub checking: bool,
    pub files_done: usize,
    pub files: usize,
    pub bytes_done: u64,
    pub bytes: u64,
    /// Attempts in a row that brought nothing: the connection is being tried again.
    pub retries: u32,
}

fn local(root: &Path, file: &RemoteFile) -> Result<PathBuf> {
    // A listing is data from the network: it never names a place outside the folder.
    if file
        .path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':']))
    {
        bail!("The hub lists a file with an unusable name: {}", file.path);
    }
    Ok(file
        .path
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part)))
}

fn partial(target: &Path, file: &RemoteFile) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    // A resumed download must belong to the same hub object even if its size is unchanged.
    if let Some(digest) = file.sha256.as_ref().or(file.git_oid.as_ref())
        && matches!(digest.len(), 40 | 64)
        && digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        name.push(".");
        name.push(digest);
    }
    name.push(".part");
    target.with_file_name(name)
}

/// Bytes of `files` that `root` does not hold yet, counting what interrupted downloads
/// left behind as held.
pub fn remaining(root: &Path, files: &[RemoteFile]) -> u64 {
    files
        .iter()
        .map(|file| {
            let Ok(target) = local(root, file) else {
                return file.size;
            };
            let length = |path: &Path| fs::metadata(path).map(|data| data.len()).ok();
            if file.estimated_match(&target).unwrap_or(false) {
                0
            } else {
                file.size
                    .saturating_sub(length(&partial(&target, file)).unwrap_or(0))
            }
        })
        .sum()
}

#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The download was stopped; what arrived is kept and will be continued"
        )
    }
}
impl std::error::Error for Cancelled {}

/// Hash an LFS object directly or a small Git blob with its object header.
fn file_digest<D: Digest>(path: &Path, cancel: &AtomicBool, mut hasher: D) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Reuse a content check while the file and the expected hub object stay unchanged.
#[derive(PartialEq)]
struct CheckedObject {
    modified: SystemTime,
    size: u64,
    expected: String,
}

impl RemoteFile {
    fn matches(&self, path: &Path, cancel: &AtomicBool) -> Result<bool> {
        let Ok(metadata) = fs::metadata(path) else {
            return Ok(false);
        };
        if metadata.len() != self.size {
            return Ok(false);
        }
        let Some(expected) = self.sha256.as_ref().or(self.git_oid.as_ref()) else {
            return Ok(true);
        };
        let actual = if self.sha256.is_some() {
            file_digest(path, cancel, Sha256::new())?
        } else {
            let mut hash = sha1::Sha1::new();
            hash.update(format!("blob {}\0", self.size));
            file_digest(path, cancel, hash)?
        };
        Ok(actual == *expected)
    }

    /// The UI polls remaining bytes. Cache only this estimate; installing files
    /// always checks their contents, even on filesystems with coarse timestamps.
    fn estimated_match(&self, path: &Path) -> Result<bool> {
        let Ok(metadata) = fs::metadata(path) else {
            return Ok(false);
        };
        if metadata.len() != self.size {
            return Ok(false);
        }
        let Some(expected) = self.sha256.as_ref().or(self.git_oid.as_ref()) else {
            return Ok(true);
        };
        let key = metadata.modified().ok().map(|modified| CheckedObject {
            modified,
            size: self.size,
            expected: expected.clone(),
        });
        static CHECKS: OnceLock<Mutex<HashMap<PathBuf, (CheckedObject, bool)>>> = OnceLock::new();
        let checks = CHECKS.get_or_init(Mutex::default);
        if let Some(ref key) = key
            && let Some((last, result)) = checks.lock().unwrap().get(path)
            && last == key
        {
            return Ok(*result);
        }
        let result = self.matches(path, &AtomicBool::new(false))?;
        if let Some(key) = key {
            checks
                .lock()
                .unwrap()
                .insert(path.to_owned(), (key, result));
        }
        Ok(result)
    }
}

/// An inference service can share a model folder with other readers. The
/// installer takes its write lease only after all replacements are verified.
pub fn model_read_lease(root: &Path) -> Result<Option<fs::File>> {
    let lock_path = root.join(".acemusic-models.lock");
    let file = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err)
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || err.kind() == std::io::ErrorKind::ReadOnlyFilesystem =>
        {
            // A read-only release may have been installed with no lock file.
            match fs::File::open(&lock_path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    };
    fs2::FileExt::try_lock_shared(&file).context("The model downloader is activating an update")?;
    Ok(Some(file))
}

/// How long a connection may bring nothing before it is given up and opened again.
const STALL: Duration = Duration::from_secs(45);

/// One attempt at one file: continue the partial file, or start it. The body is read on
/// a thread of its own, so a connection that stops sending is noticed and left behind
/// instead of being waited on.
fn attempt(
    hub: &Hub,
    file: &RemoteFile,
    part: &Path,
    stall: Duration,
    cancel: &AtomicBool,
    arrived: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut held = fs::metadata(part).map(|data| data.len()).unwrap_or(0);
    if held > file.size {
        held = 0;
    }
    if held < file.size {
        let response = hub.get(&hub.url(&file.path), held)?;
        // A server that ignores the range sends the whole file again.
        if response.status().as_u16() == 200 {
            held = 0;
        }
        let mut output = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(part)?;
        output.set_len(held)?;
        std::io::Seek::seek(&mut output, std::io::SeekFrom::End(0))?;
        arrived(held);
        let (sender, receiver) = std::sync::mpsc::sync_channel::<std::io::Result<Vec<u8>>>(4);
        std::thread::spawn(move || {
            let mut reader = response.into_body().into_reader();
            loop {
                let mut buffer = vec![0u8; 1 << 20];
                let piece = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        buffer.truncate(read);
                        Ok(buffer)
                    }
                    Err(error) => Err(error),
                };
                let failed = piece.is_err();
                // The receiver is gone once this connection was given up.
                if sender.send(piece).is_err() || failed {
                    break;
                }
            }
        });
        let mut quiet = std::time::Instant::now();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            match receiver.recv_timeout(Duration::from_millis(250)) {
                Ok(piece) => {
                    let piece = piece?;
                    output.write_all(&piece)?;
                    held += piece.len() as u64;
                    arrived(held);
                    quiet = std::time::Instant::now();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if quiet.elapsed() > stall {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("no data arrived for {} s", stall.as_secs()),
                        )
                        .into());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        output.flush()?;
        // A connection closed early is a dropped one: what arrived is continued.
        if held < file.size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{} stopped at {held} of {} bytes", file.path, file.size),
            )
            .into());
        }
    }
    if held != file.size {
        bail!("{} arrived with {held} of {} bytes", file.path, file.size);
    }
    Ok(())
}

/// Fetch `files` into `root`. Files matching the published size and digest are kept as they
/// are. `progress` is called as bytes arrive; `cancel` stops between two reads and keeps
/// what arrived.
pub fn download(
    hub: &Hub,
    files: &[RemoteFile],
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Result<()> {
    download_patiently(hub, files, root, STALL, cancel, progress)
}

fn download_patiently(
    hub: &Hub,
    files: &[RemoteFile],
    root: &Path,
    stall: Duration,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Result<()> {
    fs::create_dir_all(root)
        .with_context(|| format!("Cannot create the models folder {}", root.display()))?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".acemusic-download.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("Another model download is using this folder")?;
    let mut staged = Vec::new();
    let mut required = Vec::with_capacity(files.len());
    let mut needed = 0u64;
    for file in files {
        let target = local(root, file)?;
        let changed = !file.matches(&target, cancel)?;
        if changed {
            let held = fs::metadata(partial(&target, file)).map_or(0, |meta| meta.len());
            needed += file.size.saturating_sub(held);
        }
        required.push(changed);
    }
    if let Ok(free) = fs2::available_space(root)
        && free < needed
    {
        bail!(
            "{} has {:.1} GiB free and the models need {:.1} GiB more",
            root.display(),
            free as f64 / (1u64 << 30) as f64,
            needed as f64 / (1u64 << 30) as f64
        );
    }
    let mut state = Progress {
        files: files.len(),
        bytes: files.iter().map(|file| file.size).sum(),
        ..Progress::default()
    };
    for (file, changed) in files.iter().zip(required) {
        let target = local(root, file)?;
        let before = state.bytes_done;
        state.file = file.path.clone();
        state.checking = false;
        progress(&state);
        if changed {
            fs::create_dir_all(target.parent().expect("a file has a folder"))?;
            let part = partial(&target, file);
            loop {
                let held = |path: &Path| fs::metadata(path).map(|data| data.len()).unwrap_or(0);
                let had = held(&part);
                let result = attempt(hub, file, &part, stall, cancel, &mut |held| {
                    state.bytes_done = before + held;
                    progress(&state);
                });
                // A dropped, stalled or refused connection is opened again and continues
                // from what arrived; a refusal to read the repository is final.
                let again = match &result {
                    Ok(()) => break,
                    Err(error) => error.is::<std::io::Error>() || error.is::<Unreachable>(),
                };
                // Only attempts that brought nothing count against the download.
                state.retries = if held(&part) > had {
                    1
                } else {
                    state.retries + 1
                };
                if !again || state.retries > 4 {
                    return result;
                }
                progress(&state);
                for _ in 0..(8 * state.retries) {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Cancelled.into());
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            state.retries = 0;
            state.checking = true;
            progress(&state);
            if !file.matches(&part, cancel)? {
                fs::remove_file(&part)?;
                bail!(
                    "{} did not match its checksum and was removed; download it again",
                    file.path
                );
            }
            staged.push((part, target));
        }
        state.files_done += 1;
        state.bytes_done = before + file.size;
        state.checking = false;
        progress(&state);
    }
    // Keep the working set usable throughout network errors and cancellation.
    // Rename on the same filesystem only after every replacement has verified.
    if staged.is_empty() {
        return Ok(());
    }
    let activation = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".acemusic-models.lock"))?;
    fs2::FileExt::try_lock_exclusive(&activation).context(
        "The verified model update is ready. Stop the running service and repeat the download to activate it"
    )?;
    for (part, target) in staged {
        fs::rename(part, target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn file(path: &str, size: u64) -> RemoteFile {
        RemoteFile {
            path: path.into(),
            size,
            git_oid: None,
            sha256: None,
        }
    }

    #[test]
    fn same_length_git_blobs_require_the_published_contents() {
        let root = folder("git-blob");
        fs::create_dir_all(&root).unwrap();
        let target = root.join("config.json");
        let mut expected = file("config.json", 3);
        // Git's object id for the three bytes "abc" includes the "blob 3" header.
        expected.git_oid = Some("f2ba8f84ab5c1bce84a7b441cb1959cfc7093b7f".into());
        fs::write(&target, b"old").unwrap();
        assert!(!expected.matches(&target, &AtomicBool::new(false)).unwrap());
        let stamp = fs::metadata(&target).unwrap().modified().unwrap();
        assert!(!expected.estimated_match(&target).unwrap());
        fs::write(&target, b"abc").unwrap();
        // Replicate an equal-length replacement with the same modification time.
        fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert!(expected.matches(&target, &AtomicBool::new(false)).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn both_hubs_listings_become_files() {
        let hugging_face = json!([
            {"type": "directory", "path": "lm", "size": 0},
            {"type": "file", "path": "lm/config.json", "size": 12, "oid": "abc"},
            {"type": "file", "path": "lm/model.safetensors", "size": 135,
             "lfs": {"oid": "f".repeat(64), "size": 4096}},
        ]);
        assert_eq!(
            parse_hugging_face(&hugging_face),
            vec![
                file("lm/config.json", 12),
                RemoteFile {
                    path: "lm/model.safetensors".into(),
                    size: 4096,
                    git_oid: None,
                    sha256: Some("f".repeat(64))
                },
            ]
        );
        let model_scope = json!({"Code": 200, "Data": {"Files": [
            {"Type": "tree", "Path": "dit", "Size": 0},
            {"Type": "blob", "Path": "dit/config.json", "Size": 7, "Sha256": "a".repeat(64)},
        ]}});
        assert_eq!(
            parse_model_scope(&model_scope),
            vec![RemoteFile {
                path: "dit/config.json".into(),
                size: 7,
                git_oid: None,
                sha256: Some("a".repeat(64))
            }]
        );
    }

    #[test]
    fn each_language_model_gets_the_drafter_quantized_like_it() {
        let all = |_: &str| true;
        for (lm, drafter) in [
            ("lm", "drafter"),
            ("lm-int8", "drafter"),
            ("lm-int4", "drafter"),
            ("lm-fp8", "drafter-fp8"),
            ("lm-mxfp8", "drafter-mxfp8"),
        ] {
            assert_eq!(drafter_folder(Runtime::Vllm, lm, all), drafter, "{lm}");
        }
        // MLX quantizes the BF16 drafter as it loads it.
        assert_eq!(drafter_folder(Runtime::Mlx, "lm", all), "drafter");
        // The BF16 drafter stands in where the matching one is not published or installed.
        assert_eq!(
            drafter_folder(Runtime::Vllm, "lm-fp8", |folder| folder == "drafter"),
            "drafter"
        );
        let remote: Vec<RemoteFile> = ["drafter-fp8/config.json", "drafter/config.json"]
            .iter()
            .map(|path| file(path, 1))
            .collect();
        assert!(published(&remote, "drafter-fp8"));
        assert!(!published(&remote, "drafter-mxfp8"));
        // "drafter" is not taken for a prefix of "drafter-fp8".
        assert!(!published(&remote[..1], "drafter"));
    }

    #[test]
    fn the_folders_follow_the_configuration_and_what_is_published() {
        let remote: Vec<RemoteFile> = [
            "lm/config.json",
            "lm-int8/config.json",
            "lm-int4/config.json",
            "lm-mlx-4bit/config.json",
            "drafter/config.json",
            "drafter-music/config.json",
            "dit/config.json",
            "decoder/config.json",
            "README.md",
        ]
        .iter()
        .map(|path| file(path, 1))
        .collect();
        let chosen = |runtime, precision| folders(runtime, precision, &remote);
        assert_eq!(
            chosen(Runtime::Vllm, Precision::Int8),
            ["lm-int8", "dit", "decoder"]
        );
        assert_eq!(
            chosen(Runtime::Vllm, Precision::Bf16),
            ["lm", "dit", "decoder"]
        );
        // Not published: the nearest one that needs no more memory, as the service loads.
        assert_eq!(
            chosen(Runtime::Vllm, Precision::Mxfp8),
            ["lm-int4", "dit", "decoder"]
        );
        // Apple silicon: the folder MLX quantized ahead of time, else `lm`.
        assert_eq!(
            chosen(Runtime::Mlx, Precision::Int4),
            ["lm-mlx-4bit", "drafter", "dit", "decoder"]
        );
        assert_eq!(
            chosen(Runtime::Mlx, Precision::Int8),
            ["lm", "drafter", "dit", "decoder"]
        );
        assert_eq!(
            chosen(Runtime::Mlx, Precision::Bf16),
            ["lm", "drafter", "dit", "decoder"]
        );
        // An AMD GPU: vLLM's quantized folder on Linux, the released one on Windows.
        assert_eq!(
            folders(
                folder_runtime(Runtime::Rocm, "linux"),
                Precision::Int4,
                &remote
            ),
            ["lm-int4", "dit", "decoder"]
        );
        assert_eq!(
            folders(
                folder_runtime(Runtime::Rocm, "windows"),
                Precision::Int4,
                &remote
            ),
            ["lm", "dit", "decoder"]
        );
        let files = select(&remote, &["lm", "drafter"]);
        // "lm" takes neither lm-int8, lm-mlx-4bit nor the README, "drafter" not drafter-music.
        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            ["lm/config.json", "drafter/config.json"]
        );
    }

    #[test]
    fn a_listing_cannot_name_a_place_outside_the_folder() {
        let root = Path::new("models");
        for path in ["../x", "lm/../../x", "/etc/x", "lm//x", "C:/x", "lm\\..\\x"] {
            assert!(local(root, &file(path, 1)).is_err(), "{path}");
        }
        assert_eq!(
            local(root, &file("dit/tokenizer/vocab.json", 1)).unwrap(),
            root.join("dit").join("tokenizer").join("vocab.json")
        );
    }

    /// A hub of one file. It serves ranges, and cuts the first reply short when asked to,
    /// to stand in for a dropped connection.
    fn serve(content: Vec<u8>, cut_first: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        serve_with(content, cut_first, false)
    }

    fn serve_with(
        content: Vec<u8>,
        cut_first: bool,
        hang: bool,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let seen = ranges.clone();
        std::thread::spawn(move || {
            let mut first = cut_first;
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = value.trim().to_string();
                    }
                    line.clear();
                }
                seen.lock().unwrap().push(range.clone());
                let from: usize = range.trim_end_matches('-').parse().unwrap_or(0);
                let body = &content[from..];
                let status = if from > 0 {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let sent = if std::mem::take(&mut first) {
                    body.len() / 2
                } else {
                    body.len()
                };
                let _ = stream.write_all(&body[..sent]);
                // Kept open and silent: a connection that stops sending without closing.
                if hang && sent < body.len() {
                    held.push(stream);
                }
            }
        });
        (endpoint, ranges)
    }

    #[test]
    fn a_connection_that_stops_sending_is_left_and_continued() {
        let content: Vec<u8> = (0..200_000u32).map(|value| (value % 199) as u8).collect();
        let (endpoint, ranges) = serve_with(content.clone(), true, true);
        let root = folder("stall");
        let files = [RemoteFile {
            path: "dit/weights.safetensors".into(),
            size: content.len() as u64,
            git_oid: None,
            sha256: Some(checksum(&content)),
        }];
        let mut retried = 0;
        download_patiently(
            &hub(endpoint),
            &files,
            &root,
            Duration::from_millis(600),
            &AtomicBool::new(false),
            &mut |state| retried = retried.max(state.retries),
        )
        .unwrap();
        assert_eq!(
            fs::read(root.join("dit").join("weights.safetensors")).unwrap(),
            content
        );
        assert_eq!(retried, 1);
        assert_eq!(
            *ranges.lock().unwrap(),
            ["".to_string(), "100000-".to_string()]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_refusal_is_told_apart_from_no_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    line.clear();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized
Content-Length: 0
Connection: close

",
                );
            }
        });
        let refused = hub(endpoint).list().unwrap_err();
        let refused = refused.downcast_ref::<Refused>().expect("a refusal");
        assert_eq!((refused.status, refused.token), (401, false));
        // Nothing listens here.
        let silent = hub("http://127.0.0.1:9".into()).list().unwrap_err();
        assert!(silent.is::<Unreachable>());
    }

    #[test]
    fn the_windows_proxy_setting_is_read_in_both_its_forms() {
        assert_eq!(
            proxy_server("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            proxy_server("http=10.0.0.1:80;https=10.0.0.2:443;ftp=10.0.0.3:21").as_deref(),
            Some("http://10.0.0.2:443")
        );
        assert_eq!(
            proxy_server("http=10.0.0.1:80").as_deref(),
            Some("http://10.0.0.1:80")
        );
        assert_eq!(proxy_server("socks=10.0.0.1:1080"), None);
        assert_eq!(proxy_server(""), None);
    }

    #[test]
    fn each_hub_has_its_own_repository_name() {
        // ModelScope's organization is ACEMusic; Hugging Face's name answers 404 there.
        assert_eq!(
            Source::HuggingFace.repository(),
            "ACE-Music/ACE-Music-V1-Flash"
        );
        assert_eq!(
            Source::ModelScope.repository(),
            "ACEMusic/ACE-Music-V1-Flash"
        );
    }

    fn hub(endpoint: String) -> Hub {
        Hub {
            source: Source::HuggingFace,
            endpoint,
            repository: "owner/name".into(),
            token: None,
        }
    }

    fn folder(name: &str) -> PathBuf {
        let root = env::temp_dir().join(format!("acemusic-fetch-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn checksum(content: &[u8]) -> String {
        Sha256::digest(content)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn a_dropped_connection_continues_and_the_file_is_checked() {
        let content: Vec<u8> = (0..300_000u32).map(|value| (value % 251) as u8).collect();
        let (endpoint, ranges) = serve(content.clone(), true);
        let root = folder("resume");
        let files = [RemoteFile {
            path: "dit/weights.safetensors".into(),
            size: content.len() as u64,
            git_oid: None,
            sha256: Some(checksum(&content)),
        }];
        let target = root.join("dit/weights.safetensors");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, vec![0; content.len()]).unwrap();
        assert_eq!(remaining(&root, &files), content.len() as u64);
        let mut last = Progress::default();
        download(
            &hub(endpoint),
            &files,
            &root,
            &AtomicBool::new(false),
            &mut |state| last = state.clone(),
        )
        .unwrap();
        let target = root.join("dit").join("weights.safetensors");
        assert_eq!(fs::read(&target).unwrap(), content);
        assert!(!partial(&target, &files[0]).exists());
        assert_eq!(
            (last.files_done, last.bytes_done),
            (1, content.len() as u64)
        );
        // The second request asked for the rest only.
        assert_eq!(
            *ranges.lock().unwrap(),
            ["".to_string(), "150000-".to_string()]
        );
        assert_eq!(remaining(&root, &files), 0);
        // Nothing is asked for again once the file is there.
        download(
            &hub("http://127.0.0.1:9".into()),
            &files,
            &root,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_that_fails_its_checksum_is_removed() {
        let content = b"not the weights".to_vec();
        let (endpoint, _) = serve(content.clone(), false);
        let root = folder("checksum");
        let files = [RemoteFile {
            path: "lm/model.safetensors".into(),
            size: content.len() as u64,
            git_oid: None,
            sha256: Some("0".repeat(64)),
        }];
        let error = download(
            &hub(endpoint),
            &files,
            &root,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.to_string().contains("did not match its checksum"));
        let target = root.join("lm").join("model.safetensors");
        assert!(!target.exists() && !partial(&target, &files[0]).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stopping_keeps_what_arrived() {
        let content = vec![7u8; 4 << 20];
        let (endpoint, _) = serve(content.clone(), false);
        let root = folder("stop");
        let files = [file("decoder/decoder.safetensors", content.len() as u64)];
        let cancel = AtomicBool::new(false);
        let error = download(&hub(endpoint), &files, &root, &cancel, &mut |state| {
            if state.bytes_done > 0 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(error.is::<Cancelled>());
        let target = root.join("decoder").join("decoder.safetensors");
        assert!(!target.exists());
        let held = fs::metadata(partial(&target, &files[0])).unwrap().len();
        assert!(held > 0 && held < content.len() as u64);
        assert_eq!(remaining(&root, &files), content.len() as u64 - held);
        fs::remove_dir_all(&root).unwrap();
    }
}
