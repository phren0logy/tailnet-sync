//! One in-process Tailscale node. All identity checks and network I/O use
//! the same node for the lifetime of each session.
use crate::session::Stream;
use std::cell::Cell;
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::c_char;
use std::ffi::c_int;
use std::io;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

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

// Every call that can fail takes a buffer for its error text, so
// concurrent calls never see each other's errors.
unsafe extern "C" {
    fn tsn_generation() -> u64;
    fn tsn_free(p: *mut c_char);
    fn tsn_start(
        dir: *const c_char,
        hostname: *const c_char,
        ephemeral: c_int,
        err: *mut c_char,
        size: c_int,
    ) -> c_int;
    fn tsn_status(generation: u64, err: *mut c_char, size: c_int) -> *mut c_char;
    fn tsn_whois(
        generation: u64,
        addr: *const c_char,
        err: *mut c_char,
        size: c_int,
    ) -> *mut c_char;
    fn tsn_dial(
        generation: u64,
        addr: *const c_char,
        timeout_ms: c_int,
        local: *mut c_char,
        size: c_int,
        err: *mut c_char,
        err_size: c_int,
    ) -> c_int;
    fn tsn_listen(generation: u64, port: c_int, err: *mut c_char, size: c_int) -> c_int;
    fn tsn_accept(
        id: c_int,
        remote: *mut c_char,
        local: *mut c_char,
        size: c_int,
        err: *mut c_char,
        err_size: c_int,
    ) -> c_int;
    fn tsn_close_listener(id: c_int);
    fn tsn_interrupt();
    fn tsn_read(id: c_int, buf: *mut u8, size: c_int, nanos: i64) -> c_int;
    fn tsn_write(id: c_int, buf: *const u8, size: c_int, nanos: i64) -> c_int;
    fn tsn_close(id: c_int);
}

// A session is sequential. The framing layer sets the remaining deadline
// immediately before each call, so both directions can share this cell.
struct Connection {
    id: c_int,
    nanos: Cell<i64>,
}
impl Connection {
    fn new(id: c_int) -> Self {
        Self {
            id,
            nanos: Cell::new(TIMEOUT.as_nanos() as i64),
        }
    }
    fn result(n: c_int) -> io::Result<usize> {
        match n {
            -2 => Err(io::ErrorKind::TimedOut.into()),
            n if n < 0 => Err(io::ErrorKind::ConnectionAborted.into()),
            n => Ok(n as usize),
        }
    }
}
impl io::Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(c_int::MAX as usize) as c_int;
        // SAFETY: Go writes at most len bytes and does not retain the buffer.
        Self::result(unsafe { tsn_read(self.id, buf.as_mut_ptr(), len, self.nanos.get()) })
    }
}
impl io::Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(c_int::MAX as usize) as c_int;
        // SAFETY: Go only reads the borrowed bytes during this call.
        Self::result(unsafe { tsn_write(self.id, buf.as_ptr(), len, self.nanos.get()) })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Stream for Connection {
    fn close(&self) {
        // SAFETY: IDs are owned by Rust and closing an interrupted ID is harmless.
        unsafe { tsn_close(self.id) }
    }
    fn set_read_timeout(&self, limit: Option<Duration>) -> io::Result<()> {
        self.nanos.set(limit.unwrap_or(TIMEOUT).as_nanos() as i64);
        Ok(())
    }
    fn set_write_timeout(&self, limit: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(limit)
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

/// Room for "[ipv6]:port" and a NUL.
const ADDRESS: usize = 64;

static STARTED: AtomicBool = AtomicBool::new(false);

/// A buffer the shim writes one call's error text into.
struct ErrorText([u8; 512]);

impl ErrorText {
    fn new() -> Self {
        Self([0; 512])
    }

    fn ptr(&mut self) -> *mut c_char {
        self.0.as_mut_ptr().cast()
    }

    fn size(&self) -> c_int {
        self.0.len() as c_int
    }

    fn text(&self) -> String {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(self.0.len());
        match String::from_utf8_lossy(&self.0[..end]) {
            t if t.is_empty() => "embedded node error".into(),
            t => t.into_owned(),
        }
    }
}

/// Copy and free a string returned by the shim; NULL means failure.
fn take(p: *mut c_char, err: &ErrorText) -> anyhow::Result<String> {
    if p.is_null() {
        anyhow::bail!("{}", err.text());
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

/// A view of the node tied to a single interrupt generation.
struct Embedded {
    generation: u64,
}

impl Embedded {
    fn current() -> Self {
        // SAFETY: reads a process-wide counter under the shim mutex.
        Self {
            generation: unsafe { tsn_generation() },
        }
    }
    fn failure(&self, otherwise: ErrorKind) -> ErrorKind {
        if self.generation == Self::current().generation {
            otherwise
        } else {
            ErrorKind::Interrupted
        }
    }
    fn decode(&self, p: *mut c_char, err: &ErrorText) -> anyhow::Result<Value> {
        let result = take(p, err);
        require!(
            self.generation == Self::current().generation,
            Interrupted,
            "node interrupted"
        );
        serde_json::from_str(&result.kind(ErrorKind::TailscaleUnavailable)?)
            .context("invalid node reply")
            .kind(ErrorKind::TailscaleUnavailable)
    }
}

impl Daemon for Embedded {
    fn status(&self) -> anyhow::Result<Value> {
        let mut err = ErrorText::new();
        // SAFETY: err outlives the call; its size is passed.
        let p = unsafe { tsn_status(self.generation, err.ptr(), err.size()) };
        self.decode(p, &err)
    }

    fn whois(&self, ip: IpAddr) -> anyhow::Result<Value> {
        let addr = CString::new(ip.to_string())?;
        let mut err = ErrorText::new();
        // SAFETY: addr and err outlive the call; err's size is passed.
        let p = unsafe { tsn_whois(self.generation, addr.as_ptr(), err.ptr(), err.size()) };
        self.decode(p, &err)
    }
}

/// What the node is doing, for the app to show.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NodeState {
    /// Starting up or reconnecting. Wait.
    Starting,
    /// The user must log this node in by opening `url` (once Tailscale has
    /// made one; until then it is `None`).
    NeedsLogin {
        /// The Tailscale login page for this node.
        url: Option<String>,
    },
    /// Logged in, but a tailnet admin must approve the device.
    NeedsApproval,
    /// Logged in and connected to Tailscale. Peers may still be offline.
    Ready,
    /// Logged in but not connected to Tailscale, for example with no
    /// network. Peers are probably unreachable; try again later.
    Offline,
}

impl NodeState {
    /// The node can discover peers and make connections.
    pub fn is_ready(&self) -> bool {
        *self == Self::Ready
    }

    fn from_status(status: &Value) -> Self {
        match status["BackendState"].as_str().unwrap_or("") {
            "NeedsLogin" => Self::NeedsLogin {
                url: status["AuthURL"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            },
            "NeedsMachineAuth" => Self::NeedsApproval,
            "Running" if status["Self"]["Online"].as_bool() == Some(false) => Self::Offline,
            "Running" => Self::Ready,
            "Stopped" => Self::Offline,
            _ => Self::Starting,
        }
    }
}

/// A Tailscale node running inside this app. Only one per process.
pub struct Node {
    _private: (),
}

impl Node {
    /// Start the node, keeping its state (keys, login) in `dir`, under the
    /// device name `hostname`. A new node needs an interactive login: poll
    /// [`state`](Self::state) and show its URL to the user. An `ephemeral`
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
            let mut err = ErrorText::new();
            // SAFETY: the strings and err outlive the call; err's size is passed.
            let status = unsafe {
                tsn_start(
                    dir.as_ptr(),
                    hostname.as_ptr(),
                    c_int::from(ephemeral),
                    err.ptr(),
                    err.size(),
                )
            };
            anyhow::ensure!(status == 0, "{}", err.text());
            Ok(())
        };
        if let Err(error) = start().or_kind(ErrorKind::TailscaleUnavailable) {
            STARTED.store(false, Ordering::SeqCst);
            return Err(error);
        }
        Ok(Self { _private: () })
    }

    /// What the node is doing: starting, waiting for a login (with its
    /// URL), ready, or offline. Poll it to drive the app's sync status.
    pub fn state(&self) -> Result<NodeState> {
        let status = Embedded::current()
            .status()
            .or_kind(ErrorKind::TailscaleUnavailable)?;
        Ok(NodeState::from_status(&status))
    }

    /// End everything in flight at once, from any thread: pending
    /// [`connect`](Self::connect) and [`accept`](NodeListener::accept)
    /// calls and open sessions fail promptly with
    /// [`ErrorKind::Interrupted`], and every listener is closed. The node
    /// keeps running. Call it when the app is about to be suspended, then
    /// [`listen`](Self::listen) again when it returns.
    pub fn interrupt(&self) {
        // SAFETY: no arguments.
        unsafe { tsn_interrupt() };
    }

    /// This node and its eligible peers. Pin the returned tailnet before use.
    pub fn discover(&self) -> Result<Network> {
        discover_from(&Embedded::current()).or_kind(ErrorKind::TailscaleUnavailable)
    }

    /// Connect to `peer` through this node and authenticate the session.
    pub fn connect(&self, app: &App, net: &Network, peer: &Device, port: u16) -> Result<Session> {
        let daemon = Arc::new(Embedded::current());
        let before = daemon.generation;
        app.precheck(net, peer)?;
        // A Network can be constructed by the caller. Never dial an arbitrary
        // address through tsnet based on that snapshot alone.
        crate::tailnet::verify_from(daemon.as_ref(), net, peer.ip)
            .or_kind(ErrorKind::PeerChanged)?;
        let dial = || -> anyhow::Result<Link> {
            let addr = CString::new(SocketAddr::new(peer.ip, port).to_string())?;
            let mut local = [0u8; ADDRESS];
            let mut err = ErrorText::new();
            let timeout = c_int::try_from(TIMEOUT.as_millis()).unwrap_or(c_int::MAX);
            // SAFETY: the buffers outlive the call; their sizes are passed.
            let id = unsafe {
                tsn_dial(
                    before,
                    addr.as_ptr(),
                    timeout,
                    local.as_mut_ptr().cast(),
                    ADDRESS as c_int,
                    err.ptr(),
                    err.size(),
                )
            };
            anyhow::ensure!(id >= 0, "{}", err.text());
            let stream = Connection::new(id);
            Ok(Link {
                stream: Box::new(stream),
                local: text(&local)?.ip(),
                remote: peer.ip,
            })
        };
        let dialed = dial();
        // Checked after the dial, so an interrupt during it counts.
        let kind = daemon.failure(ErrorKind::Connect);
        let link = dialed.kind(kind).or_kind(kind)?;
        Session::open(
            Ok(link),
            daemon,
            net,
            Some(&peer.id),
            app.name(),
            app.policy_path(),
        )
    }

    /// Listen on `port` on this node's tailnet address.
    pub fn listen(&self, port: u16) -> Result<NodeListener> {
        let daemon = Arc::new(Embedded::current());
        let before = daemon.generation;
        let mut err = ErrorText::new();
        // SAFETY: err outlives the call; its size is passed.
        let id = unsafe { tsn_listen(before, c_int::from(port), err.ptr(), err.size()) };
        if id < 0 {
            return Err(Error::new(daemon.failure(ErrorKind::Bind), err.text()));
        }
        Ok(NodeListener { id, daemon })
    }
}

/// A listener on the embedded node, from [`Node::listen`].
pub struct NodeListener {
    id: c_int,
    daemon: Arc<Embedded>,
}

impl NodeListener {
    /// Wait for the next connection. Authenticate it with
    /// [`Incoming::authenticate`]. An error means the listener failed, or
    /// [`Node::interrupt`] closed it ([`ErrorKind::Interrupted`]); either
    /// way, listen again.
    pub fn accept(&self) -> Result<Incoming> {
        let mut remote = [0u8; ADDRESS];
        let mut local = [0u8; ADDRESS];
        let mut err = ErrorText::new();
        // SAFETY: the buffers outlive the call; their sizes are passed.
        let id = unsafe {
            tsn_accept(
                self.id,
                remote.as_mut_ptr().cast(),
                local.as_mut_ptr().cast(),
                ADDRESS as c_int,
                err.ptr(),
                err.size(),
            )
        };
        if id < 0 {
            let kind = self.daemon.failure(ErrorKind::Listener);
            return Err(Error::new(kind, err.text()));
        }
        let stream = Connection::new(id);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_come_from_the_status_json() {
        let state = |json: Value| NodeState::from_status(&json);
        assert_eq!(state(serde_json::json!({})), NodeState::Starting);
        assert_eq!(
            state(serde_json::json!({"BackendState": "NoState"})),
            NodeState::Starting
        );
        assert_eq!(
            state(serde_json::json!({"BackendState": "NeedsLogin", "AuthURL": ""})),
            NodeState::NeedsLogin { url: None }
        );
        assert_eq!(
            state(
                serde_json::json!({"BackendState": "NeedsLogin", "AuthURL": "https://login/a/1"})
            ),
            NodeState::NeedsLogin {
                url: Some("https://login/a/1".into())
            }
        );
        assert_eq!(
            state(serde_json::json!({"BackendState": "NeedsMachineAuth"})),
            NodeState::NeedsApproval
        );
        let ready = state(serde_json::json!({"BackendState": "Running", "Self": {"Online": true}}));
        assert!(ready.is_ready());
        assert_eq!(
            state(serde_json::json!({"BackendState": "Running", "Self": {"Online": false}})),
            NodeState::Offline
        );
        assert_eq!(
            state(serde_json::json!({"BackendState": "Stopped"})),
            NodeState::Offline
        );
    }

    #[test]
    fn failures_after_an_interrupt_say_so() {
        let daemon = Embedded::current();
        assert_eq!(daemon.failure(ErrorKind::Connect), ErrorKind::Connect);
        Node { _private: () }.interrupt();
        assert_eq!(daemon.failure(ErrorKind::Connect), ErrorKind::Interrupted);
        for result in [daemon.status(), daemon.whois("100.64.0.1".parse().unwrap())] {
            assert_eq!(
                result.unwrap_err().downcast_ref::<Error>().unwrap().kind(),
                ErrorKind::Interrupted
            );
        }
        assert_eq!(
            Embedded::current().failure(ErrorKind::Connect),
            ErrorKind::Connect
        );
    }

    #[test]
    fn invalid_start_does_not_consume_the_node() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            assert_eq!(
                Node::start(dir.path(), "invalid\0host", false)
                    .err()
                    .unwrap()
                    .kind(),
                ErrorKind::TailscaleUnavailable
            );
        }
    }

    #[test]
    fn error_text_is_read_up_to_the_nul() {
        let mut err = ErrorText::new();
        assert_eq!(err.text(), "embedded node error");
        err.0[..5].copy_from_slice(b"boom\0");
        assert_eq!(err.text(), "boom");
    }
}
