//! LAN presence: two layers that let ACE Music nodes on the same local network find
//! each other — a UDP beacon (multicast group plus local-subnet broadcast on a
//! well-known port), and a subnet scan that sweeps the service port range over TCP
//! and identity-probes what answers. The scan is the layer that survives routers
//! filtering multicast and broadcast; the beacon is the fast, quiet layer on top.
//!
//! Announcements carry the node's name, port, memory and version — no secrets — and
//! seeing a peer grants nothing: copying models or generating on another node are
//! separate, user-initiated steps over that peer's HTTP API. Presence is off when
//! settings say `"lan_discovery": false`; the service never depends on it.
//!
//! macOS 15 asks the user once before an app may talk on the local network; that
//! prompt is the consent moment for this feature.

use crate::hardware::Hardware;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// Administratively scoped group (RFC 2365), reserved for local organization traffic;
/// routers do not forward it, so presence never leaves the LAN.
pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 37, 11);
/// The beacon's port sits one past the default service port; every node uses the
/// well-known port (see `beacon_port`) whatever its own HTTP port became.
pub const PORT_OFFSET: u16 = 1;
/// How often a node announces itself.
const HELLO_EVERY: Duration = Duration::from_secs(5);
/// A peer that stops answering for this long is gone — long enough that the scan's
/// slower heartbeat, and a busy machine's missed hellos, never drop a real peer.
const PEER_TTL: Duration = Duration::from_secs(30);
/// How often the subnet scan sweeps, and how hard: workers, connect timeout and the
/// identity probe's allowance.
const SCAN_EVERY: Duration = Duration::from_secs(10);
const SCAN_WORKERS: usize = 24;
const SCAN_TIMEOUT: Duration = Duration::from_millis(200);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// The receive loop wakes at least this often to send its hello.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Hellos are small; anything larger is not one of ours and is dropped unread.
const MAX_HELLO: usize = 2048;
const GIB: u64 = 1024 * 1024 * 1024;

/// The beacon's well-known port: every node announces and listens here whatever its
/// own HTTP port became, so nodes that fell back to different ports still meet.
pub fn beacon_port() -> u16 {
    crate::address::DEFAULT_PORT + PORT_OFFSET
}

/// What this node tells the network about itself.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub port: u16,
    pub mem_gib: u64,
    pub ver: String,
    /// Whether this node's API also listens on the local network, so peers may reach
    /// it with its token (model copies, remote generation).
    pub lan: bool,
}

/// A peer heard on the network, with when it was last heard.
#[derive(Debug, Clone)]
struct Peer {
    id: String,
    name: String,
    address: String,
    port: u16,
    mem_gib: u64,
    ver: String,
    lan: bool,
    first_seen: Instant,
    last_seen: Instant,
}

/// The node and the peer table. All logic lives here as pure functions of time, so it
/// is tested without a network; the beacon thread only feeds it packets.
pub struct Lan {
    node: Node,
    peers: Mutex<HashMap<String, Peer>>,
}

impl Lan {
    pub fn new(node: Node) -> Self {
        Self {
            node,
            peers: Mutex::new(HashMap::new()),
        }
    }

    /// Record a hello packet from `address`. False when the packet is not a peer
    /// hello worth keeping: malformed, a protocol version this does not speak, or
    /// this very node (a second service on the same machine still counts as a peer).
    pub fn note(&self, hello: &Value, address: &str, now: Instant) -> bool {
        if hello.get("v").and_then(Value::as_u64) != Some(1) {
            return false;
        }
        let Some(id) = hello.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
        else {
            return false;
        };
        if id == self.node.id {
            return false;
        }
        let name = hello
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("peer")
            .to_string();
        let port =
            u16::try_from(hello.get("port").and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0);
        let mem_gib = hello.get("mem_gib").and_then(Value::as_u64).unwrap_or(0);
        let ver = hello.get("ver").and_then(Value::as_str).unwrap_or("").to_string();
        let lan = hello.get("lan").and_then(Value::as_bool).unwrap_or(false);
        let mut peers = self.peers.lock().unwrap();
        match peers.get_mut(id) {
            Some(peer) => {
                // A node that moved keeps its first sighting; its address is fresh.
                peer.name = name;
                peer.address = address.to_string();
                peer.port = port;
                peer.mem_gib = mem_gib;
                peer.ver = ver;
                peer.lan = lan;
                peer.last_seen = now;
            }
            None => {
                peers.insert(
                    id.to_string(),
                    Peer {
                        id: id.to_string(),
                        name,
                        address: address.to_string(),
                        port,
                        mem_gib,
                        ver,
                        lan,
                        first_seen: now,
                        last_seen: now,
                    },
                );
            }
        }
        true
    }

    /// Record a peer the subnet scan found: an identity, not a hello — its memory is
    /// unknown until it announces, and a beacon peer with the same id keeps its facts.
    #[allow(clippy::too_many_arguments)]
    pub fn note_scanned(
        &self,
        id: &str,
        name: &str,
        address: &str,
        port: u16,
        ver: &str,
        lan: bool,
        now: Instant,
    ) {
        if id.is_empty() || id == self.node.id {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        match peers.get_mut(id) {
            Some(peer) => {
                peer.name = name.to_string();
                peer.address = address.to_string();
                peer.port = port;
                peer.ver = ver.to_string();
                peer.lan = lan;
                peer.last_seen = now;
            }
            None => {
                peers.insert(
                    id.to_string(),
                    Peer {
                        id: id.to_string(),
                        name: name.to_string(),
                        address: address.to_string(),
                        port,
                        mem_gib: 0,
                        ver: ver.to_string(),
                        lan,
                        first_seen: now,
                        last_seen: now,
                    },
                );
            }
        }
    }

    /// Peers seen within the TTL, sorted by name, with how long each has been seen.
    pub fn view(&self, now: Instant) -> Vec<Value> {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|_, peer| now.saturating_duration_since(peer.last_seen) < PEER_TTL);
        let mut entries: Vec<Peer> = peers.values().cloned().collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        entries
            .iter()
            .map(|peer| {
                json!({
                    "id": peer.id,
                    "name": peer.name,
                    "address": peer.address,
                    "port": peer.port,
                    "mem_gib": peer.mem_gib,
                    "ver": peer.ver,
                    "lan": peer.lan,
                    "seen_secs": now.saturating_duration_since(peer.first_seen).as_secs(),
                })
            })
            .collect()
    }

    pub fn list(&self) -> Vec<Value> {
        self.view(Instant::now())
    }

    /// This node's own view, as the API reports it.
    pub fn self_view(&self) -> Value {
        json!({
            "id": self.node.id,
            "name": self.node.name,
            "port": self.node.port,
            "mem_gib": self.node.mem_gib,
            "ver": self.node.ver,
            "lan": self.node.lan,
        })
    }
}

fn hello(node: &Node) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "v": 1,
        "id": node.id,
        "name": node.name,
        "port": node.port,
        "mem_gib": node.mem_gib,
        "ver": node.ver,
        "lan": node.lan,
    }))
    .unwrap_or_default()
}

/// Parse one received packet and feed the table. The bytes are untrusted: anything
/// malformed is dropped, never answered.
fn ingest(lan: &Lan, bytes: &[u8], address: &str, now: Instant) -> bool {
    let Ok(hello) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    lan.note(&hello, address, now)
}

/// The persisted node id inside `dir`: a stable UUID, created on first use, so peers
/// keep their identity across restarts.
pub fn node_id_in(dir: &Path) -> Result<String> {
    let path = dir.join("node_id");
    if let Ok(text) = fs::read_to_string(&path) {
        let text = text.trim();
        if !text.is_empty() {
            return Ok(text.to_string());
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    fs::create_dir_all(dir)?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, &id)?;
    fs::rename(&temporary, &path)?;
    Ok(id)
}

pub fn node_id() -> Result<String> {
    node_id_in(&crate::address::config_dir())
}

/// The machine's name, for the node name the beacon announces.
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // gethostname fills at most the buffer and returns 0 on success.
        let answered =
            unsafe { libc::gethostname(buffer.as_mut_ptr() as *mut libc::c_char, buffer.len()) };
        if answered == 0 {
            let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
            let text = String::from_utf8_lossy(&buffer[..end]).trim().to_string();
            if !text.is_empty() {
                return text;
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(name) = std::env::var("COMPUTERNAME").filter(|name| !name.is_empty()) {
            return name;
        }
    }
    "ace-music".to_string()
}

/// What this node announces: the persisted id (a fresh random one when the config
/// folder refuses a write, so discovery still works for this run), the settings name
/// override or the machine name, the service port and the installed memory.
pub fn node(port: u16, hardware: &Hardware, saved: &Value) -> Node {
    let id = node_id().unwrap_or_else(|error| {
        eprintln!("LAN presence: cannot persist a node id ({error}); using a temporary one");
        uuid::Uuid::new_v4().to_string()
    });
    let name =
        match saved.get("node_name").and_then(Value::as_str).map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => hostname(),
        };
    Node {
        id,
        name,
        port,
        mem_gib: hardware.ram_bytes.unwrap_or(0) / GIB,
        ver: env!("CARGO_PKG_VERSION").to_string(),
        lan: saved.get("lan_listen").and_then(Value::as_bool).unwrap_or(false),
    }
}

/// The node's stable id and name, for the identity probe the subnet scan reads.
pub fn node_identity() -> (String, String) {
    let id = node_id().unwrap_or_else(|_| fresh_token());
    (id, hostname())
}

/// A fresh pairing token for the local-network listener.
pub fn fresh_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Manual peers from settings: nodes the user named by address when discovery cannot
/// reach them. They appear beside beacon peers, under a "manual:" id whose pairing
/// token lives in the same store; a beacon peer at the same address supersedes the
/// manual entry, because a heard node proves more than a typed one.
pub fn merge_manual(peers: Vec<Value>, saved: &Value) -> Vec<Value> {
    let Some(list) = saved.get("manual_peers").and_then(Value::as_array) else {
        return peers;
    };
    let mut merged = peers;
    for entry in list {
        let Some(address) = entry.get("address").and_then(Value::as_str) else {
            continue;
        };
        let port = entry
            .get("port")
            .and_then(Value::as_u64)
            .filter(|port| *port > 0)
            .unwrap_or(crate::address::DEFAULT_PORT as u64);
        let covered = merged
            .iter()
            .any(|peer| peer["address"] == address && peer["port"] == port);
        if covered {
            continue;
        }
        let id = format!("manual:{address}:{port}");
        merged.push(json!({
            "id": id,
            "name": entry.get("name").and_then(Value::as_str).unwrap_or(address),
            "address": address,
            "port": port,
            "mem_gib": 0,
            "ver": "",
            "lan": true,
            "manual": true,
            "seen_secs": 0,
        }));
    }
    merged
}

/// Check a manual-peer entry: a bare host (no scheme, no slashes), a port in the
/// registered range or the default, and an optional short name.
pub fn checked_manual(data: &Value) -> Result<Value, String> {
    let address = data
        .get("address")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if address.is_empty()
        || address.len() > 253
        || !address.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err("address must be a host name or IP".into());
    }
    let port = match data.get("port").filter(|value| !value.is_null()) {
        None => crate::address::DEFAULT_PORT as u64,
        Some(value) => value
            .as_u64()
            .filter(|port| (1024..=65535).contains(port))
            .ok_or("port must be between 1024 and 65535")?,
    };
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(64)
        .collect::<String>();
    Ok(json!({"address": address, "port": port, "name": name}))
}

/// The machine's non-loopback IPv4 subnets: address and netmask of every usable
/// interface. The scan is a no-op where getifaddrs is not used; the beacon carries
/// presence there.
#[cfg(unix)]
fn subnets() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut current = head;
        while !current.is_null() {
            let entry = &*current;
            let (addr, mask) = (entry.ifa_addr, entry.ifa_netmask);
            if !addr.is_null()
                && !mask.is_null()
                && (*addr).sa_family as i32 == libc::AF_INET
            {
                let sin = addr as *const libc::sockaddr_in;
                let mask_sin = mask as *const libc::sockaddr_in;
                let ip = Ipv4Addr::from(u32::from_be((*sin).sin_addr.s_addr));
                // BSD keeps a netmask in sin_addr; Linux has a sin_mask field.
                #[cfg(target_os = "linux")]
                let mask_raw = (*mask_sin).sin_mask.s_addr;
                #[cfg(not(target_os = "linux"))]
                let mask_raw = (*mask_sin).sin_addr.s_addr;
                let netmask = Ipv4Addr::from(u32::from_be(mask_raw));
                // The loopback test below also drops the loopback interface.
                if !ip.is_loopback() {
                    out.push((ip, netmask));
                }
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out
}

#[cfg(not(unix))]
fn subnets() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    Vec::new()
}

/// The scannable hosts of a subnet: everything between the network and broadcast
/// address, capped so a wide mask cannot turn discovery into a storm.
fn hosts_between(addr: Ipv4Addr, mask: Ipv4Addr) -> Vec<Ipv4Addr> {
    let network = u32::from(addr) & u32::from(mask);
    let broadcast = network | !u32::from(mask);
    let mut hosts = Vec::new();
    let mut value = network + 1;
    while value < broadcast && hosts.len() < 4096 {
        hosts.push(Ipv4Addr::from(value));
        value += 1;
    }
    hosts
}

fn scan_loop(table: &Arc<Lan>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(PROBE_TIMEOUT))
        .build()
        .into();
    loop {
        sweep(table, &agent);
        std::thread::sleep(SCAN_EVERY);
    }
}

/// One sweep: every host of every local subnet, across the service port range, in
/// parallel; whatever answers with an acemusic identity becomes a peer.
fn sweep(table: &Arc<Lan>, agent: &ureq::Agent) {
    let mut hosts: Vec<Ipv4Addr> = Vec::new();
    for (addr, mask) in subnets() {
        hosts.extend(hosts_between(addr, mask));
    }
    hosts.dedup();
    if hosts.is_empty() {
        return;
    }
    let queue = Arc::new(Mutex::new(hosts.into_iter().collect::<VecDeque<_>>()));
    std::thread::scope(|scope| {
        for _ in 0..SCAN_WORKERS {
            scope.spawn(|| {
                loop {
                    let host = queue.lock().unwrap().pop_front();
                    let Some(host) = host else { return };
                    probe_host(host, table, agent);
                }
            });
        }
    });
}

fn probe_host(host: Ipv4Addr, table: &Arc<Lan>, agent: &ureq::Agent) {
    let range = crate::address::DEFAULT_PORT..crate::address::DEFAULT_PORT + crate::address::PORT_SPAN;
    for port in range {
        let addr = SocketAddr::from((host, port));
        match TcpStream::connect_timeout(&addr, SCAN_TIMEOUT) {
            Ok(stream) => {
                drop(stream);
                if let Some((id, name, ver, share)) = probe_identity(&addr, agent) {
                    table.note_scanned(
                        &id,
                        &name,
                        &host.to_string(),
                        port,
                        &ver,
                        share,
                        Instant::now(),
                    );
                }
                return;
            }
            // A filtered host eats the timeout; its other ports would too.
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return,
            Err(_) => continue,
        }
    }
}

fn probe_identity(
    addr: &SocketAddr,
    agent: &ureq::Agent,
) -> Option<(String, String, String, bool)> {
    let response = agent
        .get(&format!("http://{addr}/api/identity"))
        .call()
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    let mut body = response.into_body();
    let value: Value = serde_json::from_reader(body.as_reader()).ok()?;
    if value["service"].as_str() != Some("acemusic") {
        return None;
    }
    Some((
        value["id"].as_str()?.to_string(),
        value["name"].as_str().unwrap_or("").to_string(),
        value["version"].as_str().unwrap_or("").to_string(),
        value["share"].as_bool().unwrap_or(false),
    ))
}

/// Whether a request from `remote_loopback` may reach the API. Loopback clients are
/// the machine's own UI and CLI and never need a token; a request from elsewhere on
/// the network must present the node's token. With no token set, remote requests are
/// refused — the listener is fail-closed.
pub fn authorized(remote_loopback: bool, presented: Option<&str>, expected: Option<&str>) -> bool {
    if remote_loopback {
        return true;
    }
    let Some(expected) = expected.filter(|token| !token.is_empty()) else {
        return false;
    };
    let Some(presented) = presented else {
        return false;
    };
    token_equals(presented, expected)
}

/// String equality that does not stop at the first differing byte, so comparing a
/// token leaks neither its length nor its content through timing.
fn token_equals(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    let mut difference = a.len() ^ b.len();
    for (x, y) in a.iter().zip(b.iter()) {
        difference |= usize::from(x ^ y);
    }
    difference == 0
}

static SHARED: OnceLock<Arc<Lan>> = OnceLock::new();

/// The peer table of the running service, when LAN presence is on.
pub fn shared() -> Option<Arc<Lan>> {
    SHARED.get().cloned()
}

/// Announce `node` on the local network and keep the peer table alive: the UDP beacon
/// when its well-known port is free, and the subnet scan always — the scan is the
/// layer that survives routers filtering multicast and broadcast, and a beacon port
/// already held by another local presence (the setup page's, say) is fine.
pub fn spawn(node: Node) -> Option<Arc<Lan>> {
    let lan = Arc::new(Lan::new(node));
    let port = beacon_port();
    let packet = hello(&lan.node);
    let socket = UdpSocket::bind(("0.0.0.0", port))
        .and_then(|socket| {
            socket.set_broadcast(true)?;
            socket.set_read_timeout(Some(READ_TIMEOUT))?;
            socket.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)?;
            Ok(socket)
        })
        .ok()
        .filter(|_| !packet.is_empty());
    if let Some(socket) = socket {
        let destination = (GROUP, port);
        // Some routers and Wi-Fi access points filter multicast; the local-subnet
        // broadcast carries the same hello to the whole segment. Both obey the
        // same local-network permission, and neither is answered by anything that
        // is not an ACE Music node.
        let broadcast = (Ipv4Addr::BROADCAST, port);
        let _ = socket.send_to(&packet, destination);
        let _ = socket.send_to(&packet, broadcast);
        let table = Arc::clone(&lan);
        std::thread::Builder::new()
            .name("lan-beacon".into())
            .spawn(move || {
                let mut buffer = [0u8; MAX_HELLO];
                let mut last_hello = Instant::now();
                loop {
                    match socket.recv_from(&mut buffer) {
                        Ok((size, source)) => {
                            ingest(
                                &table,
                                &buffer[..size],
                                &source.ip().to_string(),
                                Instant::now(),
                            );
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                        // The socket is gone; the scan keeps presence alive.
                        Err(_) => break,
                    }
                    if last_hello.elapsed() >= HELLO_EVERY {
                        // A missed hello only delays discovery; the next one follows.
                        let _ = socket.send_to(&packet, destination);
                        let _ = socket.send_to(&packet, broadcast);
                        last_hello = Instant::now();
                    }
                }
            })
            .ok();
    }
    let table = Arc::clone(&lan);
    std::thread::Builder::new()
        .name("lan-scan".into())
        .spawn(move || scan_loop(&table))
        .ok();
    let _ = SHARED.set(Arc::clone(&lan));
    Some(lan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_node() -> Node {
        Node {
            id: "self".into(),
            name: "this node".into(),
            port: 23765,
            mem_gib: 64,
            ver: "0.1.0".into(),
            lan: false,
        }
    }

    fn listener_node() -> Node {
        Node {
            id: "listener".into(),
            name: "listener".into(),
            port: 1,
            mem_gib: 1,
            ver: "0.1.0".into(),
            lan: false,
        }
    }

    fn peer_hello(id: &str) -> Value {
        json!({
            "v": 1,
            "id": id,
            "name": format!("node-{id}"),
            "port": 23765,
            "mem_gib": 32,
            "ver": "0.1.0",
            "lan": true,
        })
    }

    #[test]
    fn a_peer_hello_is_recorded_with_its_address() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        assert!(lan.note(&peer_hello("peer-a"), "192.168.1.20", now));
        let peers = lan.view(now);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0]["address"], "192.168.1.20");
        assert_eq!(peers[0]["mem_gib"], 32);
        assert_eq!(peers[0]["seen_secs"], 0);
    }

    #[test]
    fn this_node_and_foreign_versions_are_not_peers() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        assert!(!lan.note(&peer_hello("self"), "192.168.1.20", now));
        assert!(!lan.note(&json!({"v": 2, "id": "x"}), "192.168.1.20", now));
        assert!(!lan.note(&json!({"v": 1}), "192.168.1.20", now));
        assert!(lan.view(now).is_empty());
    }

    #[test]
    fn a_silent_peer_leaves_after_the_ttl() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        lan.note(&peer_hello("peer-a"), "192.168.1.20", now);
        assert_eq!(lan.view(now + PEER_TTL / 2).len(), 1);
        assert!(lan.view(now + PEER_TTL + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn a_reheard_peer_keeps_its_first_sighting_and_moves_with_it() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        lan.note(&peer_hello("peer-a"), "192.168.1.20", now);
        lan.note(&peer_hello("peer-a"), "192.168.1.21", now + Duration::from_secs(5));
        let peers = lan.view(now + Duration::from_secs(5));
        assert_eq!(peers.len(), 1);
        // The address moved; the first sighting did not — seen_secs proves it.
        assert_eq!(peers[0]["address"], "192.168.1.21");
        assert_eq!(peers[0]["seen_secs"], 5);
    }

    #[test]
    fn rows_are_sorted_by_name() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        lan.note(&peer_hello("z"), "10.0.0.9", now);
        lan.note(&peer_hello("a"), "10.0.0.8", now);
        let names: Vec<String> = lan
            .view(now)
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["node-a", "node-z"]);
    }

    #[test]
    fn garbage_packets_are_dropped_silently() {
        let lan = Lan::new(test_node());
        assert!(!ingest(&lan, b"not json", "10.0.0.9", Instant::now()));
        assert!(!ingest(&lan, &[], "10.0.0.9", Instant::now()));
        assert!(lan.view(Instant::now()).is_empty());
    }

    #[test]
    fn a_hello_survives_the_wire() {
        let packet = hello(&test_node());
        let parsed: Value = serde_json::from_slice(&packet).unwrap();
        let lan = Lan::new(listener_node());
        assert!(lan.note(&parsed, "10.0.0.9", Instant::now()));
    }

    #[test]
    fn the_node_id_is_created_once_and_stable() {
        let dir = std::env::temp_dir().join(format!("acemusic-lan-test-{}", uuid::Uuid::new_v4()));
        let first = node_id_in(&dir).unwrap();
        let second = node_id_in(&dir).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_sockets_exchange_a_hello_over_loopback() {
        // The multicast path needs a real network; the ingest path is what the beacon
        // thread runs, and it is exercised here end to end over localhost.
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender
            .send_to(&hello(&test_node()), receiver.local_addr().unwrap())
            .unwrap();
        let mut buffer = [0u8; MAX_HELLO];
        let (size, source) = receiver.recv_from(&mut buffer).unwrap();
        let lan = Lan::new(listener_node());
        assert!(ingest(
            &lan,
            &buffer[..size],
            &source.ip().to_string(),
            Instant::now()
        ));
        assert_eq!(lan.view(Instant::now()).len(), 1);
    }

    #[test]
    fn loopback_needs_no_token_and_the_network_must_have_one() {
        assert!(authorized(true, None, None));
        assert!(authorized(true, Some("anything"), Some("secret")));
        assert!(authorized(false, Some("secret"), Some("secret")));
        assert!(!authorized(false, Some("wrong"), Some("secret")));
        assert!(!authorized(false, None, Some("secret")));
        assert!(!authorized(false, Some("secret"), None));
        assert!(!authorized(false, Some("secret"), Some("")));
    }

    #[test]
    fn token_comparison_covers_length_and_every_byte() {
        assert!(token_equals("abcdef", "abcdef"));
        assert!(!token_equals("abcdef", "abcdeg"));
        assert!(!token_equals("abcdef", "abcde"));
        assert!(!token_equals("", "x"));
        assert!(token_equals("", ""));
    }

    #[test]
    fn a_fresh_token_is_a_unique_uuid() {
        let first = fresh_token();
        assert_eq!(first.len(), 36);
        assert_ne!(first, fresh_token());
    }

    #[test]
    fn the_lan_flag_of_a_peer_is_recorded_and_reported() {
        let lan = Lan::new(listener_node());
        let now = Instant::now();
        assert!(lan.note(&peer_hello("peer-a"), "192.168.1.20", now));
        let peers = lan.view(now);
        assert_eq!(peers[0]["lan"], true);
        assert_eq!(lan.self_view()["lan"], false);
    }

    #[test]
    fn manual_peers_join_the_list_and_yield_to_heard_ones() {
        let saved = json!({"manual_peers": [
            {"address": "192.168.1.20", "port": 23765, "name": "Studio"},
            {"address": "192.168.1.20", "port": 23766},
            {"address": "10.0.0.5"}
        ]});
        let heard = vec![json!({"id": "uuid-a", "address": "192.168.1.20", "port": 23765})];
        let merged = merge_manual(heard, &saved);
        // The heard node at 192.168.1.20:23765 supersedes that exact manual entry;
        // the different port and the other host still join.
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0]["id"], "uuid-a");
        assert_eq!(merged[1]["id"], "manual:192.168.1.20:23766");
        assert_eq!(merged[2]["id"], "manual:10.0.0.5:23765");
        assert_eq!(merged[2]["manual"], true);
        assert_eq!(merged[2]["lan"], true);
        assert!(merge_manual(vec![], &json!({})).is_empty());
    }

    #[test]
    fn a_manual_entry_is_checked_before_it_is_saved() {
        let ok =
            checked_manual(&json!({"address": "192.168.1.20", "port": 23780, "name": "Studio"}))
                .unwrap();
        assert_eq!(ok["address"], "192.168.1.20");
        assert_eq!(ok["port"], 23780);
        let default_port = checked_manual(&json!({"address": "mac.local"})).unwrap();
        assert_eq!(default_port["port"], 23765);
        assert!(checked_manual(&json!({"address": "http://192.168.1.20"})).is_err());
        assert!(checked_manual(&json!({"address": "192.168.1.20:23765"})).is_err());
        assert!(checked_manual(&json!({"address": ""})).is_err());
        assert!(checked_manual(&json!({"address": "mac.local", "port": 80})).is_err());
        assert!(checked_manual(&json!({"address": "mac.local", "port": "x"})).is_err());
    }

    #[test]
    fn the_scan_sweeps_hosts_between_network_and_broadcast() {
        let hosts =
            hosts_between(Ipv4Addr::new(192, 168, 1, 23), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(192, 168, 1, 254));
        let wide = hosts_between(Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(255, 0, 0, 0));
        assert_eq!(wide.len(), 4096, "a wide mask is capped");
    }

    #[test]
    fn the_beacon_port_is_well_known() {
        assert_eq!(beacon_port(), 23766);
    }

    #[test]
    fn a_scanned_peer_joins_and_matches_a_beacon_peer_by_id() {
        let lan = Lan::new(test_node());
        let now = Instant::now();
        lan.note(&peer_hello("peer-a"), "192.168.1.20", now);
        assert_eq!(lan.view(now)[0]["mem_gib"], 32);
        // The scan meets the same node: its id matches, memory stays what the hello said.
        lan.note_scanned(
            "peer-a",
            "node-peer-a",
            "192.168.1.20",
            23765,
            "0.11.2",
            true,
            now + Duration::from_secs(5),
        );
        let peers = lan.view(now + Duration::from_secs(5));
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0]["mem_gib"], 32);
        assert_eq!(peers[0]["lan"], true);
        // This very node never becomes its own peer.
        lan.note_scanned("self", "me", "192.168.1.23", 23765, "0.11.2", true, now);
        assert_eq!(lan.view(now).len(), 1);
    }
}