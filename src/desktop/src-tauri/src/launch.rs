//! Coordinate the existing CLI/service without implementing a second task queue.
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::{
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use url::Url;

#[derive(Clone, Default, Serialize)]
pub struct Progress {
    pub lines: Vec<String>,
    pub error: Option<String>,
    pub ready: bool,
    pub busy: bool,
}

pub struct Launcher {
    pub progress: Mutex<Progress>,
    pub url: Url,
    pub cli: PathBuf,
    /// The service this client started, by its process: closing the window stops it. A
    /// service that was already running when the client connected is left alone.
    pub started: Mutex<Option<u32>>,
}

pub fn service_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!(
            "The desktop client requires a local HTTP service address, for example http://127.0.0.1:23765"
        );
    }
    Ok(url)
}

impl Launcher {
    pub fn new() -> Result<Self> {
        // The address the environment names, else the running service's, else the first
        // port of the default range that has a service or nothing on it.
        let url = service_url(&acemusic::address::locate().0)?;
        let exe = std::env::current_exe()?;
        // Tauri places its external binary next to the app executable on every
        // desktop platform. Cargo's debug binaries use the same sibling layout.
        let cli = exe
            .parent()
            .context("Missing executable directory")?
            .join(if cfg!(windows) {
                "acemusic.exe"
            } else {
                "acemusic"
            });
        Ok(Self {
            progress: Mutex::new(Progress::default()),
            url,
            cli,
            started: Mutex::new(None),
        })
    }

    pub fn line(&self, text: &str) {
        let mut state = self.progress.lock().unwrap();
        state.lines.push(text.to_owned());
        if state.lines.len() > 300 {
            state.lines.remove(0);
        }
    }

    pub fn probe(&self) -> Result<bool> {
        // Whether anything listens is asked first and briefly: Windows takes about two
        // seconds to refuse a closed local port, which is not a service that hangs.
        let listening = self
            .url
            .socket_addrs(|| None)
            .unwrap_or_default()
            .iter()
            .any(|address| {
                std::net::TcpStream::connect_timeout(address, Duration::from_secs(1)).is_ok()
            });
        if !listening {
            return Ok(false);
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .proxy(None)
            .build()
            .into();
        match agent.get(self.url.join("api/identity")?.as_str()).call() {
            Ok(mut response) => {
                let identity: Value = response.body_mut().read_json()?;
                // Recognition is by identity, never by readiness: a client-only
                // service reports a readiness state no enumeration would know, and
                // refusing it stranded the app with a perfectly good service running.
                if identity["service"].as_str() != Some("acemusic") {
                    bail!("The selected port is occupied by an unrecognized service");
                }
                Ok(true)
            }
            Err(ureq::Error::Io(error))
                if error.kind() == std::io::ErrorKind::ConnectionRefused =>
            {
                Ok(false)
            }
            Err(error) => Err(error).context("Could not check the local music service"),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.cli);
        command.env("ACEMUSIC_HOST", self.url.as_str());
        acemusic::runtime::quiet_console(&mut command);
        command
    }

    pub fn start(self: &Arc<Self>) {
        {
            let mut state = self.progress.lock().unwrap();
            if state.busy {
                return;
            }
            *state = Progress {
                busy: true,
                ..Progress::default()
            };
        }
        let launcher = Arc::clone(self);
        thread::spawn(move || {
            if let Err(error) = launcher.prepare() {
                launcher.progress.lock().unwrap().error = Some(format!("{error:#}"));
            }
            launcher.progress.lock().unwrap().busy = false;
        });
    }

    fn prepare(self: &Arc<Self>) -> Result<()> {
        if self.probe()? {
            self.line("Connected to the running service; reusing its models.");
            self.progress.lock().unwrap().ready = true;
            return Ok(());
        }
        if !self.cli.is_file() {
            bail!("Missing bundled acemusic program. Build the CLI before the desktop client.");
        }
        let python = acemusic::runtime::prepare_for_launch(|line| self.line(line))?;
        self.line("Starting the resident service…");
        let mut command = self.command();
        if let Some(python) = python {
            acemusic::runtime::isolate(&mut command);
            command.env("ACEMUSIC_PYTHON", python);
        }
        command.args(["service", "start"]);
        // Keep streaming the existing CLI diagnostics. As soon as HTTP is ready,
        // open the music page; its existing UI displays warmup or model-path errors.
        let launcher = Arc::clone(self);
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = acemusic::runtime::run(&mut command, &mut |line| launcher.line(line));
            let _ = sender.send(result);
        });
        loop {
            if self.probe()? {
                self.mark_started();
                self.progress.lock().unwrap().ready = true;
                return Ok(());
            }
            match receiver.recv_timeout(Duration::from_millis(300)) {
                Ok(result) => {
                    result?;
                    if !self.probe()? {
                        bail!("Service start finished but no service is reachable");
                    }
                    self.mark_started();
                    self.progress.lock().unwrap().ready = true;
                    return Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Remember the service this client has just started, as the process it announced.
    fn mark_started(&self) {
        *self.started.lock().unwrap() = acemusic::address::announced_pid();
    }

    /// Whether closing the window should stop the service: this client started it, and the
    /// service announced now is still that one, not one started since by another client.
    pub fn owns_service(&self) -> bool {
        let started = *self.started.lock().unwrap();
        started.is_some() && started == acemusic::address::announced_pid()
    }

    /// Stop a running service, then set up and start again: saved launch choices and a
    /// new models folder take effect only when the service starts.
    pub fn restart(self: &Arc<Self>) {
        {
            let mut state = self.progress.lock().unwrap();
            if state.busy {
                return;
            }
            *state = Progress {
                busy: true,
                ..Progress::default()
            };
        }
        let launcher = Arc::clone(self);
        thread::spawn(move || {
            let result = (|| {
                if launcher.probe()? {
                    launcher.line("Stopping the running service to apply the new setup…");
                    launcher.stop()?;
                }
                launcher.prepare()
            })();
            if let Err(error) = result {
                launcher.progress.lock().unwrap().error = Some(format!("{error:#}"));
            }
            launcher.progress.lock().unwrap().busy = false;
        });
    }

    pub fn stop(&self) -> Result<()> {
        // The CLI owns graceful shutdown, its timeout and worker cleanup.
        // Do not kill a process by PID or stop a song instead of the service.
        acemusic::runtime::run(self.command().args(["service", "stop"]), &mut |line| {
            self.line(line)
        })
    }
}

/// What the setup page shows first: the computer, the configuration recommended for it,
/// what is saved, and what the saved models folder holds.
pub fn onboarding(running: bool) -> Value {
    let hardware = acemusic::hardware::detect();
    let recommended = acemusic::plan::recommend(&hardware);
    let settings = acemusic::settings::read();
    let models = settings["models"].as_str().map(|folder| {
        // MLX takes its width from the page, not from a saved precision: the inspection
        // reports its folders (`lm`, `lm-mlx-4bit`, ...) without a wanted one.
        let mlx = recommended
            .as_ref()
            .is_some_and(|plan| plan.runtime == acemusic::plan::Runtime::Mlx);
        let wanted = settings["launch"]["precision"]
            .as_str()
            .and_then(acemusic::plan::Precision::parse)
            .or(recommended.as_ref().map(|plan| plan.precision))
            .filter(|_| !mlx);
        acemusic::models::inspect(std::path::Path::new(folder), wanted)
    });
    serde_json::json!({
        "running": running,
        "hardware": hardware,
        "recommended": recommended,
        // Where the service would put models when nothing is saved: the setup page
        // offers it instead of an empty field, so a copy has somewhere to go.
        "default_models": default_models_folder(),
        "settings": {
            "models": settings["models"],
            "launch": settings["launch"],
            "onboarded": settings["onboarded"] == true,
            "language": settings[crate::menu_text::SETTING],
        },
        "models": models,
    })
}

/// The models folder the service would use when nothing is saved — the same
/// resolution the service applies, so the setup field and the daemon agree.
fn default_models_folder() -> String {
    let base = std::env::var("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_default();
            std::path::PathBuf::from(home).join(".local/share")
        });
    base.join("acemusic")
        .join("models")
        .to_string_lossy()
        .into_owned()
}

pub use acemusic::settings::checked_launch;

/// Save what the setup page chose and mark setup as done.
pub fn save_setup(models: Option<&str>, launch: &Value, client: Option<&Value>) -> Result<()> {
    let mut values = serde_json::json!({"launch": checked_launch(launch)?, "onboarded": true});
    if let Some(folder) = models.filter(|text| !text.trim().is_empty()) {
        let folder = std::path::absolute(folder.trim())?;
        if !folder.is_dir() {
            bail!("No folder at {}", folder.display());
        }
        values["models"] = folder.to_string_lossy().into_owned().into();
    }
    // Client-only mode: the app and library stay on this Mac; models and generation
    // live on the paired node. The token travels with the node, because the main app
    // needs it to reach the node and setup is where pairing happened.
    if let Some(node) = client {
        let source = node.get("source").and_then(Value::as_str).unwrap_or("").trim();
        if source.is_empty() {
            bail!("Client-only mode needs the node's address");
        }
        values["client_only"] = serde_json::json!(true);
        values["client_node"] = serde_json::json!({
            "source": source,
            "name": node.get("name").and_then(Value::as_str).unwrap_or(""),
            "id": node.get("id").and_then(Value::as_str).unwrap_or(""),
            "token": node.get("token").and_then(Value::as_str).unwrap_or(""),
        });
    }
    Ok(acemusic::settings::merge(&values)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_choices_are_checked_before_saving() {
        use serde_json::json;
        assert_eq!(checked_launch(&json!({})).unwrap(), json!({"mode": "auto"}));
        // Fields sent with "auto" are dropped: the recommendation applies.
        assert_eq!(
            checked_launch(&json!({"mode": "auto", "staged": true})).unwrap(),
            json!({"mode": "auto"})
        );
        // The audio window is a node choice kept in every mode, like core depth.
        assert_eq!(
            checked_launch(&json!({"mode": "auto", "fixed_window": false})).unwrap(),
            json!({"mode": "auto", "fixed_window": false})
        );
        let manual =
            json!({"mode": "manual", "precision": "int4", "staged": true, "split_vocab": false});
        assert_eq!(checked_launch(&manual).unwrap(), manual);
        for bad in [
            json!({"mode": "sometimes"}),
            json!({"mode": "manual", "precision": "int3"}),
            json!({"mode": "manual", "staged": "yes"}),
            json!({"mode": "auto", "fixed_window": "yes"}),
            json!({"mode": "manual", "audio_vram_gib": -1}),
            json!({"mode": "manual", "colour": "blue"}),
            json!([1]),
        ] {
            assert!(checked_launch(&bad).is_err(), "{bad}");
        }
    }
    use std::io::{Read, Write};

    fn fixture(body: &'static str) -> Arc<Launcher> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            // The probe first connects and leaves without a request, then asks.
            let mut request = [0; 2048];
            let mut stream = loop {
                let (mut stream, _) = listener.accept().unwrap();
                if stream.read(&mut request).unwrap() > 0 {
                    break stream;
                }
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        Arc::new(Launcher {
            progress: Mutex::new(Progress::default()),
            url: format!("http://{address}/").parse().unwrap(),
            // If prepare tries setup or launching another service, it must fail.
            cli: PathBuf::from("/missing-fixture-cli"),
            started: Mutex::new(None),
        })
    }

    #[test]
    fn reuses_a_warming_service_without_installing_or_starting_another() {
        let launcher = fixture(r#"{"service":"acemusic","readiness":"warming"}"#);
        launcher.prepare().unwrap();
        assert!(launcher.progress.lock().unwrap().ready);
        // A service found running belongs to whoever started it: closing leaves it alone.
        assert!(launcher.started.lock().unwrap().is_none());
        assert!(!launcher.owns_service());
    }

    #[test]
    fn a_client_only_service_is_recognized_and_reused() {
        // Regression: the probe used to recognize a service by its readiness value,
        // and a client-only service's "client" readiness made a perfectly good
        // running service look unrecognized — the app refused to reuse it.
        let launcher = fixture(r#"{"service":"acemusic","readiness":"client"}"#);
        launcher.prepare().unwrap();
        assert!(launcher.progress.lock().unwrap().ready);
        assert!(launcher.started.lock().unwrap().is_none());
        assert!(!launcher.owns_service());
    }

    #[test]
    fn a_closed_port_is_no_service_rather_than_an_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let launcher = Launcher {
            progress: Mutex::new(Progress::default()),
            url: format!("http://{address}/").parse().unwrap(),
            cli: PathBuf::from("/missing-fixture-cli"),
            started: Mutex::new(None),
        };
        assert!(!launcher.probe().unwrap());
    }

    #[test]
    fn occupied_non_music_service_is_an_error() {
        let launcher = fixture(r#"{"status":"ok"}"#);
        assert!(
            launcher
                .prepare()
                .unwrap_err()
                .to_string()
                .contains("unrecognized")
        );
        assert!(!launcher.progress.lock().unwrap().ready);
    }

    #[test]
    fn desktop_only_loads_loopback_service_origins() {
        assert!(service_url("http://127.0.0.1:23765").is_ok());
        assert!(service_url("http://localhost:23765/").is_ok());
        for value in [
            "https://example.com",
            "http://127.0.0.1.evil.test",
            "file:///etc/passwd",
            "http://localhost:23765/other",
            "http://user@localhost:23765",
        ] {
            assert!(service_url(value).is_err(), "{value}");
        }
    }
}
