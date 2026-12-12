//! Where the local service listens, for the service, its clients and the desktop launcher.
//!
//! The service has a default port, but another program may hold it. A service that was
//! given no port takes the first free one of a small range and writes the address to a
//! state file; clients read that file, so nobody has to know which port it became.
use serde_json::{Value, json};
use std::{env, fs, net::TcpListener, path::PathBuf, time::Duration};

/// Unassigned at IANA and outside the ranges operating systems hand out to clients.
pub const DEFAULT_PORT: u16 = 23765;
/// How many ports from the default one a service without a given port may try.
pub const PORT_SPAN: u16 = 20;

pub fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

pub fn home() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The folder of settings.json and service.log.
pub fn config_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("acemusic")
}

fn state_path() -> PathBuf {
    config_dir().join("service.json")
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // kill takes zero and negative numbers as process groups, never as one process.
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // Signal 0 checks existence; a process of another user answers EPERM and exists.
    let answered = unsafe { libc::kill(pid, 0) } == 0;
    answered || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let known = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        known && code == STILL_ACTIVE as u32
    }
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// The process of the running service that announced itself, if it still exists.
pub fn announced_pid() -> Option<u32> {
    let state: Value = serde_json::from_slice(&fs::read(state_path()).ok()?).ok()?;
    let pid = u32::try_from(state["pid"].as_u64()?).ok()?;
    process_alive(pid).then_some(pid)
}

/// The address a running service announced, if its process still exists.
pub fn announced() -> Option<String> {
    let state: Value = serde_json::from_slice(&fs::read(state_path()).ok()?).ok()?;
    let pid = u32::try_from(state["pid"].as_u64()?).ok()?;
    process_alive(pid).then(|| state["url"].as_str().map(str::to_string))?
}

/// Called by the service once it holds its port.
pub fn announce(port: u16) -> std::io::Result<()> {
    let path = state_path();
    fs::create_dir_all(path.parent().expect("the state file has a folder"))?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(
        &temporary,
        serde_json::to_vec(&json!({"url": url(port), "port": port, "pid": std::process::id()}))?,
    )?;
    fs::rename(temporary, path)
}

/// Called by the service when it stops; leaves another service's announcement alone.
pub fn withdraw() {
    let ours = fs::read(state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|state| state["pid"].as_u64() == Some(std::process::id() as u64));
    if ours {
        let _ = fs::remove_file(state_path());
    }
}

/// Whether an acemusic service answers at this address. Another program on the port, an
/// older acemusic without this endpoint and no listener at all are all "no".
pub fn is_acemusic(address: &str) -> bool {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(2)))
        .build()
        .into();
    agent
        .get(format!("{}/api/identity", address.trim_end_matches('/')))
        .call()
        .ok()
        .filter(|response| response.status().is_success())
        .and_then(|mut response| response.body_mut().read_json::<Value>().ok())
        .is_some_and(|reply| reply["service"] == "acemusic")
}

pub fn port_is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// What a port of the range holds, seen from a client that wants a service.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// An acemusic service is there.
    Service(u16),
    /// Nothing listens; a service can be started there.
    Free(u16),
}

/// The first port of the range that has an acemusic service or nothing at all. `free`
/// and `ours` are the two probes, passed in so the walk can be tested.
pub fn first_usable(free: impl Fn(u16) -> bool, ours: impl Fn(u16) -> bool) -> Option<Found> {
    (DEFAULT_PORT..DEFAULT_PORT + PORT_SPAN).find_map(|port| {
        if free(port) {
            Some(Found::Free(port))
        } else if ours(port) {
            Some(Found::Service(port))
        } else {
            None
        }
    })
}

/// The explicit address of the environment, if any.
pub fn from_environment() -> Option<String> {
    env::var("ACEMUSIC_HOST")
        .ok()
        .filter(|text| !text.is_empty())
}

/// The address a client talks to: the one the environment names, else the running
/// service's, else the first port of the range with a service or with nothing on it.
/// The flag says whether the user chose the address.
pub fn locate() -> (String, bool) {
    if let Some(explicit) = from_environment() {
        return (explicit, true);
    }
    if let Some(running) = announced() {
        return (running, false);
    }
    let port = match first_usable(port_is_free, |port| is_acemusic(&url(port))) {
        Some(Found::Service(port) | Found::Free(port)) => port,
        // Every port of the range is held by something else; the start will say so.
        None => DEFAULT_PORT,
    };
    (url(port), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_port_is_taken_when_free() {
        assert_eq!(
            first_usable(|_| true, |_| false),
            Some(Found::Free(DEFAULT_PORT))
        );
    }

    #[test]
    fn another_programs_port_is_passed_over() {
        // The default port is held by something that is not acemusic.
        let free = |port: u16| port != DEFAULT_PORT;
        assert_eq!(
            first_usable(free, |_| false),
            Some(Found::Free(DEFAULT_PORT + 1))
        );
    }

    #[test]
    fn a_running_service_is_found_behind_another_program() {
        let free = |port: u16| port > DEFAULT_PORT + 1;
        let ours = |port: u16| port == DEFAULT_PORT + 1;
        assert_eq!(
            first_usable(free, ours),
            Some(Found::Service(DEFAULT_PORT + 1))
        );
    }

    #[test]
    fn a_full_range_gives_nothing() {
        assert_eq!(first_usable(|_| false, |_| false), None);
    }

    #[test]
    fn this_process_is_alive_and_a_made_up_one_is_not() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(u32::MAX - 7));
    }
}
