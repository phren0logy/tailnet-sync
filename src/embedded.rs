//! Experimental: a Tailscale node embedded in the app, for platforms where
//! the system Tailscale daemon cannot be asked about peers (phones) or has
//! no network interface (userspace networking).
//!
//! The embedded node is its own device on the tailnet. It logs in as the
//! user, so it is eligible under the usual same-owner rules, and desktops
//! need no changes to sync with it. Identity comes from the node's own
//! status and whois replies, which are the same JSON the `tailscale`
//! command prints, so the same checks run. Connections arrive as local
//! socket pairs bridged by the node.
//!
//! Not part of the 0.2 API freeze; it may change.
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::c_char;
use std::ffi::c_int;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context;
use serde_json::Value;

use crate::App;
use crate::Device;
use crate::Incoming;
use crate::Network;
use crate::Session;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Kind;
use crate::error::Result;
use crate::error::require;
use crate::session::Link;
use crate::session::TIMEOUT;
use crate::tailnet::Daemon;
use crate::tailnet::discover_from;

unsafe extern "C" {
    fn tsn_error() -> *mut c_char;
    fn tsn_free(p: *mut c_char);
    fn tsn_start(dir: *const c_char, hostname: *const c_char, ephemeral: c_int) -> c_int;
    fn tsn_status() -> *mut c_char;
    fn tsn_whois(addr: *const c_char) -> *mut c_char;
    fn tsn_dial(addr: *const c_char, timeout_ms: c_int, local: *mut c_char, size: c_int) -> c_int;
    fn tsn_listen(port: c_int) -> c_int;
    fn tsn_accept(id: c_int, remote: *mut c_char, local: *mut c_char, size: c_int) -> c_int;
    fn tsn_close_listener(id: c_int);
}

/// Room for "[ipv6]:port" and a NUL.
const ADDRESS: usize = 64;

static STARTED: AtomicBool = AtomicBool::new(false);

fn last_error() -> String {
    // SAFETY: tsn_error returns a new C string that we free once.
    unsafe {
        let p = tsn_error();
        if p.is_null() {
            return "embedded node error".into();
        }
        let text = CStr::from_ptr(p).to_string_lossy().into_owned();
        tsn_free(p);
        text
    }
}

/// Copy and free a string returned by the shim; NULL means failure.
fn take(p: *mut c_char) -> anyhow::Result<String> {
    if p.is_null() {
        anyhow::bail!("{}", last_error());
    }
    // SAFETY: p is a non-null C string from the shim, freed exactly once.
    unsafe {
        let text = CStr::from_ptr(p).to_string_lossy().into_owned();
        tsn_free(p);
        Ok(text)
    }
}

fn text(buf: &[u8]) -> anyhow::Result<SocketAddr> {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let text = std::str::from_utf8(&buf[..end])?;
    text.parse()
        .with_context(|| format!("unexpected node address {text:?}"))
}

/// The embedded node as the identity source, in place of the CLI.
struct Embedded;

impl Daemon for Embedded {
    fn status(&self) -> anyhow::Result<Value> {
        // SAFETY: no arguments; the result is checked by take.
        let json = take(unsafe { tsn_status() }).kind(ErrorKind::TailscaleUnavailable)?;
        serde_json::from_str(&json)
            .context("invalid node status")
            .kind(ErrorKind::TailscaleUnavailable)
    }

    fn whois(&self, ip: IpAddr) -> anyhow::Result<Value> {
        let addr = CString::new(ip.to_string())?;
        // SAFETY: addr outlives the call; the result is checked by take.
        let json =
            take(unsafe { tsn_whois(addr.as_ptr()) }).kind(ErrorKind::TailscaleUnavailable)?;
        serde_json::from_str(&json)
            .context("invalid node whois reply")
            .kind(ErrorKind::TailscaleUnavailable)
    }
}

/// Where the node is in logging in.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Login {
    /// Tailscale's backend state, such as `NeedsLogin`, `Starting` or
    /// `Running`.
    pub state: String,
    /// The page the user must open to log this node in, while one is
    /// pending.
    pub url: Option<String>,
}

impl Login {
    /// The node is logged in and connected.
    pub fn is_running(&self) -> bool {
        self.state == "Running"
    }
}

/// A Tailscale node running inside this app. Only one per process.
pub struct Node {
    daemon: Arc<Embedded>,
}

impl Node {
    /// Start the node, keeping its state (keys, login) in `dir`, under the
    /// device name `hostname`. A new node needs an interactive login: poll
    /// [`login`](Self::login) and show its URL to the user. An `ephemeral`
    /// node is removed from the tailnet soon after it goes offline, and
    /// gets a new device ID each time; use it only for tests.
    pub fn start(dir: &Path, hostname: &str, ephemeral: bool) -> Result<Self> {
        require!(
            !STARTED.swap(true, Ordering::SeqCst),
            InvalidArgument,
            "an embedded node is already running in this process"
        );
        let start = || -> anyhow::Result<()> {
            std::fs::create_dir_all(dir)?;
            let dir = CString::new(dir.to_str().context("the state path must be UTF-8")?)?;
            let hostname = CString::new(hostname)?;
            // SAFETY: both strings outlive the call.
            let status =
                unsafe { tsn_start(dir.as_ptr(), hostname.as_ptr(), c_int::from(ephemeral)) };
            anyhow::ensure!(status == 0, "{}", last_error());
            Ok(())
        };
        start().or_kind(ErrorKind::TailscaleUnavailable)?;
        Ok(Self {
            daemon: Arc::new(Embedded),
        })
    }

    /// The login state and, while a login is pending, its URL.
    pub fn login(&self) -> Result<Login> {
        let status = self
            .daemon
            .status()
            .or_kind(ErrorKind::TailscaleUnavailable)?;
        let url = status["AuthURL"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(Login {
            state: status["BackendState"].as_str().unwrap_or("").to_owned(),
            url,
        })
    }

    /// This node and its eligible peers, like [`discover`](crate::discover).
    pub fn discover(&self) -> Result<Network> {
        discover_from(self.daemon.as_ref()).or_kind(ErrorKind::TailscaleUnavailable)
    }

    /// Connect to `peer` through this node and authenticate the session,
    /// like [`App::connect`].
    pub fn connect(&self, app: &App, net: &Network, peer: &Device, port: u16) -> Result<Session> {
        app.precheck(net, peer)?;
        let dial = || -> anyhow::Result<Link> {
            let addr = CString::new(SocketAddr::new(peer.ip, port).to_string())?;
            let mut local = [0u8; ADDRESS];
            let timeout = c_int::try_from(TIMEOUT.as_millis()).unwrap_or(c_int::MAX);
            // SAFETY: addr and local outlive the call; local's size is passed.
            let fd = unsafe {
                tsn_dial(
                    addr.as_ptr(),
                    timeout,
                    local.as_mut_ptr().cast(),
                    ADDRESS as c_int,
                )
            };
            anyhow::ensure!(fd >= 0, "{}", last_error());
            // SAFETY: the shim hands over a new socket descriptor we now own.
            let stream = unsafe { UnixStream::from_raw_fd(fd) };
            Ok(Link {
                stream: Box::new(stream),
                local: text(&local)?.ip(),
                remote: peer.ip,
            })
        };
        let link = dial()
            .kind(ErrorKind::Connect)
            .or_kind(ErrorKind::Connect)?;
        Session::open(
            Ok(link),
            self.daemon.clone(),
            net,
            Some(&peer.id),
            app.name(),
            app.policy_path(),
        )
    }

    /// Listen on `port` on this node's tailnet address.
    pub fn listen(&self, port: u16) -> Result<NodeListener> {
        // SAFETY: plain integer argument.
        let id = unsafe { tsn_listen(c_int::from(port)) };
        if id < 0 {
            return Err(Error::new(ErrorKind::Bind, last_error()));
        }
        Ok(NodeListener {
            id,
            daemon: self.daemon.clone(),
        })
    }
}

/// A listener on the embedded node, from [`Node::listen`].
pub struct NodeListener {
    id: c_int,
    daemon: Arc<Embedded>,
}

impl NodeListener {
    /// Wait for the next connection. Authenticate it with
    /// [`Incoming::authenticate`]. An error means the listener failed.
    pub fn accept(&self) -> Result<Incoming> {
        let mut remote = [0u8; ADDRESS];
        let mut local = [0u8; ADDRESS];
        // SAFETY: both buffers outlive the call; their size is passed.
        let fd = unsafe {
            tsn_accept(
                self.id,
                remote.as_mut_ptr().cast(),
                local.as_mut_ptr().cast(),
                ADDRESS as c_int,
            )
        };
        if fd < 0 {
            return Err(Error::new(ErrorKind::Listener, last_error()));
        }
        // SAFETY: the shim hands over a new socket descriptor we now own.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let addresses =
            || -> anyhow::Result<(SocketAddr, SocketAddr)> { Ok((text(&remote)?, text(&local)?)) };
        let (remote, local) = addresses().or_kind(ErrorKind::Listener)?;
        let link = Link {
            stream: Box::new(stream),
            local: local.ip(),
            remote: remote.ip(),
        };
        Ok(Incoming::embedded(link, remote, self.daemon.clone()))
    }
}

impl Drop for NodeListener {
    fn drop(&mut self) {
        // SAFETY: the ID came from tsn_listen and is closed once.
        unsafe { tsn_close_listener(self.id) };
    }
}
