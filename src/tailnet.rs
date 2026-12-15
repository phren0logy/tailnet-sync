//! The local Tailscale daemon is the identity authority. Request bodies, DNS
//! lookups and client-supplied headers are never sources of peer identity.
use std::collections::HashSet;
use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde_json::Value;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Kind;
use crate::error::require;

/// One device as the local daemon reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Device {
    /// Tailscale's stable node ID. Use it for exclusions and receipts. It
    /// changes if the device logs out and back in.
    pub id: String,
    /// The MagicDNS host label, such as `laptop`. For display only; never
    /// use it as identity.
    pub name: String,
    /// The device's single Tailscale IPv4 address.
    pub ip: IpAddr,
    /// Whether the daemon currently sees the device as online.
    pub online: bool,
}

/// A snapshot of this device and its eligible peers. Discover again
/// periodically; sessions compare every frame against a fresh daemon reply.
/// Apps may narrow `peers` (for example in tests); sessions still verify
/// every peer with the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Network {
    /// This device.
    pub me: Device,
    /// Eligible peers: the same owner's other devices, sorted by ID.
    pub peers: Vec<Device>,
    /// The stable tailnet ID. Pin it in the policy with [`Policy::pin`](crate::Policy::pin).
    pub tailnet: String,
}

impl Device {
    /// A device, for tests and app-side bookkeeping. Sessions never trust
    /// it: they verify every peer with the daemon.
    pub fn new(id: impl Into<String>, name: impl Into<String>, ip: IpAddr, online: bool) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            ip,
            online,
        }
    }
}

impl Network {
    /// A network snapshot, for tests. Sessions never trust it alone.
    pub fn new(me: Device, peers: Vec<Device>, tailnet: impl Into<String>) -> Self {
        Self {
            me,
            peers,
            tailnet: tailnet.into(),
        }
    }
}

/// Discover candidates only. Verify the actual socket peer before exchanging
/// data. Pin the stable tailnet ID with [`Policy::pin`](crate::Policy::pin)
/// so an account switch pauses sync instead of syncing with another tailnet.
/// Each call runs `tailscale status` and one `tailscale whois`: a listener
/// should refresh on a timer or after a failed connection, not for every
/// incoming connection.
/// Errors are [`TailscaleUnavailable`](ErrorKind::TailscaleUnavailable).
pub fn discover() -> crate::Result<Network> {
    discover_from(&Cli).or_kind(ErrorKind::TailscaleUnavailable)
}

/// Call with the connected socket's peer_addr().ip() on both sides. Repeat
/// discovery so an account switch, IP reassignment or removal stops the sync.
/// Fails with `UnknownPeer`, `PeerChanged`, `LocalIdentityChanged`,
/// `TailnetChanged` or `TailscaleUnavailable`.
pub fn verify(network: &Network, ip: IpAddr) -> crate::Result<Device> {
    verify_from(&Cli, network, ip).or_kind(ErrorKind::PeerChanged)
}

/// The source of identity facts. Production always uses [`Cli`]; tests
/// substitute synthetic daemon replies.
pub(crate) trait Daemon: Send + Sync {
    fn status(&self) -> Result<Value>;
    fn whois(&self, ip: IpAddr) -> Result<Value>;
}

pub(crate) struct Cli;

impl Daemon for Cli {
    fn status(&self) -> Result<Value> {
        cli(&["status", "--json"])
    }

    fn whois(&self, ip: IpAddr) -> Result<Value> {
        cli(&["whois", "--json", &ip.to_string()])
    }
}

pub(crate) fn discover_from(daemon: &dyn Daemon) -> Result<Network> {
    discover_with(&daemon.status()?, |ip| daemon.whois(ip))
}

pub(crate) fn verify_from(daemon: &dyn Daemon, network: &Network, ip: IpAddr) -> Result<Device> {
    // Refuse unknown addresses before spending daemon calls on them.
    require!(
        network.peers.iter().any(|p| p.ip == ip),
        UnknownPeer,
        "unknown socket peer"
    );
    verify_with(network, ip, &daemon.status()?, |ip| daemon.whois(ip))
}

fn cli(args: &[&str]) -> Result<Value> {
    let reply = || -> Result<Value> {
        let program = tailscale().context("cannot find the tailscale command")?;
        let stdout = run(&program, args, DAEMON_LIMIT)?;
        serde_json::from_slice(&stdout).context("invalid Tailscale reply")
    };
    reply().kind(ErrorKind::TailscaleUnavailable)
}

/// The Tailscale CLI: the first `tailscale` on `PATH`, then the standard
/// install locations. Apps started from the macOS Finder or Windows Start
/// menu often get a short `PATH` without it, and the Mac app's CLI is never
/// on `PATH` unless the user adds it.
fn tailscale() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name));
    on_path.chain(installed()).find(|path| path.is_file())
}

#[cfg(target_os = "macos")]
fn installed() -> Vec<PathBuf> {
    [
        // The Mac App Store and standalone apps.
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        // Homebrew on Apple silicon and Intel.
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
    ]
    .map(PathBuf::from)
    .into()
}

#[cfg(windows)]
fn installed() -> Vec<PathBuf> {
    std::env::var_os("ProgramFiles")
        .map(|dir| PathBuf::from(dir).join(r"Tailscale\tailscale.exe"))
        .into_iter()
        .collect()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn installed() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/usr/bin/tailscale"),
        PathBuf::from("/usr/sbin/tailscale"),
    ]
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How long one `tailscale` command may take before it is killed.
const DAEMON_LIMIT: Duration = Duration::from_secs(4);
/// The largest reply accepted from one command.
const MAX_REPLY: u64 = 16 * 1024 * 1024;

/// Run a command with a deadline, in-process, so no external `timeout`
/// command is needed. Output is read on its own thread so a large reply
/// cannot fill the pipe and stall the command. On timeout the command is
/// killed and the call fails closed.
fn run(program: impl AsRef<std::ffi::OsStr>, args: &[&str], limit: Duration) -> Result<Vec<u8>> {
    let program = program.as_ref();
    let name = program.to_string_lossy();
    let end = Instant::now() + limit;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Finder launches lack the shell context the macOS app uses to select
    // CLI mode. Otherwise it can exit successfully with a GUI message.
    #[cfg(target_os = "macos")]
    command.env("TAILSCALE_BE_CLI", "1");
    // Without this, a GUI app flashes a console window for every call.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot run {name}"))?;
    let mut stdout = child.stdout.take().context("missing command output")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = (&mut stdout)
            .take(MAX_REPLY + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = tx.send(read);
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{name} did not answer within {} s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let left = end
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let bytes = rx
        .recv_timeout(left)
        .context("command output did not finish")??;
    ensure!(bytes.len() as u64 <= MAX_REPLY, "oversized {name} reply");
    ensure!(status.success(), "Tailscale identity unavailable");
    Ok(bytes)
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("missing Tailscale {key}"))
}

fn dns(value: &str) -> String {
    value
        .strip_suffix('.')
        .unwrap_or(value)
        .to_ascii_lowercase()
}

fn label(name: &str, suffix: &str) -> Result<String> {
    let fqdn = dns(name);
    let host = fqdn
        .strip_suffix(suffix)
        .and_then(|prefix| prefix.strip_suffix('.'))
        .context("outside this tailnet")?;
    ensure!(
        !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "expected a single Tailscale host label"
    );
    Ok(host.to_owned())
}

// Tailscale omits false and zero fields, so absence must mean "unset" here.
// These flags are not enough on their own: a node shared in from another
// tailnet can carry none of them. The owner check in `device` and
// `check_identity` is what keeps other people's devices out.
fn eligible(node: &Value) -> bool {
    let unset = |v: &Value| v.is_null() || v == false;
    let zero = |v: &Value| v.is_null() || v == 0;
    let untagged = node["Tags"].is_null() || node["Tags"].as_array().is_some_and(Vec::is_empty);
    untagged
        && unset(&node["Expired"])
        && unset(&node["ShareeNode"])
        && unset(&node["Hostinfo"]["ShareeNode"])
        && unset(&node["IsSharedIn"])
        && zero(&node["AltSharerUserID"])
        && zero(&node["Sharer"])
}

/// The user who owns this device. Peers must have the same owner. Tagged
/// devices share a pseudo-user, so they are rejected by `eligible` instead.
fn owner(status: &Value) -> Result<u64> {
    status["Self"]["UserID"]
        .as_u64()
        .filter(|id| *id != 0)
        .context("missing Tailscale UserID")
}

fn device(entry: &Value, suffix: &str, owner: u64) -> Result<Device> {
    ensure!(
        entry["InNetworkMap"] == true && eligible(entry),
        "ineligible device"
    );
    ensure!(
        entry["UserID"].as_u64() == Some(owner),
        "another user's device"
    );
    let mut addresses = entry["TailscaleIPs"]
        .as_array()
        .context("missing Tailscale addresses")?
        .iter()
        .filter_map(|v| v.as_str()?.parse::<IpAddr>().ok())
        .filter(IpAddr::is_ipv4);
    let ip = addresses.next().context("no Tailscale IPv4 address")?;
    ensure!(addresses.next().is_none(), "ambiguous IPv4 identity");
    Ok(Device {
        id: field(entry, "ID")?.to_owned(),
        name: label(field(entry, "DNSName")?, suffix)?,
        ip,
        online: entry["Online"] == true,
    })
}

fn check_identity(
    reply: &Value,
    device: &Device,
    tailnet: &str,
    suffix: &str,
    owner: u64,
    local: bool,
) -> Result<()> {
    let node = &reply["Node"];
    // The daemon reports MachineAuthorized for this device but omits it in
    // peer whois replies (checked on a live tailnet, 2026-12-13). Tailscale's
    // coordination server leaves unauthorized peers out of the network map.
    let authorized = if local {
        node["MachineAuthorized"] == true
    } else {
        node["MachineAuthorized"] != false
    };
    ensure!(eligible(node) && authorized, "device ineligible");
    ensure!(
        node["User"].as_u64() == Some(owner),
        "another user's device"
    );
    ensure!(
        field(node, "StableID")? == device.id,
        "device identity changed"
    );
    // Peer whois normally omits StableTailnetID. Require it on self, and
    // validate it on peers whenever supplied. Check the node's own addresses,
    // never AllowedIPs, which can include a subnet route or exit node.
    if local || !node["StableTailnetID"].is_null() {
        ensure!(
            field(node, "StableTailnetID")? == tailnet,
            "tailnet changed"
        );
    }
    ensure!(
        label(field(node, "Name")?, suffix)? == device.name,
        "node name changed"
    );
    let address = format!("{}/32", device.ip);
    ensure!(
        node["Addresses"]
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == &address)),
        "address is not owned by the node"
    );
    Ok(())
}

fn suffix(status: &Value) -> Result<String> {
    let suffix = dns(field(&status["CurrentTailnet"], "MagicDNSSuffix")?);
    ensure!(
        suffix.split('.').all(|s| !s.is_empty()),
        "invalid tailnet suffix"
    );
    Ok(suffix)
}

fn discover_with(status: &Value, lookup: impl Fn(IpAddr) -> Result<Value>) -> Result<Network> {
    ensure!(status["BackendState"] == "Running", "Tailscale is offline");
    let tailnet = field(&status["CurrentTailnet"], "StableID")?.to_owned();
    let suffix = suffix(status)?;
    let owner = owner(status)?;
    let me = device(&status["Self"], &suffix, owner)?;
    check_identity(&lookup(me.ip)?, &me, &tailnet, &suffix, owner, true)?;
    let mut ids = HashSet::from([me.id.clone()]);
    let mut ips = HashSet::from([me.ip]);
    let mut peers = Vec::new();
    if !status["Peer"].is_null() {
        for entry in status["Peer"]
            .as_object()
            .context("invalid peers")?
            .values()
        {
            // Tailscale also lists other users' and shared machines, and
            // stale cached peers.
            let Ok(peer) = device(entry, &suffix, owner) else {
                continue;
            };
            ensure!(
                ids.insert(peer.id.clone()) && ips.insert(peer.ip),
                "ambiguous Tailscale peer"
            );
            peers.push(peer);
        }
    }
    peers.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Network { me, peers, tailnet })
}

fn verify_with(
    network: &Network,
    ip: IpAddr,
    status: &Value,
    lookup: impl Fn(IpAddr) -> Result<Value>,
) -> Result<Device> {
    let before = network
        .peers
        .iter()
        .find(|p| p.ip == ip)
        .ok_or_else(|| Error::new(ErrorKind::UnknownPeer, "unknown socket peer"))?;
    let now = discover_with(status, &lookup).or_kind(ErrorKind::TailscaleUnavailable)?;
    require!(
        now.tailnet == network.tailnet,
        TailnetChanged,
        "Tailscale is on a different tailnet"
    );
    require!(
        now.me.id == network.me.id && now.me.ip == network.me.ip,
        LocalIdentityChanged,
        "local Tailscale identity changed"
    );
    let peer = now
        .peers
        .into_iter()
        .find(|p| p.ip == ip && p.id == before.id)
        .ok_or_else(|| Error::new(ErrorKind::PeerChanged, "socket peer changed"))?;
    let reply = lookup(ip)?;
    check_identity(
        &reply,
        &peer,
        &now.tailnet,
        &suffix(status)?,
        owner(status)?,
        false,
    )
    .kind(ErrorKind::PeerChanged)?;
    Ok(peer)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn status() -> Value {
        json!({
            "BackendState":"Running",
            "CurrentTailnet":{"StableID":"home", "MagicDNSSuffix":"Example.ts.net"},
            "Self":{"ID":"a", "DNSName":"A.example.ts.net.", "InNetworkMap":true, "UserID":7,
                    "TailscaleIPs":["100.64.1.1"], "Online":true},
            "Peer":{"key":{"ID":"b", "DNSName":"B.example.ts.net.", "InNetworkMap":true, "UserID":7,
                           "TailscaleIPs":["fd7a:115c:a1e0::1","100.64.1.2"], "Online":true}}
        })
    }

    fn reply(ip: IpAddr) -> Result<Value> {
        match ip.to_string().as_str() {
            "100.64.1.1" => Ok(json!({"Node":{"StableID":"a", "StableTailnetID":"home",
                "User":7, "MachineAuthorized":true,
                "Name":"a.example.ts.net", "Addresses":["100.64.1.1/32"]}})),
            "100.64.1.2" => Ok(json!({"Node":{"StableID":"b", "Name":"b.EXAMPLE.ts.net",
                "User":7, "Addresses":["100.64.1.2/32"]}})),
            _ => anyhow::bail!("unexpected address"),
        }
    }

    #[test]
    fn peer_whois_can_omit_tailnet_id_but_not_its_node_id() -> Result<()> {
        let net = discover_with(&status(), reply)?;
        let peer = &net.peers[0];
        assert_eq!(peer.name, "b");
        assert_eq!(verify_with(&net, peer.ip, &status(), reply)?, *peer);
        assert!(verify_with(&net, net.me.ip, &status(), reply).is_err());
        assert!(verify_with(&net, "127.0.0.1".parse()?, &status(), reply).is_err());
        Ok(())
    }

    #[test]
    fn skip_shared_expired_stale_and_wrong_suffix_candidates() -> Result<()> {
        for (key, value) in [
            ("ShareeNode", json!(true)),
            ("AltSharerUserID", json!(42)),
            ("Expired", json!(true)),
            ("InNetworkMap", json!(false)),
            ("DNSName", json!("b.wrongexample.ts.net")),
            ("DNSName", json!("b.example.ts.net.evil")),
            ("DNSName", json!("b.other.example.ts.net")),
            ("DNSName", Value::Null),
            ("ID", Value::Null),
            // A device shared in from another tailnet can carry no sharing
            // flags at all and still use this tailnet's suffix. Only its
            // owner gives it away.
            ("UserID", json!(8)),
            ("UserID", Value::Null),
            ("Tags", json!(["tag:server"])),
        ] {
            let mut s = status();
            s["Peer"]["key"][key] = value;
            assert!(discover_with(&s, reply)?.peers.is_empty(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn whois_must_confirm_exact_peer_and_address() -> Result<()> {
        let net = discover_with(&status(), reply)?;
        let ip = net.peers[0].ip;
        for (key, value) in [
            ("StableID", Value::Null),
            ("StableID", json!("other")),
            ("StableTailnetID", json!("elsewhere")),
            ("Hostinfo", json!({"ShareeNode":true})),
            ("Sharer", json!(12)),
            ("Expired", json!(true)),
            ("Name", json!("b.other.ts.net")),
            ("Addresses", json!(["100.64.1.2/24"])),
            ("Addresses", Value::Null),
            ("User", json!(8)),
            ("User", Value::Null),
            ("MachineAuthorized", json!(false)),
            ("Tags", json!(["tag:server"])),
        ] {
            let changed = |addr| {
                let mut response = reply(addr)?;
                if addr == ip {
                    response["Node"][key] = value.clone();
                    response["Node"]["AllowedIPs"] = json!(["100.64.1.2/32"]);
                }
                Ok(response)
            };
            assert!(verify_with(&net, ip, &status(), changed).is_err(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn ambiguous_address_or_id_stops_discovery() {
        for (id, address) in [
            ("b", "100.64.1.3"),
            ("c", "100.64.1.2"),
            ("c", "100.64.1.1"),
        ] {
            let mut s = status();
            s["Peer"]["other"] = json!({"ID":id, "DNSName":"c.example.ts.net",
                 "TailscaleIPs":[address], "InNetworkMap":true, "UserID":7});
            assert!(discover_with(&s, reply).is_err());
        }
    }

    #[test]
    fn account_switch_removal_and_reassigned_address_stop_exchange() -> Result<()> {
        let net = discover_with(&status(), reply)?;
        let ip = net.peers[0].ip;
        let mut s = status();
        s["CurrentTailnet"]["StableID"] = json!("other");
        assert!(
            verify_with(&net, ip, &s, |addr| {
                let mut response = reply(addr)?;
                response["Node"]["StableTailnetID"] = json!("other");
                Ok(response)
            })
            .is_err()
        );
        let mut s = status();
        s["Peer"]["key"]["ID"] = json!("new-owner");
        assert!(verify_with(&net, ip, &s, reply).is_err());
        s["Peer"] = Value::Null;
        assert!(verify_with(&net, ip, &s, reply).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_requests_cli_mode_for_the_child() -> Result<()> {
        let output = run("/usr/bin/printenv", &["TAILSCALE_BE_CLI"], DAEMON_LIMIT)?;
        assert_eq!(output, b"1\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn commands_are_bounded_without_an_external_timeout() -> Result<()> {
        let limit = Duration::from_millis(300);
        // A reply larger than a pipe buffer must not stall the command.
        let big = run("head", &["-c", "1000000", "/dev/zero"], limit)?;
        assert_eq!(big.len(), 1_000_000);
        // A hung command is killed at the deadline.
        let started = Instant::now();
        let error = run("sleep", &["10"], limit).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "{error:#}");
        assert!(format!("{error:#}").contains("did not answer"));
        // Failure and a missing program both fail closed.
        assert!(run("false", &[], limit).is_err());
        assert!(run("tailnet-sync-no-such-program", &[], limit).is_err());
        Ok(())
    }

    #[test]
    fn missing_self_identity_and_offline_daemon_fail_closed() {
        for (key, value) in [("MachineAuthorized", Value::Null), ("User", json!(8))] {
            let changed = |addr: IpAddr| {
                let mut response = reply(addr)?;
                if addr.to_string() == "100.64.1.1" {
                    response["Node"][key] = value.clone();
                }
                Ok(response)
            };
            assert!(discover_with(&status(), changed).is_err(), "{key}");
        }
        assert!(
            discover_with(&status(), |addr| {
                let mut response = reply(addr)?;
                response["Node"]["StableTailnetID"] = Value::Null;
                Ok(response)
            })
            .is_err()
        );
        let mut s = status();
        s["Self"]["DNSName"] = json!("a.elsewhere.ts.net");
        assert!(discover_with(&s, reply).is_err());
        let mut s = status();
        s["Self"]["UserID"] = Value::Null;
        assert!(discover_with(&s, reply).is_err());
        let mut s = status();
        s["Self"]["UserID"] = json!(0);
        assert!(discover_with(&s, reply).is_err());
        let mut s = status();
        s["BackendState"] = json!("Stopped");
        assert!(discover_with(&s, reply).is_err());
    }
}
