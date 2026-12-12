//! Remote generation: one node asks a peer on the local network to generate, follows
//! the peer's job and imports the finished song into its own library. The peer runs
//! its own engine exactly as always — clustering reuses the existing HTTP API instead
//! of splitting a model across machines. One generation at a time keeps the phases
//! readable, and the import lands as an ordinary uploaded song the library already
//! knows how to cover, version and describe.

use super::App;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// The ceiling the upload path already applies, honoured here too.
const MAX_BYTES: u64 = 300 * 1024 * 1024;
/// A peer's generation gets this long before the import gives up on it.
const DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);
/// How often the peer's job is asked about.
const POLL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct RemoteState {
    running: bool,
    phase: String,
    peer: String,
    remote_id: String,
    local_id: String,
    error: String,
    started: Option<Instant>,
}

static REMOTE: OnceLock<Mutex<RemoteState>> = OnceLock::new();

fn state() -> &'static Mutex<RemoteState> {
    REMOTE.get_or_init(Default::default)
}

/// The remote generation's progress, for the UI to poll: which phase, the peer, its
/// session id, the imported song's id and any error.
pub fn status() -> Value {
    let s = state().lock().unwrap();
    json!({
        "running": s.running,
        "phase": s.phase,
        "peer": s.peer,
        "remote_id": s.remote_id,
        "local_id": s.local_id,
        "error": s.error,
        "elapsed_secs": s.started.map(|t| t.elapsed().as_secs()),
    })
}

fn set(phase: &str, remote_id: &str) {
    let mut s = state().lock().unwrap();
    s.phase = phase.to_string();
    if !remote_id.is_empty() {
        s.remote_id = remote_id.to_string();
    }
}

/// Pull the peer address, token and workspace out of a request and return the
/// options to forward, without the orchestration fields.
fn parse(request: &Value) -> Result<(String, String, Value, String)> {
    let source = request
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !(source.starts_with("http://") || source.starts_with("https://")) {
        bail!("source must be an http address");
    }
    let token = request.get("token").and_then(Value::as_str).unwrap_or("").to_string();
    let workspace = request
        .get("workspace")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut payload = request.clone();
    if let Some(map) = payload.as_object_mut() {
        map.remove("source");
        map.remove("token");
    }
    Ok((source, token, payload, workspace))
}

/// A safe, short file name for the imported song.
fn file_name(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().chars().take(80).collect::<String>();
    let cleaned = cleaned.trim().to_string();
    format!(
        "{}.wav",
        if cleaned.is_empty() { "remote song".to_string() } else { cleaned }
    )
}

/// Start a remote generation: submit the options to the peer, follow its job, fetch
/// the finished audio and import it. Runs on a background thread; one at a time.
pub fn start(app: Arc<App>, request: Value) -> Result<()> {
    let (source, token, payload, workspace) = parse(&request)?;
    {
        let mut s = state().lock().unwrap();
        if s.running {
            bail!("A remote generation is already running");
        }
        s.running = true;
        s.phase = "submitting".into();
        s.peer = source.clone();
        s.remote_id = String::new();
        s.local_id = String::new();
        s.error = String::new();
        s.started = Some(Instant::now());
    }
    let spawned = std::thread::Builder::new()
        .name("remote-generation".into())
        .spawn(move || {
            let outcome = run(&app, &source, &token, &payload, &workspace);
            let mut s = state().lock().unwrap();
            s.running = false;
            match outcome {
                Ok(local_id) => {
                    s.phase = "done".into();
                    s.local_id = local_id;
                }
                Err(error) => {
                    s.phase = "failed".into();
                    s.error = error.to_string();
                }
            }
        });
    match spawned {
        Ok(_) => Ok(()),
        Err(error) => {
            state().lock().unwrap().running = false;
            Err(error.into())
        }
    }
}

/// The peer's reply, checked and parsed.
fn answer(response: ureq::http::Response<ureq::Body>) -> Result<Value> {
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let body = body.read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        bail!(
            "the peer answered {status}: {}",
            body.chars().take(200).collect::<String>()
        );
    }
    serde_json::from_str(&body).context("the peer's reply was not JSON")
}

/// Stream a peer's bytes into a temp file, capped like the upload path.
fn download(agent: &ureq::Agent, token: &str, url: &str) -> Result<PathBuf> {
    let mut request = agent.get(url);
    if !token.is_empty() {
        request = request.header("x-acemusic-token", token);
    }
    let response = request.call()?;
    let status = response.status().as_u16();
    if status != 200 {
        bail!("the peer answered {status} for the audio");
    }
    let mut reader = response.into_body().into_reader();
    let path = std::env::temp_dir().join(format!("acemusic-remote-{}.wav", std::process::id()));
    let mut out = fs::File::create(&path)?;
    let mut buffer = [0u8; 65536];
    let mut written = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        written += read as u64;
        if written > MAX_BYTES {
            drop(out);
            let _ = fs::remove_file(&path);
            bail!("the song is larger than the 300 MB import limit");
        }
        out.write_all(&buffer[..read])?;
    }
    Ok(path)
}

fn run(
    app: &Arc<App>,
    source: &str,
    token: &str,
    payload: &Value,
    workspace: &str,
) -> Result<String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_per_read(Some(Duration::from_secs(600)))
        .build()
        .into();
    let post = |url: &str| -> Result<Value> {
        let mut request = agent.post(url);
        if !token.is_empty() {
            request = request.header("x-acemusic-token", token);
        }
        answer(request.send_json(payload)?)
    };
    let get = |url: &str| -> Result<Value> {
        let mut request = agent.get(url);
        if !token.is_empty() {
            request = request.header("x-acemusic-token", token);
        }
        answer(request.call()?)
    };

    // Submit the options to the peer's own generation API.
    let submitted = post(&format!("{source}/api/sessions"))?;
    let remote_id = submitted["id"]
        .as_str()
        .context("the peer returned no session id")?
        .to_string();
    set("generating", &remote_id);

    // Follow the peer's job until it finishes.
    let deadline = Instant::now() + DEADLINE;
    let job = loop {
        if Instant::now() > deadline {
            bail!("the peer did not finish within two hours");
        }
        let job = get(&format!("{source}/api/sessions/{remote_id}"))?;
        match job["status"].as_str().unwrap_or("") {
            "complete" => break job,
            status @ ("failed" | "stopped" | "error") => {
                bail!("the peer reported the generation {status}");
            }
            _ => std::thread::sleep(POLL),
        }
    };

    // Fetch the finished audio, then import it as an ordinary uploaded song.
    set("fetching", &remote_id);
    let title = job["song"]["title"].as_str().unwrap_or("remote song");
    let wav = download(&agent, token, &format!("{source}/api/sessions/{remote_id}/wav"))?;
    set("importing", &remote_id);
    let bytes = fs::read(&wav)?;
    let imported = app.upload(&file_name(title), workspace, &bytes)?;
    let _ = fs::remove_file(&wav);
    let local_id = imported["id"]
        .as_str()
        .context("the import returned no id")?
        .to_string();
    // Carry the peer's description across: an uploaded song accepts caption and lyrics.
    let mut patch = json!({"title": title});
    if let Some(map) = patch.as_object_mut() {
        for key in ["caption", "lyrics"] {
            if let Some(text) = job["options"][key].as_str() {
                map.insert(key.into(), json!(text));
            }
        }
    }
    app.update_song(&local_id, patch)?;
    Ok(local_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_splits_into_peer_and_options() {
        let (source, token, payload, workspace) = parse(&json!({
            "source": "http://192.168.1.20:23765/",
            "token": "t",
            "title": "Song",
            "workspace": "studio",
        }))
        .unwrap();
        assert_eq!(source, "http://192.168.1.20:23765");
        assert_eq!(token, "t");
        assert_eq!(workspace, "studio");
        assert!(payload.get("source").is_none());
        assert!(payload.get("token").is_none());
        assert_eq!(payload["title"], "Song");
        assert!(parse(&json!({"source": "ftp://x"})).is_err());
        assert!(parse(&json!({})).is_err());
    }

    #[test]
    fn the_import_file_name_is_safe_and_short() {
        assert_eq!(file_name("Song"), "Song.wav");
        assert_eq!(file_name("a/b\\c"), "a_b_c.wav");
        assert_eq!(file_name("../etc"), "___etc.wav");
        assert_eq!(file_name(""), "remote song.wav");
        assert_eq!(file_name(&"x".repeat(200)).len(), 84);
    }

    #[test]
    fn status_reports_idle_before_any_run() {
        let s = status();
        assert_eq!(s["running"], false);
        assert!(s["phase"].is_string());
    }
}