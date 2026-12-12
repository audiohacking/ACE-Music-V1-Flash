//! HTTP compatibility adapter. Blocking storage/model work never blocks Tokio's IO threads.
use super::{
    App, new_id, remote, saved_settings, valid_id,
    web_files::{page_version, static_file},
    write_settings,
};
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{connect_info::ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio_util::io::ReaderStream;

pub(super) struct Reply {
    pub(super) status: u16,
    pub(super) media: String,
    pub(super) body: Vec<u8>,
    pub(super) file: Option<PathBuf>,
    pub(super) remove: bool,
    pub(super) download: Option<String>,
}
impl Reply {
    /// Preserve BaseHTTPRequestHandler.send_error for routes outside the JSON API.
    pub(super) fn http_error(status: u16) -> Self {
        let (message, explanation) = match status {
            413 => ("Request Entity Too Large", "Entity is too large"),
            _ => ("Not Found", "Nothing matches the given URI"),
        };
        let body = format!(
            "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: {status}</p>\n        <p>Message: {message}.</p>\n        <p>Error code explanation: {status} - {explanation}.</p>\n    </body>\n</html>\n"
        );
        Self {
            status,
            media: "text/html;charset=utf-8".into(),
            body: body.into_bytes(),
            file: None,
            remove: false,
            download: None,
        }
    }

    pub(super) fn json(value: Value) -> Result<Self> {
        Ok(Self {
            status: 200,
            media: "application/json; charset=utf-8".into(),
            body: serde_json::to_vec(&value)?,
            file: None,
            remove: false,
            download: None,
        })
    }
    pub(super) fn file(path: PathBuf, media: &str, remove: bool) -> Self {
        Self {
            status: 200,
            media: media.into(),
            body: vec![],
            file: Some(path),
            remove,
            download: None,
        }
    }
    pub(super) async fn response(self) -> Response {
        let mut length = self.body.len() as u64;
        let body = if let Some(path) = self.file {
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    if let Ok(metadata) = file.metadata().await {
                        length = metadata.len();
                    }
                    // Unix keeps an open export readable after unlink, including disconnected clients.
                    if self.remove {
                        let _ = tokio::fs::remove_file(path).await;
                    }
                    Body::from_stream(ReaderStream::new(file))
                }
                Err(error) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
                }
            }
        } else {
            Body::from(self.body)
        };
        let mut response = Response::builder()
            .status(self.status)
            .header("Content-Type", self.media)
            .header("Content-Length", length)
            .header("Cache-Control", "no-store")
            .header("X-Page-Version", page_version());
        if let Some(download) = self.download {
            response = response.header("Content-Disposition", download);
        }
        response.body(body).unwrap()
    }
}

pub fn serve(listener: std::net::TcpListener, app: Arc<App>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let router = Router::new().fallback(handler).with_state(app.clone());
        let listener = tokio::net::TcpListener::from_std(listener)?;
        // Peer requests are authenticated by where they came from, so the connection
        // address rides along with every request.
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(shutdown(app))
            .await
            .map_err(Into::into)
    })
}

/// Stop accepting model work before waiting for the executor and its workers to exit.
async fn shutdown(app: Arc<App>) {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("signal listener");

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
            _ = wait_for_shutdown(&app) => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = wait_for_shutdown(&app) => {},
        }
    }

    app.closing.store(true, Ordering::Release);
    // Process termination can wait for active inference; keep it off Tokio's IO threads.
    let _ = tokio::task::spawn_blocking(move || app.engine().shutdown()).await;
}

async fn wait_for_shutdown(app: &App) {
    while !app.closing.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn handler(
    State(app): State<Arc<App>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    // Bound request bodies and the number buffered at once; audio exports stream from disk.
    static REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
    static UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let _permit = REQUESTS
        .acquire()
        .await
        .expect("request semaphore stays open");
    let (parts, body) = request.into_parts();
    // A request from elsewhere on the network must carry the node's token; the
    // machine's own clients on loopback never do, and the identity probe is the open
    // door discovery knocks on — it names the node and shares nothing else. Fail
    // closed with no token set.
    let identity = parts.uri.path() == "/api/identity";
    let presented = parts
        .headers
        .get("x-acemusic-token")
        .and_then(|value| value.to_str().ok());
    let saved = acemusic::settings::read();
    let expected = saved.get("lan_token").and_then(Value::as_str);
    if !identity && !acemusic::lan::authorized(addr.ip().is_loopback(), presented, expected) {
        return (
            StatusCode::FORBIDDEN,
            "This service does not accept local-network requests without its token",
        )
            .into_response();
    }
    let path = parts.uri.path().to_string();
    let _upload = if path == "/api/library/upload" {
        Some(
            UPLOADS
                .acquire()
                .await
                .expect("upload semaphore stays open"),
        )
    } else {
        None
    };
    let limit = if path == "/api/library/upload" {
        300_000_000
    } else if path.ends_with("/cover") {
        // The cover route takes images of any size.
        usize::MAX
    } else {
        64_000
    };
    let bytes = match to_bytes(body, limit).await {
        Ok(body) => body,
        Err(_) => {
            let message = if path == "/api/library/upload" {
                "The audio file must be smaller than 300 MB"
            } else {
                "request too large"
            };
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error":message})),
            )
                .into_response();
        }
    };
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let is_post = parts.method == "POST";
    let result = tokio::task::spawn_blocking(move || {
        dispatch(
            &app,
            parts.method.as_str(),
            &path,
            query,
            parts.headers,
            &bytes,
        )
    })
    .await;
    match result {
        Ok(Ok(reply)) => reply.response().await,
        Ok(Err(error)) => {
            let message = error.to_string();
            if message == "Not found" {
                return Reply::http_error(404).response().await;
            }
            let missing_song = message.strip_prefix("No song ").map(String::from);
            let status = if (message.starts_with("No song") && !is_post) || message == "Not found" {
                404
            } else if message.starts_with("Models are not ready")
                || message == "The models are warming up"
                || message == "Model warmup failed; check the service log and restart"
                || message.contains("executor is unavailable")
            {
                503
            } else if message == "Install SheetSage2 first" {
                409
            } else if error
                .downcast_ref::<super::engine::ExecutionError>()
                .is_some_and(|error| !error.invalid)
            {
                502
            } else {
                400
            };
            let message = if let Some(id) = missing_song {
                if is_post {
                    format!("'{id}'")
                } else {
                    "unknown session or range".into()
                }
            } else {
                message
            };
            let mut value = json!({"error":message});
            if status == 409 {
                value["install"] = json!(true);
            }
            let mut reply = Reply::json(value).unwrap();
            reply.status = status;
            reply.response().await
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

/// The model places this node reads and serves: the Hugging Face cache, the app's
/// models folder and the tool folders settings name.
fn model_roots(app: &App) -> acemusic::models::Roots {
    let models = app
        .launch_options
        .get("models")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let extra = acemusic::settings::read()
        .get("sheetsage2")
        .and_then(Value::as_str)
        .filter(|folder| !folder.is_empty() && std::path::Path::new(folder).is_absolute())
        .map(|folder| vec![PathBuf::from(folder)])
        .unwrap_or_default();
    acemusic::models::Roots {
        hf: acemusic::models::hf_hub_root(),
        models,
        extra,
    }
}

fn dispatch(
    app: &Arc<App>,
    method: &str,
    path: &str,
    query: HashMap<String, String>,
    headers: HeaderMap,
    body: &[u8],
) -> Result<Reply> {
    if method == "GET"
        && let Some((media, bytes)) = static_file(path)
    {
        return Ok(Reply {
            status: 200,
            media: media.into(),
            body: bytes.to_vec(),
            file: None,
            remove: false,
            download: None,
        });
    }
    if !matches!(method, "GET" | "POST" | "DELETE") {
        bail!("Not found");
    }
    let data = if method == "POST" && !path.ends_with("/cover") && path != "/api/library/upload" {
        if body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(body)?
        }
    } else {
        json!({})
    };
    let header = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let json = match (method, path) {
        ("GET", "/api/info") => app.info()?,
        ("GET", "/api/startup") => {
            let info = app.info()?;
            json!({"models": app.startup_models.lock().unwrap().clone(),
                   "warmup": app.startup_warmup.lock().unwrap().clone(),
                   "hardware": app.hardware.lock().unwrap().clone(),
                   "models_root": app.launch_options["models"],
                   "readiness": info["readiness"], "seconds": info["warmup_seconds"]})
        }
        ("POST", "/api/model/wake") => {
            let _admission = app.admission.lock().unwrap();
            if app.profiles.lock().unwrap().active() || app.closing.load(Ordering::Acquire) {
                bail!("Model device is busy");
            }
            if app.info.lock().unwrap()["readiness"] == "cold" {
                app.info.lock().unwrap()["readiness"] = json!("warming");
                if let Err(error) = app.engine().call("wake", json!({})) {
                    app.info.lock().unwrap()["readiness"] = json!("failed");
                    return Err(error);
                }
            }
            json!({"accepted":true})
        }
        ("GET", "/api/profile/options") => {
            if app.profiles.lock().unwrap().active() {
                bail!("A performance profile is running");
            }
            app.engine().call("profile_options", json!({}))?
        }
        ("POST", "/api/profile") => {
            let full = match data.get("full") {
                None => false,
                Some(value) => value.as_bool().context("full must be a boolean")?,
            };
            let mut reply = Reply::json(app.start_profile(full, data.get("selection"))?)?;
            reply.status = 202;
            return Ok(reply);
        }
        ("GET", "/api/profile") => app.profiles.lock().unwrap().snapshot(
            query.get("id").map(String::as_str),
            query.get("compact").is_some_and(|v| v == "1"),
            query.get("compare").map(String::as_str),
        )?,
        ("GET", "/api/profile/history") => json!(app.profiles.lock().unwrap().history()?),
        ("GET", "/api/profile/report.md") => {
            let report = app.profiles.lock().unwrap().snapshot(
                query.get("id").map(String::as_str),
                false,
                None,
            )?;
            if report.is_null() {
                bail!("No saved performance report");
            }
            return Ok(Reply {
                status: 200,
                media: "text/markdown; charset=utf-8".into(),
                body: crate::profile_report::markdown(&report).into_bytes(),
                file: None,
                remove: false,
                download: Some(format!(
                    "attachment; filename=\"acemusic-profile-{}.md\"",
                    report["id"].as_str().unwrap_or("latest")
                )),
            });
        }
        ("POST", "/api/profile/stop") => app
            .profiles
            .lock()
            .unwrap()
            .stop(data["id"].as_str().context("Missing profile ID")?)?,
        ("GET", "/api/launch") => app.launch.clone(),
        // Lets a client tell this service from another program on the same port — and
        // lets the subnet scan find nodes: the id and name are stable, and `share`
        // says whether this node accepts peer requests at all.
        ("GET", "/api/identity") => {
            let (id, name) = acemusic::lan::node_identity();
            json!({
                "service": "acemusic",
                "version": env!("CARGO_PKG_VERSION"),
                "id": id,
                "name": name,
                "share": acemusic::settings::read()["lan_listen"].as_bool().unwrap_or(false),
            })
        }
        // Peers the presence beacon hears on the local network, plus this node's view.
        // Seeing a peer grants nothing; model copies and remote generation are separate,
        // user-initiated steps over the peer's own API.
        ("GET", "/api/nearby") => {
            let saved = acemusic::settings::read();
            match acemusic::lan::shared() {
                Some(lan) => json!({
                    "enabled": true,
                    "node": lan.self_view(),
                    "peers": acemusic::lan::merge_manual(lan.list(), &saved),
                }),
                None => json!({
                    "enabled": false,
                    "node": Value::Null,
                    "peers": acemusic::lan::merge_manual(vec![], &saved),
                }),
            }
        }
        // What this node has installed, for a peer that wants to copy instead of
        // download: the Hugging Face cache, the app's models folder and the tool
        // folders settings name.
        ("GET", "/api/models") => json!(acemusic::models::catalog(&model_roots(app))),
        // Serve one catalogued file to a peer. The selection is checked part by part
        // and must canonicalize inside its root — a request can never walk out.
        ("GET", "/api/models/file") => {
            let pick = |name: &str| query.get(name).map(String::as_str).unwrap_or("");
            match acemusic::models::resolve_served(
                pick("root"),
                pick("item"),
                query.get("revision").map(String::as_str),
                pick("file"),
                &model_roots(app),
            ) {
                Some(path) => return Ok(Reply::file(path, "application/octet-stream", false)),
                None => return Ok(Reply::http_error(404)),
            }
        }
        // Copy selected files from a peer node: a background fetch whose bytes are
        // hash-verified and placed into this node's own layouts. One copy at a time.
        ("POST", "/api/models/copy") => {
            let request: acemusic::models::CopyRequest =
                serde_json::from_slice(body).context("the copy request must be JSON")?;
            if !request.source.starts_with("http://") && !request.source.starts_with("https://") {
                bail!("source must be an http address");
            }
            if request.items.is_empty() {
                bail!("Nothing was selected");
            }
            acemusic::models::start(request, model_roots(app))?;
            acemusic::models::status()
        }
        ("GET", "/api/models/copy") => acemusic::models::status(),
        // A peer's catalog, fetched through this node: the browser never talks to the
        // peer directly and the token never sits in a URL.
        ("POST", "/api/models/peer") => {
            let source = data.get("source").and_then(Value::as_str).unwrap_or("");
            if !(source.starts_with("http://") || source.starts_with("https://")) {
                bail!("source must be an http address");
            }
            acemusic::models::peer_catalog(
                source,
                data.get("token").and_then(Value::as_str).unwrap_or(""),
            )?
        }
        // Remember a peer's token so later actions (catalog, copy, remote generation)
        // do not ask for it again. Keyed by the peer's stable id from the beacon.
        ("POST", "/api/peers") => {
            let id = data.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty()
                || id.len() > 64
                || !id.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
            {
                bail!("id must be a plain identifier");
            }
            let token = data.get("token").and_then(Value::as_str).unwrap_or("").to_string();
            let name = data.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let mut peers = acemusic::settings::read()
                .get("peers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            peers.insert(id.to_string(), json!({"token": token, "name": name}));
            acemusic::settings::merge(&json!({"peers": peers}))?;
            json!({"paired": true})
        }
        ("GET", "/api/peers") => acemusic::settings::read()
            .get("peers")
            .cloned()
            .unwrap_or_else(|| json!({})),
        // Remote generation: ask a peer on the local network to generate, follow its
        // job and import the finished song. The peer runs its own engine as always;
        // the import lands as an ordinary uploaded song this library can cover.
        ("POST", "/api/remote/generate") => {
            remote::start(app.clone(), data)?;
            remote::status()
        }
        ("GET", "/api/remote/generate") => remote::status(),
        ("GET", "/api/service/config") => {
            // Keep /api/info's existing contract intact. This read-only endpoint
            // exposes launch options and current precision for CLI reuse checks.
            let mut config = app.launch_options.clone();
            let info = app.info()?;
            for (option, field) in [
                ("backend", "audio_backend"),
                ("lm-backend", "lm_backend"),
                ("audio-device", "audio_device"),
            ] {
                if let Some(value) = info[field].as_str() {
                    config[option] = json!(value);
                }
            }
            if let Some(bits) = info["flash_precision"].as_str().and_then(|value| {
                if matches!(value, "BF16" | "F16") {
                    Some("16")
                } else {
                    value.strip_suffix("-bit")
                }
            }) {
                config["bits"] = json!(bits);
            }
            config
        }
        ("POST", "/api/shutdown") => {
            let _admission = app.admission.lock().unwrap();
            // Reuse signal-driven cleanup: stop new work, ask the executor to
            // checkpoint, then reap its workers. Explicit shutdown never restarts.
            app.restart.store(false, Ordering::Release);
            app.closing.store(true, Ordering::Release);
            let mut reply = Reply::json(json!({"shutting_down":true}))?;
            reply.status = 202;
            return Ok(reply);
        }
        ("GET", "/api/settings") => {
            let mut value = app.settings.lock().unwrap().clone();
            // The tools folder is read by the engine when a stem split asks for it, and
            // lives in the settings file; report it here so the dialog can show it.
            value["tools"] = acemusic::settings::read()["tools"].clone();
            value
        }
        // Choices of the desktop client, which reads them from the settings file itself.
        // Saving them does not restart the service.
        ("GET", "/api/desktop") => {
            json!({"close_to_tray": acemusic::settings::read()["close_to_tray"] == true})
        }
        ("POST", "/api/desktop") => {
            let close_to_tray = data
                .get("close_to_tray")
                .and_then(Value::as_bool)
                .context("close_to_tray must be true or false")?;
            acemusic::settings::merge(&json!({ "close_to_tray": close_to_tray }))?;
            json!({ "close_to_tray": close_to_tray })
        }
        // The stem tools folder is read by the engine on every split; saving it never
        // restarts the service.
        ("POST", "/api/tools") => {
            let tools = data
                .get("tools")
                .and_then(Value::as_str)
                .context("tools must be a path")?
                .trim();
            acemusic::settings::merge(&json!({"tools": tools}))?;
            json!({"tools": tools})
        }
        // Whether this node shares its models and generation with the local network,
        // and the token peers present to reach it. The API always listens; the listen
        // state gates what a peer may ask, checked per request — no restart needed.
        ("GET", "/api/lan") => {
            let saved = acemusic::settings::read();
            json!({
                "listen": saved.get("lan_listen").and_then(Value::as_bool).unwrap_or(false),
                "token": saved.get("lan_token").and_then(Value::as_str).unwrap_or(""),
            })
        }
        ("POST", "/api/lan") => {
            let listen = data
                .get("listen")
                .and_then(Value::as_bool)
                .context("listen must be true or false")?;
            let saved = acemusic::settings::read();
            let mut values = json!({"lan_listen": listen});
            if listen
                && saved
                    .get("lan_token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
            {
                values["lan_token"] = json!(acemusic::lan::fresh_token());
            }
            acemusic::settings::merge(&values)?;
            let token = acemusic::settings::read()
                .get("lan_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            json!({"listen": listen, "token": token, "restarting": false})
        }
        // Nodes named by address for when discovery cannot reach them: a hostname or
        // an IP is enough — the scheme and the default port are implied. The list is
        // settings-backed and shows beside the heard peers.
        ("POST", "/api/lan/peers") => {
            let entry = acemusic::lan::checked_manual(&data).map_err(anyhow::Error::msg)?;
            let op = data.get("op").and_then(Value::as_str).unwrap_or("add");
            let mut list = acemusic::settings::read()
                .get("manual_peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let same = |existing: &Value| {
                existing["address"] == entry["address"] && existing["port"] == entry["port"]
            };
            match op {
                "add" => {
                    if !list.iter().any(same) {
                        list.push(entry);
                    }
                }
                "remove" => list.retain(|existing| !same(existing)),
                _ => bail!("op must be add or remove"),
            }
            acemusic::settings::merge(&json!({"manual_peers": list}))?;
            json!({"manual_peers": list})
        }
        ("GET", "/api/lan/peers") => acemusic::settings::read()
            .get("manual_peers")
            .cloned()
            .unwrap_or_else(|| json!([])),
        // Client-only mode: this Mac keeps the app and library; generation runs on
        // the paired node. The toggle takes effect for generation immediately; the
        // startup readiness follows at the next service start.
        ("GET", "/api/client") => {
            let saved = acemusic::settings::read();
            json!({
                "only": saved.get("client_only").and_then(Value::as_bool).unwrap_or(false),
                "node": saved.get("client_node").cloned().unwrap_or(Value::Null),
            })
        }
        ("POST", "/api/client") => {
            let only = data
                .get("only")
                .and_then(Value::as_bool)
                .context("only must be true or false")?;
            let mut values = json!({"client_only": only});
            if only {
                let node = data.get("node").cloned().unwrap_or(Value::Null);
                let source = node.get("source").and_then(Value::as_str).unwrap_or("").trim();
                if source.is_empty() {
                    bail!("client-only mode needs a node — its address is required");
                }
                if !(source.starts_with("http://") || source.starts_with("https://")) {
                    bail!("the node address must be an http address");
                }
                values["client_node"] = json!({
                    "source": source,
                    "name": node.get("name").and_then(Value::as_str).unwrap_or(""),
                    "id": node.get("id").and_then(Value::as_str).unwrap_or(""),
                    "token": node.get("token").and_then(Value::as_str).unwrap_or(""),
                });
            }
            acemusic::settings::merge(&values)?;
            json!({
                "only": only,
                "node": values.get("client_node").cloned().unwrap_or(Value::Null),
            })
        }
        ("POST", "/api/settings") => {
            let _admission = app.admission.lock().unwrap();
            if app.profiles.lock().unwrap().active() {
                bail!("A performance profile is running");
            }
            // A settings request arriving after shutdown must not turn that exit
            // into a restart or change the saved directories during cleanup.
            if app.closing.load(Ordering::Acquire) {
                bail!("Service is shutting down");
            }
            let expand = |name: &str| -> Result<PathBuf> {
                let path = data
                    .get(name)
                    .with_context(|| format!("'{name}'"))?
                    .as_str()
                    .context("expected str, bytes or os.PathLike object")?;
                Ok(if path == "~" {
                    crate::service::home()
                } else if let Some(relative) = path.strip_prefix("~/") {
                    crate::service::home().join(relative)
                } else {
                    PathBuf::from(path)
                })
            };
            let models = expand("models")?;
            let audio = expand("audio")?;
            // A language model is `lm` or one of its quantized folders (a Mac may hold only
            // `lm-mlx-4bit`).
            let language_model = acemusic::plan::Precision::ALL
                .into_iter()
                .map(|precision| precision.directory())
                .chain(acemusic::fetch::MLX_FOLDERS)
                .any(|name| models.join(name).is_dir());
            if !language_model || !models.join("dit").is_dir() || !models.join("decoder").is_dir() {
                bail!("The models directory must contain the lm, dit and decoder folders");
            }
            if !app.current_group()?.is_empty() {
                bail!("A song is being generated; change the directories when it has finished");
            }
            fs::create_dir_all(&audio)?;
            let mut values = json!({"models":crate::service::canonical(models)?,"audio":crate::service::canonical(audio)?});
            // The launch choices are optional: a request without them leaves them as saved.
            if let Some(launch) = data.get("launch").filter(|value| !value.is_null()) {
                let checked = acemusic::settings::checked_launch(launch)?;
                let next_depth = checked["loop_depth"].as_u64().unwrap_or(2);
                // The existing store restores songs on restart, but never replays its queue.
                if app.launch["loop_depth"] != next_depth
                    && app
                        .store
                        .lock()
                        .unwrap()
                        .jobs()?
                        .iter()
                        .any(|job| job.enqueued)
                {
                    bail!("Wait for queued songs to finish before changing loop depth");
                }
                values["launch"] = checked;
            }
            write_settings(&values)?;
            app.restart.store(true, Ordering::Release);
            app.closing.store(true, Ordering::Release);
            let mut reply = Reply::json(json!({"restarting":true}))?;
            reply.status = 202;
            return Ok(reply);
        }
        ("GET", "/api/sessions") => app.history(&query)?,
        ("POST", "/api/sessions") => app.create(data)?,
        ("GET", "/api/library") => app.collections(None)?,
        ("POST", "/api/library") => app.collections(Some(data))?,
        ("GET", "/api/prompts") => app.prompts(None)?,
        ("POST", "/api/prompts") => app.prompts(Some(data))?,
        ("POST", "/api/library/upload") => {
            if body.is_empty() {
                bail!("The audio file must be smaller than 300 MB");
            }
            let decoded =
                percent_encoding::percent_decode_str(if header("X-Filename").is_empty() {
                    "song"
                } else {
                    header("X-Filename")
                })
                .decode_utf8()?;
            let name = std::path::Path::new(decoded.as_ref())
                .file_name()
                .context("Missing filename")?
                .to_string_lossy();
            app.upload(
                &name,
                &percent_encoding::percent_decode_str(header("X-Workspace")).decode_utf8()?,
                body,
            )?
        }
        ("GET", "/api/cover") | ("POST", "/api/cover/setup") => {
            let saved = saved_settings();
            let folder = if method == "POST" {
                data["folder"].as_str()
            } else {
                saved["sheetsage2"].as_str()
            };
            if let Some(folder) = folder {
                let result = app.engine().call("cover_check", json!({"folder":folder}))?;
                if result["ready"] == true {
                    write_settings(&json!({"sheetsage2":result["folder"]}))?;
                }
                result
            } else {
                json!({"ready":false,"folder":null,"python":null})
            }
        }
        ("POST", "/api/model/initialize") => {
            let _admission = app.admission.lock().unwrap();
            app.require_ready()?;
            if app.assigned.load(Ordering::Acquire)
                || app
                    .store
                    .lock()
                    .unwrap()
                    .jobs()?
                    .iter()
                    .any(|job| job.enqueued && job.status == "queued")
            {
                bail!("Pause or stop the current generation first");
            }
            if !matches!(data["weight_bits"].as_u64(), Some(4 | 8 | 16)) {
                bail!("Choose BF16, 8-bit or 4-bit");
            }
            if app.info.lock().unwrap()["can_initialize"] != true {
                bail!("This service cannot change the model precision");
            }
            app.info.lock().unwrap()["readiness"] = json!("warming");
            // 202: the reload is accepted at once; /api/info reports readiness as it changes.
            let reloading = app.clone();
            std::thread::spawn(move || {
                if let Err(error) = reloading.engine().call("initialize", data) {
                    eprintln!("Model initialization: {error:#}");
                    reloading.info.lock().unwrap()["readiness"] = json!("failed");
                }
            });
            let mut reply = Reply::json(app.info()?)?;
            reply.status = 202;
            return Ok(reply);
        }
        _ => return session_route(app, method, path, &query, &headers, body, data),
    };
    Reply::json(json)
}

/// Session routes follow server.handler; model-only operations delegate to the executor.
fn session_route(
    app: &Arc<App>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
    data: Value,
) -> Result<Reply> {
    let header = |name| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    };
    let (id, action) = session_path(path).context("Not found")?;
    if method == "POST" && matches!(action, "pause" | "stop" | "resume" | "retake") {
        return Reply::json(app.control(id, action, data)?);
    }
    if method == "POST" && action == "song" {
        return Reply::json(app.update_song(id, data)?);
    }
    let job = if action == "cover" {
        app.store.lock().unwrap().get(id)?
    } else {
        app.get_session(id)?
    };
    let directory = app.root.join(id);
    let json = match (method, action) {
        ("GET", "") => job.public(),
        ("GET", "events") => {
            let since = query
                .get("since")
                .map(|v| v.parse::<i64>())
                .transpose()?
                .unwrap_or(0)
                .max(0) as u64;
            json!({"events":app.store.lock().unwrap().events(id,since)?,"status":job.public_status()})
        }
        ("POST", "metrics") => {
            let kind = data["kind"].as_str().unwrap_or("");
            let seconds = match &data["seconds"] {
                Value::String(value) => value.trim().parse::<f64>().ok(),
                Value::Bool(value) => Some(u8::from(*value) as f64),
                value => value.as_f64(),
            }
            .context("invalid browser timing")?;
            if !matches!(
                kind,
                "abc_playable"
                    | "abc_first_render"
                    | "abc_play_requested"
                    | "abc_buffer"
                    | "audio_playable"
                    | "audio_first_render"
                    | "audio_play_requested"
                    | "audio_buffer"
            ) || !seconds.is_finite()
                || seconds < 0.0
            {
                bail!("invalid browser timing");
            }
            use std::io::Write;
            writeln!(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(directory.join("client_metrics.jsonl"))?,
                "{}",
                json!({"kind": kind, "seconds": seconds})
            )?;
            json!({"recorded":true})
        }
        ("POST", "cover") => {
            let extension = match header("Content-Type") {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                media => bail!("'{media}'"),
            };
            let _admission = app.admission.lock().unwrap();
            let filename = format!("cover-upload.{extension}");
            fs::write(directory.join(&filename), body)?;
            let mut store = app.store.lock().unwrap();
            let mut job = store.get(id)?;
            job.song["cover_upload"] = json!(filename);
            job.song["cover_version"] = json!(job.song["cover_version"].as_u64().unwrap_or(0) + 1);
            store.save(&job, vec![])?;
            job.public()["song"].clone()
        }
        ("GET", "cover") => {
            if let Some(upload) = job.song["cover_upload"].as_str() {
                let path = directory.join(upload);
                if std::path::Path::new(upload)
                    .file_name()
                    .and_then(|s| s.to_str())
                    != Some(upload)
                {
                    bail!("Invalid cover path");
                }
                let media = match path.extension().and_then(|s| s.to_str()) {
                    Some("jpg") => "image/jpeg",
                    Some("webp") => "image/webp",
                    _ => "image/png",
                };
                return Ok(Reply::file(path, media, false));
            }
            let finished = matches!(job.status.as_str(), "complete" | "stopped");
            let filename = if finished {
                "cover-3.png"
            } else {
                "cover-draft.png"
            };
            if !directory.join(filename).is_file() {
                app.engine().call(
                    "cover",
                    json!({
                        "id": id,
                        "samples": if finished { job.samples } else { 0 },
                        "seed": job.options["seed"],
                        "file": filename,
                    }),
                )?;
            }
            return Ok(Reply::file(directory.join(filename), "image/png", false));
        }
        ("GET", format @ ("flac" | "mp3" | "wav")) => {
            if job.samples == 0 {
                bail!("This version has no audio yet");
            }
            let filename = format!("export-{}.{}", new_id(), format);
            app.engine().call(
                "export",
                json!({"id":id,"samples":job.samples,"format":format,"file":filename}),
            )?;
            let mut reply = Reply::file(
                directory.join(filename),
                match format {
                    "wav" => "audio/wav",
                    "mp3" => "audio/mpeg",
                    _ => "audio/flac",
                },
                true,
            );
            let title = job.song["title"].as_str().unwrap_or(&id[..8]);
            let encoded =
                percent_encoding::utf8_percent_encode(title, percent_encoding::NON_ALPHANUMERIC);
            reply.download = Some(format!(
                "attachment; filename=\"acemusic-{}.{}\"; filename*=UTF-8''{}.{}",
                &id[..8],
                format,
                encoded,
                format
            ));
            return Ok(reply);
        }
        ("GET", "pcm") => {
            if !query.contains_key("start") || !query.contains_key("end") {
                let mut reply = Reply::json(json!({"error":"unknown session or range"}))?;
                reply.status = 404;
                return Ok(reply);
            }
            let number = |key: &str| -> Result<i64> {
                let value = query.get(key).with_context(|| format!("'{key}'"))?;
                value
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid literal for int() with base 10: '{value}'"))
            };
            let start = number("start")?;
            let end = number("end")?;
            if start < 0 || start > end || end as u64 > job.samples || end - start > 32 * 48000 {
                bail!("PCM range is outside committed samples");
            }
            let finished = matches!(job.status.as_str(), "complete" | "stopped");
            let mode = query.get("mix").map(String::as_str).unwrap_or(if finished {
                "track"
            } else {
                "preview"
            });
            if !matches!(mode, "track" | "preview") || (mode == "track" && !finished) {
                bail!("Track playback requires a completed or stopped session");
            }
            let filename = format!("range-{}.f32", new_id());
            app.engine().call(
                "pcm",
                json!({
                    "id": id,
                    "samples": job.samples,
                    "start": start,
                    "end": end,
                    "track": mode == "track",
                    "file": filename,
                }),
            )?;
            return Ok(Reply::file(
                directory.join(filename),
                "application/octet-stream",
                true,
            ));
        }
        ("POST", "score") => {
            let saved = saved_settings();
            let folder = saved["sheetsage2"].as_str().unwrap_or("");
            // The Melody cover strength transcribes without chords, so it keeps its own
            // cache event apart from the literal score.
            let melody = data["melody_only"].as_bool().unwrap_or(false);
            // A generated score can be read without installing transcription dependencies.
            let mut score = None;
            let mut since = 0;
            loop {
                let events = app.store.lock().unwrap().events(id, since)?;
                if events.is_empty() {
                    break;
                }
                for event in events {
                    since = event["seq"].as_u64().unwrap_or(since + 1);
                    let kind = event["event"].as_str().unwrap_or("");
                    if (melody && kind == "abc_melody") || (!melody && matches!(kind, "abc" | "abc_final")) {
                        score = event["text"].as_str().map(String::from);
                    }
                }
            }
            if let Some(abc) = score {
                json!({
                    "abc": abc.trim(),
                    "source": "song",
                    "seconds": job.samples as f64 / 48000.0,
                })
            } else {
                if !matches!(job.status.as_str(), "complete" | "stopped") || job.samples == 0 {
                    bail!("Wait until the song has finished");
                }
                if folder.is_empty()
                    || app
                        .engine()
                        .call("cover_check", json!({"folder": folder}))?["ready"]
                        != true
                {
                    bail!("Install SheetSage2 first");
                }
                let result = app.engine().call(
                    "score",
                    json!({
                        "id": id,
                        "samples": job.samples,
                        "checkpoint": job.checkpoint,
                        "folder": folder,
                        "melody_only": melody,
                    }),
                )?;
                // Only a transcription earns a cache event; a song's own score stays the
                // literal "abc" it always was, whatever strength is asked for.
                if result["source"].as_str() == Some("sheetsage2") {
                    let mut store = app.store.lock().unwrap();
                    let latest = store.get(id)?;
                    let kind = if melody { "abc_melody" } else { "abc" };
                    store.save(
                        &latest,
                        vec![
                            json!({"event": kind, "text": result["abc"]}),
                            json!({"event": "stage_end", "stage": "abc", "reason": "transcribed",
                               "seconds": result["transcribe_seconds"]}),
                        ],
                    )?;
                }
                result
            }
        }
        ("POST", "stems") => {
            if job.samples == 0 {
                bail!("This version has no audio yet");
            }
            // The engine slices the committed recording by "samples", as export/pcm/score do.
            app.engine().call("stems", json!({"id": id, "samples": job.samples}))?
        }
        ("GET", "stems") => {
            // Serve one cached stem wav; the name is restricted to file-safe characters.
            let name = query.get("name").map(String::as_str).unwrap_or("");
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                bail!("Unknown stem");
            }
            let path = app.root.join(id).join("stems").join(format!("{name}.wav"));
            if !path.is_file() {
                bail!("No such stem; split the song first");
            }
            return Ok(Reply::file(path, "audio/wav", false));
        }
        ("DELETE", "") => {
            if matches!(
                job.status.as_str(),
                "dispatching" | "running" | "pausing" | "preparing" | "queued"
            ) {
                bail!("Stop this song before deleting it");
            }
            app.store.lock().unwrap().remove(id)?;
            fs::remove_dir_all(app.root.join(id))?;
            json!({"deleted": id})
        }
        ("GET", _) => job.public(),
        _ => bail!("Not found"),
    };
    Reply::json(json)
}

/// The same routes accepted by server.SESSION_PATH, shared with the loopback proxy.
pub(super) fn session_path(path: &str) -> Option<(&str, &str)> {
    let remainder = path.strip_prefix("/api/sessions/")?;
    let (id, action) = match remainder.split_once('/') {
        Some((id, action))
            if matches!(
                action,
                "events"
                    | "pcm"
                    | "wav"
                    | "flac"
                    | "mp3"
                    | "pause"
                    | "stop"
                    | "resume"
                    | "retake"
                    | "metrics"
                    | "song"
                    | "cover"
                    | "score"
                    | "stems"
            ) =>
        {
            (id, action)
        }
        Some(_) => return None,
        None => (remainder, ""),
    };
    valid_id(id).then_some((id, action))
}
