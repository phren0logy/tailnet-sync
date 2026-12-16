//! A short-lived exchange over a Tailscale socket. Both endpoints consult their
//! own daemon. A hello is a consistency check, never an identity credential.
use std::cell::Cell;
#[cfg(test)]
use std::fs;
use std::io::ErrorKind as IoKind;
use std::io::Read;
use std::io::Write;
use std::net::IpAddr;
#[cfg(test)]
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::Device;
use crate::Network;
use crate::Policy;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Kind;
use crate::error::require;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
use crate::socket;
use crate::tailnet::Daemon;
use crate::tailnet::verify_from;

/// Largest frame [`Session::send`] and [`Session::receive`] accept.
pub const MAX_FRAME: usize = 2 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
/// Each frame, including the wait for the peer to start sending it, must
/// finish within this time. A full 2 MiB frame therefore needs roughly
/// 1.4 Mbit/s.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(12);
/// The transport version this build speaks. Version 1 is the 0.1 hello,
/// which carries no version field; later versions add one.
const VERSION: u64 = 1;
const MAX_HELLO: usize = 2048;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Hello {
    app: String,
    tailnet: String,
    node: String,
    target: String,
    /// Absent in version 1, so 0.1 peers accept this hello unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
}

impl Hello {
    /// Check the peer's hello against ours. The version is read before the
    /// strict parse, so a later version with new fields still gets a clear
    /// "update" error instead of a parse failure.
    fn check(&self, bytes: &[u8]) -> Result<()> {
        let value: Value = serde_json::from_slice(bytes).kind(ErrorKind::InvalidFrame)?;
        let version = match value.get("version") {
            None => Some(1),
            Some(v) => v.as_u64(),
        };
        require!(
            version == Some(VERSION),
            VersionMismatch,
            "the peer uses a different sync transport version; update the older device"
        );
        let other: Self = serde_json::from_value(value).kind(ErrorKind::InvalidFrame)?;
        require!(
            other.app == self.app,
            AppMismatch,
            "peer or protocol mismatch: the peer runs a different app"
        );
        require!(
            other.tailnet == self.tailnet && other.node == self.target && other.target == self.node,
            PeerChanged,
            "peer or protocol mismatch: the peer expected a different device"
        );
        Ok(())
    }
}

/// A connection a session can run over: a TCP socket for the system
/// Tailscale daemon, or a local socket bridged to an embedded node.
pub(crate) trait Stream: Read + Write + Send {
    fn close(&self);
    fn set_read_timeout(&self, limit: Option<Duration>) -> std::io::Result<()>;
    fn set_write_timeout(&self, limit: Option<Duration>) -> std::io::Result<()>;
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any;
}

impl Stream for TcpStream {
    fn close(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
    fn set_read_timeout(&self, limit: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_read_timeout(self, limit)
    }
    fn set_write_timeout(&self, limit: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_write_timeout(self, limit)
    }
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(unix)]
impl Stream for std::os::unix::net::UnixStream {
    fn close(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
    fn set_read_timeout(&self, limit: Option<Duration>) -> std::io::Result<()> {
        std::os::unix::net::UnixStream::set_read_timeout(self, limit)
    }
    fn set_write_timeout(&self, limit: Option<Duration>) -> std::io::Result<()> {
        std::os::unix::net::UnixStream::set_write_timeout(self, limit)
    }
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// An accepted or dialed connection before authentication: the stream and
/// the tailnet addresses at each end.
pub(crate) struct Link {
    pub(crate) stream: Box<dyn Stream>,
    pub(crate) local: IpAddr,
    pub(crate) remote: IpAddr,
}

impl Link {
    /// Prepare a TCP stream: blocking mode for the frame deadlines, no
    /// delayed ACKs, and the addresses the kernel reports.
    pub(crate) fn tcp(stream: TcpStream) -> std::io::Result<Self> {
        blocking(&stream)?;
        // The length prefix and payload are separate writes; without this,
        // small frames can wait for a delayed ACK (about 40 ms).
        stream.set_nodelay(true)?;
        Ok(Self {
            local: stream.local_addr()?.ip(),
            remote: stream.peer_addr()?.ip(),
            stream: Box::new(stream),
        })
    }
}

fn remaining(end: Instant) -> Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|v| !v.is_zero())
        .ok_or_else(|| Error::new(ErrorKind::Timeout, "frame timed out").into())
}

/// Run one socket call, retrying if a signal interrupted it. Linux never
/// restarts a read or write on a socket with a timeout after a signal
/// handler runs, so without this any signal in the app could end a session.
/// A timeout surfaces as `None`, so the caller reports "frame timed out".
fn retry(mut call: impl FnMut() -> std::io::Result<usize>) -> Result<Option<usize>> {
    loop {
        match call() {
            Ok(n) => return Ok(Some(n)),
            Err(e) if e.kind() == IoKind::Interrupted => {}
            Err(e) if matches!(e.kind(), IoKind::WouldBlock | IoKind::TimedOut) => {
                return Ok(None);
            }
            Err(e) => return Err(e).kind(ErrorKind::Interrupted),
        }
    }
}

fn write(stream: &mut dyn Stream, data: &[u8], limit: usize, timeout: Duration) -> Result<()> {
    require!(data.len() <= limit, InvalidFrame, "oversized frame");
    let end = Instant::now() + timeout;
    for mut bytes in [&(data.len() as u32).to_be_bytes()[..], data] {
        while !bytes.is_empty() {
            stream
                .set_write_timeout(Some(remaining(end)?))
                .kind(ErrorKind::Interrupted)?;
            let Some(n) = retry(|| stream.write(bytes))? else {
                continue;
            };
            require!(n != 0, Interrupted, "connection closed");
            bytes = &bytes[n..];
        }
    }
    Ok(())
}

fn read(stream: &mut dyn Stream, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
    let end = Instant::now() + timeout;
    let mut fill = |mut bytes: &mut [u8]| -> Result<()> {
        while !bytes.is_empty() {
            stream
                .set_read_timeout(Some(remaining(end)?))
                .kind(ErrorKind::Interrupted)?;
            let Some(n) = retry(|| stream.read(bytes))? else {
                continue;
            };
            require!(n != 0, Interrupted, "incomplete frame: connection closed");
            bytes = &mut bytes[n..];
        }
        Ok(())
    };
    let mut size = [0; 4];
    fill(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    require!(len <= limit, InvalidFrame, "oversized frame");
    // Grow with the data actually received, so a length prefix alone
    // cannot make us hold MAX_FRAME bytes for the whole deadline.
    let mut bytes = Vec::new();
    while bytes.len() < len {
        let start = bytes.len();
        bytes.resize(len.min(start + CHUNK), 0);
        fill(&mut bytes[start..])?;
    }
    Ok(bytes)
}

/// Return a stream to the blocking mode the frame deadlines need.
///
/// A stream accepted from a non-blocking listener is itself non-blocking on
/// macOS and Windows, and every wait would spin the CPU. On Windows a
/// stream accepted from a listener registered with `WSAEventSelect` also
/// inherits that registration, and Windows refuses to make it blocking
/// until the registration is cleared.
fn blocking(stream: &TcpStream) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::WSAEventSelect;
        // SAFETY: the socket is open for the duration of the call; a null
        // event with no network events clears any registration.
        let status = unsafe { WSAEventSelect(stream.as_raw_socket() as _, 0, 0) };
        if status != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    stream.set_nonblocking(false)
}

/// Cumulative timings since diagnostics were enabled, excluding the handshake.
/// No peer identifiers, frame contents or policy paths are collected.
#[derive(Default, Clone, Copy, Debug)]
#[non_exhaustive]
pub struct SessionTimings {
    /// Time in identity and policy checks, including failed checks.
    pub verification: Duration,
    /// Time reading frames, including waiting for the sender.
    pub reading: Duration,
    /// Time writing frames to the local socket.
    pub writing: Duration,
}

/// One authenticated, policy-checked exchange with one peer.
///
/// Both ends verify the socket's peer address with their own Tailscale
/// daemon, check their own policy and compare a hello (app name, tailnet,
/// node IDs). Every [`send`](Self::send) and [`receive`](Self::receive)
/// repeats the daemon and policy checks, so an exclusion, a disabled policy,
/// an account switch or a reassigned address ends the session at the next
/// frame. Frames are opaque byte strings of at most [`MAX_FRAME`] bytes, each
/// with a 12 second default deadline. A failed check, send or receive closes the
/// stream and subsequent operations return the original error kind. The
/// app owns retries and durable receipts.
///
/// Open one with [`App::connect`](crate::App::connect) or
/// [`Incoming::authenticate`](crate::Incoming::authenticate).
pub struct Session {
    failed: Cell<Option<ErrorKind>>,
    timeout: Duration,
    timings: Cell<Option<SessionTimings>>,
    stream: Box<dyn Stream>,
    remote: IpAddr,
    network: Network,
    peer: Device,
    policy: PathBuf,
    daemon: Arc<dyn Daemon>,
}

impl Session {
    pub(crate) fn open(
        link: std::io::Result<Link>,
        daemon: Arc<dyn Daemon>,
        net: &Network,
        expected: Option<&str>,
        app: &str,
        path: &Path,
    ) -> crate::Result<Self> {
        let session = || -> Result<Self> {
            require!(!app.is_empty(), InvalidArgument, "missing app name");
            let Link {
                mut stream,
                local,
                remote,
            } = link.kind(ErrorKind::Interrupted)?;
            require!(
                local == net.me.ip,
                LocalIdentityChanged,
                "wrong local endpoint"
            );
            let peer = verify_from(daemon.as_ref(), net, remote)?;
            require!(
                expected.is_none_or(|id| id == peer.id),
                PeerChanged,
                "peer changed"
            );
            Policy::load(path)?.check(&net.tailnet, &peer.id)?;
            let hello = Hello {
                app: app.into(),
                tailnet: net.tailnet.clone(),
                node: net.me.id.clone(),
                target: peer.id.clone(),
                version: None,
            };
            let bytes = serde_json::to_vec(&hello).context("encode hello")?;
            write(stream.as_mut(), &bytes, MAX_HELLO, TIMEOUT)?;
            hello.check(&read(stream.as_mut(), MAX_HELLO, TIMEOUT)?)?;
            Ok(Self {
                failed: Cell::new(None),
                timeout: TIMEOUT,
                timings: Cell::new(None),
                stream,
                remote,
                network: net.clone(),
                peer,
                policy: path.to_owned(),
                daemon,
            })
        };
        session().or_kind(ErrorKind::PeerChanged)
    }

    /// The verified peer.
    pub fn peer(&self) -> &Device {
        &self.peer
    }

    /// The stable tailnet ID this session is pinned to.
    pub fn tailnet(&self) -> &str {
        &self.network.tailnet
    }

    /// Set the deadline for each subsequent frame (1 ms to 120 s).
    /// Does not change the peer, handshake, or identity lookup timeouts.
    pub fn set_frame_timeout(&mut self, timeout: Duration) -> crate::Result<()> {
        require!(
            (Duration::from_millis(1)..=Duration::from_secs(120)).contains(&timeout),
            InvalidArgument,
            "frame timeout outside 1 ms to 120 s"
        );
        self.timeout = timeout;
        Ok(())
    }

    /// Start or reset local timing collection.
    pub fn enable_timings(&mut self) {
        self.timings.set(Some(SessionTimings::default()));
    }
    /// Read the counters, or None when collection is disabled.
    pub fn timings(&self) -> Option<SessionTimings> {
        self.timings.get()
    }

    fn active(&self) -> crate::Result<()> {
        if let Some(kind) = self.failed.get() {
            return Err(Error::new(kind, "session already failed"));
        }
        Ok(())
    }

    fn finish<T>(
        &self,
        result: crate::Result<T>,
        start: Option<Instant>,
        charge: impl FnOnce(&mut SessionTimings, Duration),
    ) -> crate::Result<T> {
        if let (Some(start), Some(mut t)) = (start, self.timings.get()) {
            charge(&mut t, start.elapsed());
            self.timings.set(Some(t));
        }
        if let Err(e) = &result {
            self.failed.set(Some(e.kind()));
            self.stream.close();
        }
        result
    }

    /// Re-verify the peer with the daemon and reload the policy. Each call
    /// runs `tailscale status` and two `tailscale whois` lookups.
    pub fn check(&self) -> crate::Result<()> {
        self.active()?;
        let start = self.timings.get().map(|_| Instant::now());
        let check = || -> Result<()> {
            let peer = verify_from(self.daemon.as_ref(), &self.network, self.remote)?;
            require!(peer.id == self.peer.id, PeerChanged, "peer changed");
            Policy::load(&self.policy)?.check(&self.network.tailnet, &self.peer.id)?;
            Ok(())
        };
        self.finish(check().or_kind(ErrorKind::PeerChanged), start, |t, d| {
            t.verification += d
        })
    }

    /// Check, then send one frame.
    pub fn send(&mut self, data: &[u8]) -> crate::Result<()> {
        self.check()?;
        let start = self.timings.get().map(|_| Instant::now());
        let result = write(self.stream.as_mut(), data, MAX_FRAME, self.timeout)
            .or_kind(ErrorKind::Interrupted);
        self.finish(result, start, |t, d| t.writing += d)
    }

    /// Receive one frame, then check. A frame that arrives after the peer
    /// was excluded or lost its identity is discarded with an error, so
    /// nothing unchecked is ever returned. (There is no check before the
    /// read: it would only fail sooner, at the cost of a second daemon
    /// round per frame.)
    pub fn receive(&mut self) -> crate::Result<Vec<u8>> {
        self.active()?;
        let start = self.timings.get().map(|_| Instant::now());
        let result =
            read(self.stream.as_mut(), MAX_FRAME, self.timeout).or_kind(ErrorKind::Interrupted);
        let data = self.finish(result, start, |t, d| t.reading += d)?;
        self.check()?;
        Ok(data)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn kind_of(result: Result<()>) -> ErrorKind {
        let error = result.expect_err("expected an error");
        error
            .downcast_ref::<Error>()
            .expect("a kinded error")
            .kind()
    }

    fn hellos() -> (Hello, Hello) {
        let hello = |node: &str, target: &str| Hello {
            app: "draft/1".into(),
            node: node.into(),
            target: target.into(),
            tailnet: "a".into(),
            version: None,
        };
        (hello("x", "y"), hello("y", "x"))
    }

    #[test]
    fn reciprocal_identity() -> Result<()> {
        let (local, mut remote) = hellos();
        let bytes = |h: &Hello| serde_json::to_vec(h).unwrap();
        local.check(&bytes(&remote))?;
        remote.app = "tags/1".into();
        assert_eq!(
            kind_of(local.check(&bytes(&remote))),
            ErrorKind::AppMismatch
        );
        remote.app = local.app.clone();
        remote.node = "z".into();
        assert_eq!(
            kind_of(local.check(&bytes(&remote))),
            ErrorKind::PeerChanged
        );
        remote.node = "y".into();
        remote.tailnet = "b".into();
        assert_eq!(
            kind_of(local.check(&bytes(&remote))),
            ErrorKind::PeerChanged
        );
        assert_eq!(kind_of(local.check(b"not json")), ErrorKind::InvalidFrame);
        Ok(())
    }

    #[test]
    fn the_hello_is_the_0_1_hello_and_later_versions_ask_for_an_update() -> Result<()> {
        let (local, remote) = hellos();
        // Byte for byte what 0.1 sends, so 0.1 peers (which reject unknown
        // fields) keep accepting it during a rolling upgrade.
        assert_eq!(
            serde_json::to_string(&local)?,
            r#"{"app":"draft/1","tailnet":"a","node":"x","target":"y"}"#
        );
        let mut value = serde_json::to_value(&remote)?;
        value["version"] = 1.into();
        local.check(&serde_json::to_vec(&value)?)?;
        // A later version may also add fields this build does not know.
        value["version"] = 2.into();
        value["future"] = "field".into();
        let later = serde_json::to_vec(&value)?;
        assert_eq!(kind_of(local.check(&later)), ErrorKind::VersionMismatch);
        value["version"] = "two".into();
        assert_eq!(
            kind_of(local.check(&serde_json::to_vec(&value)?)),
            ErrorKind::VersionMismatch
        );
        // Unknown fields without a version bump stay an error.
        value = serde_json::to_value(&remote)?;
        value["extra"] = 1.into();
        assert_eq!(
            kind_of(local.check(&serde_json::to_vec(&value)?)),
            ErrorKind::InvalidFrame
        );
        Ok(())
    }
    #[test]
    fn bounded_frames() -> Result<()> {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut a = TcpStream::connect(l.local_addr()?)?;
        let mut b = l.accept()?.0;
        write(&mut a, b"ok", 2, TIMEOUT)?;
        assert_eq!(read(&mut b, 2, TIMEOUT)?, b"ok");
        assert!(write(&mut a, b"abc", 2, TIMEOUT).is_err());
        a.write_all(&u32::MAX.to_be_bytes())?;
        assert!(read(&mut b, MAX_FRAME, TIMEOUT).is_err());
        a.write_all(&[0, 0, 0, 2, 1])?;
        drop(a);
        assert!(read(&mut b, 2, TIMEOUT).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signals_do_not_break_a_frame() -> Result<()> {
        extern "C" fn ignore(_: libc::c_int) {}
        // A handler without SA_RESTART, as many apps install, makes Linux
        // fail a blocked socket read with EINTR.
        // SAFETY: installs a handler that does nothing; SIGUSR1 is unused
        // elsewhere in the tests.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut a = TcpStream::connect(l.local_addr()?)?;
        let mut b = l.accept()?.0;
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            // SAFETY: pthread_self has no preconditions.
            tx.send(unsafe { libc::pthread_self() }).unwrap();
            read(&mut b, 16, TIMEOUT)
        });
        let thread = rx.recv()?;
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(30));
            // SAFETY: the reader thread is alive until it receives a frame.
            assert_eq!(unsafe { libc::pthread_kill(thread, libc::SIGUSR1) }, 0);
        }
        write(&mut a, b"ok", 16, TIMEOUT)?;
        assert_eq!(reader.join().unwrap()?, b"ok");
        Ok(())
    }

    // Synthetic end-to-end sessions over loopback. Device "a" is 127.0.0.1
    // and device "b" is 127.0.0.2; each side has its own fake daemon and
    // policy file, as two real devices would.
    mod loopback {
        use std::collections::HashMap;
        use std::net::IpAddr;
        use std::net::TcpListener;
        use std::sync::Mutex;

        use serde_json::Value;
        use serde_json::json;
        use socket2::Domain;
        use socket2::Socket;
        use socket2::Type;

        use super::super::*;
        use crate::socket::dial;
        use crate::socket::listen;
        use crate::tailnet::discover_from;

        const A: &str = "127.0.0.1";
        const B: &str = "127.0.0.2";
        #[cfg(target_os = "linux")]
        const LOOPBACK: &str = "lo";
        #[cfg(target_os = "macos")]
        const LOOPBACK: &str = "lo0";

        struct Fake {
            status: Mutex<Value>,
            whois: Mutex<HashMap<IpAddr, Value>>,
        }

        impl Daemon for Fake {
            fn status(&self) -> Result<Value> {
                Ok(self.status.lock().unwrap().clone())
            }
            fn whois(&self, ip: IpAddr) -> Result<Value> {
                let replies = self.whois.lock().unwrap();
                replies
                    .get(&ip)
                    .cloned()
                    .context("whois failed")
                    .kind(ErrorKind::TailscaleUnavailable)
            }
        }

        fn node(id: &str, ip: &str) -> Value {
            json!({"ID":id, "DNSName":format!("{id}.example.ts.net."), "InNetworkMap":true,
                   "TailscaleIPs":[ip], "Online":true, "UserID":7})
        }

        fn whois(id: &str, ip: &str, local: bool) -> Value {
            let mut node = json!({"StableID":id, "Name":format!("{id}.example.ts.net"), "User":7,
                                  "Addresses":[format!("{ip}/32")]});
            // Like the real daemon: only this device's reply carries the
            // tailnet ID and MachineAuthorized.
            if local {
                node["StableTailnetID"] = json!("home");
                node["MachineAuthorized"] = json!(true);
            }
            json!({"Node":node})
        }

        struct Side {
            daemon: Arc<Fake>,
            net: Network,
            policy: PathBuf,
        }

        impl Side {
            fn new(dir: &Path, me: (&str, &str), peer: (&str, &str)) -> Result<Self> {
                let daemon = Arc::new(Fake {
                    status: Mutex::new(json!({
                        "BackendState":"Running",
                        "CurrentTailnet":{"StableID":"home", "MagicDNSSuffix":"example.ts.net"},
                        "Self":node(me.0, me.1),
                        "Peer":{"k":node(peer.0, peer.1)}
                    })),
                    whois: Mutex::new(HashMap::from([
                        (me.1.parse()?, whois(me.0, me.1, true)),
                        (peer.1.parse()?, whois(peer.0, peer.1, false)),
                    ])),
                });
                let net = discover_from(daemon.as_ref())?;
                let policy = dir.join(format!("{}.json", me.0));
                Policy::update(&policy, |p| p.pin(&net.tailnet))?;
                Ok(Self {
                    daemon,
                    net,
                    policy,
                })
            }

            fn exclude(&self, id: &str) -> Result<()> {
                Policy::update(&self.policy, |p| {
                    p.excluded.insert(id.into());
                    Ok::<_, anyhow::Error>(())
                })
            }

            fn app(&self, name: &str) -> crate::App {
                crate::App::new(name, &self.policy).unwrap()
            }

            fn accept(&self, listener: &TcpListener, app: &str) -> crate::Result<Session> {
                let stream = listener.accept().or_kind(ErrorKind::Listener)?.0;
                Session::open(
                    Link::tcp(stream),
                    self.daemon.clone(),
                    &self.net,
                    None,
                    app,
                    &self.policy,
                )
            }

            fn connect(&self, port: u16, app: &str) -> crate::Result<Session> {
                let stream = connect_from(self.net.me.ip, (self.net.peers[0].ip, port))
                    .or_kind(ErrorKind::Connect)?;
                let id = self.net.peers[0].id.clone();
                Session::open(
                    Link::tcp(stream),
                    self.daemon.clone(),
                    &self.net,
                    Some(&id),
                    app,
                    &self.policy,
                )
            }
        }

        // 127.0.0.2 routes over lo but is not an address lo owns, so the
        // client socket is bound by hand instead of through dial().
        fn connect_from(source: IpAddr, to: (IpAddr, u16)) -> Result<TcpStream> {
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
            socket.bind(&SocketAddr::new(source, 0).into())?;
            socket.connect(&SocketAddr::from(to).into())?;
            Ok(socket.into())
        }

        /// Linux and Windows answer on all of 127.0.0.0/8. macOS owns only
        /// 127.0.0.1 unless aliases are added, and without them these tests
        /// would wait forever for a connection that cannot be made.
        fn aliases() -> bool {
            let ok = ["127.0.0.2:0", "127.0.0.3:0", "127.0.0.4:0"]
                .iter()
                .all(|a| TcpListener::bind(a).is_ok());
            if !ok {
                eprintln!(
                    "skipped: needs loopback aliases, for example on macOS: \
                     for n in 2 3 4; do sudo ifconfig lo0 alias 127.0.0.$n up; done"
                );
            }
            ok
        }

        type Pair = (tempfile::TempDir, Side, Side, TcpListener);

        fn pair() -> Result<Option<Pair>> {
            if !aliases() {
                return Ok(None);
            }
            let dir = tempfile::tempdir()?;
            let a = Side::new(dir.path(), ("a", A), ("b", B))?;
            let b = Side::new(dir.path(), ("b", B), ("a", A))?;
            let listener = listen(&a.net, 0)?;
            Ok(Some((dir, a, b, listener)))
        }

        fn open(
            a: &Side,
            b: &Side,
            listener: &TcpListener,
            apps: (&str, &str),
        ) -> (crate::Result<Session>, crate::Result<Session>) {
            let port = listener.local_addr().unwrap().port();
            std::thread::scope(|s| {
                let server = s.spawn(|| a.accept(listener, apps.0));
                let client = b.connect(port, apps.1);
                (server.join().unwrap(), client)
            })
        }

        fn fails(result: crate::Result<Session>, kind: ErrorKind) {
            let error = result.err().expect("expected an error");
            assert_eq!(error.kind(), kind, "{error:?}");
        }

        #[test]
        fn exchange_frames_both_ways() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert_eq!(socket::interface(a.net.me.ip)?, LOOPBACK);
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (mut server, mut client) = (server?, client?);
            assert_eq!(server.peer().id, "b");
            assert_eq!(client.peer().id, "a");
            assert_eq!(server.tailnet(), "home");
            client.send(b"hello")?;
            assert_eq!(server.receive()?, b"hello");
            let big = vec![7; MAX_FRAME];
            std::thread::scope(|s| {
                let sender = s.spawn(|| server.send(&big));
                assert_eq!(client.receive().unwrap(), big);
                sender.join().unwrap()
            })?;
            assert!(client.send(&vec![0; MAX_FRAME + 1]).is_err());
            Ok(())
        }

        #[test]
        fn partial_frame_timeout_is_terminal() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (mut server, mut client) = (server?, client?);
            assert!(server.timings().is_none());
            server.enable_timings();
            assert!(server.set_frame_timeout(Duration::ZERO).is_err());
            assert!(server.set_frame_timeout(Duration::MAX).is_err());
            server.send(b"test")?;
            assert_eq!(client.receive()?, b"test");
            client.stream.write_all(&[0, 0, 0, 4, 1])?;
            server.set_frame_timeout(Duration::from_millis(30))?;
            assert_eq!(server.receive().unwrap_err().kind(), ErrorKind::Timeout);
            let t = server.timings().unwrap();
            assert!(t.reading >= Duration::from_millis(30) && !t.verification.is_zero());
            assert_eq!(
                server.send(b"retry").unwrap_err().kind(),
                ErrorKind::Timeout
            );
            assert_eq!(server.check().unwrap_err().kind(), ErrorKind::Timeout);
            assert!(client.receive().is_err());
            Ok(())
        }

        // Manual slow-link experiment: 2 MiB at about 1 Mbit/s.
        #[test]
        #[ignore = "takes about 29 seconds"]
        fn slow_frame_deadlines() -> Result<()> {
            let (_dir, a, b, listener) = pair()?.expect("loopback aliases required");
            for seconds in [12, 30] {
                let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
                let (mut server, mut client) = (server?, client?);
                server.set_frame_timeout(Duration::from_secs(seconds))?;
                server.enable_timings();
                std::thread::scope(|s| -> Result<()> {
                    let sender = s.spawn(|| -> std::io::Result<()> {
                        client.stream.write_all(&(MAX_FRAME as u32).to_be_bytes())?;
                        for _ in 0..128 {
                            std::thread::sleep(Duration::from_millis(125));
                            client.stream.write_all(&[7; 16384])?;
                        }
                        Ok(())
                    });
                    let result = server.receive();
                    println!(
                        "{seconds} s deadline, read {:?}",
                        server.timings().unwrap().reading
                    );
                    let sent = sender.join().unwrap();
                    if seconds == 12 {
                        assert_eq!(result.unwrap_err().kind(), ErrorKind::Timeout);
                    } else {
                        sent?;
                        assert_eq!(result?, vec![7; MAX_FRAME]);
                    }
                    Ok(())
                })?;
            }
            Ok(())
        }

        /// Accept one session through the public listener API and check
        /// that its stream blocks again. `prepare` puts the listener in the
        /// mode under test.
        fn blocks_again(prepare: impl FnOnce(&crate::Listener) -> Result<()>) -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            drop(listener);
            let app = a.app("draft/1");
            let listener = app.listen(&a.net, 0)?;
            let port = listener.local_addr()?.port();
            prepare(&listener)?;
            assert!(listener.try_accept()?.is_none());
            let (server, client) = std::thread::scope(|s| {
                let client = s.spawn(|| b.connect(port, "draft/1"));
                let incoming = loop {
                    match listener.try_accept()? {
                        Some(incoming) => break incoming,
                        None => std::thread::sleep(Duration::from_millis(5)),
                    }
                };
                // The pre-filter names the peer without asking the daemon.
                assert_eq!(incoming.peer(&a.net).map(|d| d.id.as_str()), Some("b"));
                assert_eq!(incoming.peer_addr().ip(), b.net.me.ip);
                let server = incoming.authenticate_with(a.daemon.clone(), &app, &a.net);
                Ok::<_, anyhow::Error>((server, client.join().unwrap()))
            })?;
            let (server, _client) = (server?, client?);
            let tcp = server.stream.as_any().downcast_ref::<TcpStream>().unwrap();
            let mut probe = tcp.try_clone()?;
            probe.set_read_timeout(Some(Duration::from_millis(100)))?;
            let started = Instant::now();
            assert!(probe.read(&mut [0; 1]).is_err());
            assert!(started.elapsed() >= Duration::from_millis(80));
            Ok(())
        }

        #[test]
        fn a_stream_from_a_polled_listener_blocks_again() -> Result<()> {
            // Apps poll a non-blocking listener so they can stop it. macOS
            // and Windows pass that mode on to accepted streams, which would
            // turn every wait for a frame into a busy loop.
            blocks_again(|listener| Ok(listener.set_nonblocking(true)?))
        }

        #[cfg(windows)]
        #[test]
        fn a_stream_from_an_event_selected_listener_blocks_again() -> Result<()> {
            use std::os::windows::io::AsRawSocket;

            use windows_sys::Win32::Networking::WinSock::FD_ACCEPT;
            use windows_sys::Win32::Networking::WinSock::WSACloseEvent;
            use windows_sys::Win32::Networking::WinSock::WSACreateEvent;
            use windows_sys::Win32::Networking::WinSock::WSAEventSelect;

            // Apps that wait on several sources register the listener with
            // WSAEventSelect. Accepted sockets inherit the registration, and
            // Windows refuses to make them blocking until it is cleared.
            // SAFETY: plain WinSock calls on a socket and an event this test
            // owns; the event is closed after the listener is gone.
            let event = unsafe { WSACreateEvent() };
            assert_ne!(event, 0);
            let result = blocks_again(|listener| {
                let status =
                    unsafe { WSAEventSelect(listener.as_raw_socket() as _, event, FD_ACCEPT as _) };
                anyhow::ensure!(status == 0, "WSAEventSelect failed");
                Ok(())
            });
            unsafe { WSACloseEvent(event) };
            result
        }

        /// Sessions over a local socket pair, as an embedded node hands
        /// them over. Needs no network and no loopback aliases.
        #[cfg(unix)]
        #[test]
        fn sessions_run_over_bridged_local_sockets() -> Result<()> {
            use std::os::unix::net::UnixStream;
            let dir = tempfile::tempdir()?;
            let a = Side::new(dir.path(), ("a", A), ("b", B))?;
            let b = Side::new(dir.path(), ("b", B), ("a", A))?;
            let link = |stream: UnixStream, local: &str, remote: &str| -> std::io::Result<Link> {
                Ok(Link {
                    stream: Box::new(stream),
                    local: local.parse().unwrap(),
                    remote: remote.parse().unwrap(),
                })
            };
            let (left, right) = UnixStream::pair()?;
            let (server, client) = std::thread::scope(|s| {
                let server = s.spawn(|| {
                    Session::open(
                        link(left, A, B),
                        a.daemon.clone(),
                        &a.net,
                        None,
                        "draft/1",
                        &a.policy,
                    )
                });
                let client = Session::open(
                    link(right, B, A),
                    b.daemon.clone(),
                    &b.net,
                    Some("a"),
                    "draft/1",
                    &b.policy,
                );
                (server.join().unwrap(), client)
            });
            let (mut server, mut client) = (server?, client?);
            assert_eq!(server.peer().id, "b");
            let big = vec![3; MAX_FRAME];
            std::thread::scope(|s| {
                let sender = s.spawn(|| client.send(&big));
                assert_eq!(server.receive().unwrap(), big);
                sender.join().unwrap()
            })?;
            // Checks still run against the recorded peer address.
            a.exclude("b")?;
            assert_eq!(server.check().unwrap_err().kind(), ErrorKind::Excluded);
            // A link claiming the wrong local address is refused.
            let (left, _right) = UnixStream::pair()?;
            let wrong = Session::open(
                link(left, B, B),
                a.daemon.clone(),
                &a.net,
                None,
                "draft/1",
                &a.policy,
            );
            assert_eq!(wrong.err().unwrap().kind(), ErrorKind::LocalIdentityChanged);
            Ok(())
        }

        #[test]
        fn apps_keep_separate_namespaces() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let (server, client) = open(&a, &b, &listener, ("draft/1", "tags/1"));
            fails(server, ErrorKind::AppMismatch);
            fails(client, ErrorKind::AppMismatch);
            Ok(())
        }

        #[test]
        fn exclusion_while_connected_stops_both_directions() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (mut server, mut client) = (server?, client?);
            client.send(b"before")?;
            assert_eq!(server.receive()?, b"before");
            a.exclude("b")?;
            assert_eq!(server.check().unwrap_err().kind(), ErrorKind::Excluded);
            assert_eq!(server.send(b"x").unwrap_err().kind(), ErrorKind::Excluded);
            assert_eq!(client.receive().unwrap_err().kind(), ErrorKind::Interrupted);
            assert_eq!(server.receive().unwrap_err().kind(), ErrorKind::Excluded);
            // The peer's own policy is independent; it fails on transport.
            Ok(())
        }

        #[test]
        fn frame_in_flight_when_excluded_is_discarded() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (mut server, mut client) = (server?, client?);
            std::thread::scope(|s| {
                let waiting = s.spawn(|| server.receive());
                std::thread::sleep(Duration::from_millis(200));
                a.exclude("b").unwrap();
                client.send(b"late").unwrap();
                let error = waiting.join().unwrap().unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Excluded);
            });
            Ok(())
        }

        #[test]
        fn disabled_or_unpinned_policy_refuses() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            Policy::update(&a.policy, |p| {
                p.enabled = false;
                Ok::<_, anyhow::Error>(())
            })?;
            let (server, _client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            fails(server, ErrorKind::SyncOff);
            fs::remove_file(&b.policy)?;
            assert!(!Policy::load(&b.policy)?.allows("home", "a"));
            fails(
                b.app("draft/1").connect(&b.net, &b.net.peers[0], 1),
                ErrorKind::NotPinned,
            );
            // A peer that is not in the network is refused before dialing.
            let stranger = Device::new("z", "z", "127.0.0.9".parse()?, true);
            fails(
                b.app("draft/1").connect(&b.net, &stranger, 1),
                ErrorKind::UnknownPeer,
            );
            Ok(())
        }

        #[test]
        fn missing_or_changed_peer_identity_refuses() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let peer: IpAddr = B.parse()?;
            a.daemon.whois.lock().unwrap().remove(&peer);
            fails(
                open(&a, &b, &listener, ("draft/1", "draft/1")).0,
                ErrorKind::TailscaleUnavailable,
            );
            a.daemon
                .whois
                .lock()
                .unwrap()
                .insert(peer, whois("c", B, false));
            fails(
                open(&a, &b, &listener, ("draft/1", "draft/1")).0,
                ErrorKind::PeerChanged,
            );
            let anonymous = json!({"Node":{"Name":"b.example.ts.net", "User":7, "MachineAuthorized":true, "Addresses":["127.0.0.2/32"]}});
            a.daemon.whois.lock().unwrap().insert(peer, anonymous);
            fails(
                open(&a, &b, &listener, ("draft/1", "draft/1")).0,
                ErrorKind::PeerChanged,
            );
            // The connecting side checks the listener the same way.
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            b.daemon.whois.lock().unwrap().remove(&A.parse()?);
            fails(
                open(&a, &b, &listener, ("draft/1", "draft/1")).1,
                ErrorKind::TailscaleUnavailable,
            );
            Ok(())
        }

        #[test]
        fn peer_removed_or_readdressed_mid_session_stops_it() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (server, _client) = (server?, client?);
            server.check()?;
            a.daemon.status.lock().unwrap()["Peer"]["k"]["ID"] = json!("new-owner");
            assert_eq!(server.check().unwrap_err().kind(), ErrorKind::PeerChanged);
            // Further identity changes need a fresh verification because the session is closed.
            let verify_error = || {
                verify_from(a.daemon.as_ref(), &a.net, server.remote)
                    .or_kind(ErrorKind::PeerChanged)
                    .unwrap_err()
                    .kind()
            };
            a.daemon.status.lock().unwrap()["Peer"] = Value::Null;
            assert_eq!(verify_error(), ErrorKind::PeerChanged);
            // A whole account switch: both the status and this device's
            // whois reply name the new tailnet.
            a.daemon.status.lock().unwrap()["CurrentTailnet"]["StableID"] = json!("work");
            assert_eq!(verify_error(), ErrorKind::TailscaleUnavailable);
            let me: IpAddr = A.parse()?;
            a.daemon.whois.lock().unwrap().get_mut(&me).unwrap()["Node"]["StableTailnetID"] =
                json!("work");
            assert_eq!(verify_error(), ErrorKind::TailnetChanged);
            Ok(())
        }

        #[test]
        fn local_address_reuse_is_not_a_peer() -> Result<()> {
            let Some((_dir, a, _b, listener)) = pair()? else {
                return Ok(());
            };
            let port = listener.local_addr()?.port();
            // A local process using this device's own Tailscale address.
            let me = a.net.me.clone();
            std::thread::scope(|s| {
                let server = s.spawn(|| a.accept(&listener, "draft/1"));
                let _local = dial(&a.net, &me, port, TIMEOUT).unwrap();
                fails(server.join().unwrap(), ErrorKind::UnknownPeer);
            });
            // Another loopback address that no daemon vouches for.
            std::thread::scope(|s| {
                let server = s.spawn(|| a.accept(&listener, "draft/1"));
                let _local = connect_from("127.0.0.3".parse().unwrap(), (me.ip, port)).unwrap();
                fails(server.join().unwrap(), ErrorKind::UnknownPeer);
            });
            Ok(())
        }

        #[test]
        fn listener_on_another_address_is_the_wrong_endpoint() -> Result<()> {
            let Some((_dir, a, b, _listener)) = pair()? else {
                return Ok(());
            };
            let other = TcpListener::bind("127.0.0.4:0")?;
            let port = other.local_addr()?.port();
            std::thread::scope(|s| {
                let server = s.spawn(|| a.accept(&other, "draft/1"));
                let _c = connect_from(b.net.me.ip, ("127.0.0.4".parse().unwrap(), port)).unwrap();
                fails(server.join().unwrap(), ErrorKind::LocalIdentityChanged);
            });
            Ok(())
        }

        #[test]
        fn listener_rebinds_after_restart_but_never_shares_a_live_port() -> Result<()> {
            let Some((_dir, a, b, listener)) = pair()? else {
                return Ok(());
            };
            let port = listener.local_addr()?.port();
            let in_use = a.app("draft/1").listen(&a.net, port).unwrap_err();
            assert_eq!(in_use.kind(), ErrorKind::AddressInUse);
            assert!(in_use.is_listener());
            let (server, client) = open(&a, &b, &listener, ("draft/1", "draft/1"));
            let (server, client) = (server?, client?);
            // Closing the server end first leaves its side in TIME_WAIT.
            drop(server);
            std::thread::sleep(Duration::from_millis(50));
            drop(client);
            drop(listener);
            let again = listen(&a.net, port)?;
            assert_eq!(again.local_addr()?.port(), port);
            assert!(listen(&a.net, port).is_err());
            Ok(())
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn interface_lookup_requires_an_owned_address() {
            // Linux routes all of 127.0.0.0/8 over lo without owning it;
            // macOS owns 127.0.0.2 once it is aliased for these tests.
            #[cfg(target_os = "linux")]
            assert!(socket::interface("127.0.0.2".parse().unwrap()).is_err());
            assert!(socket::interface("192.0.2.1".parse().unwrap()).is_err());
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn sockets_are_bound_to_the_interface_that_owns_the_address() -> Result<()> {
            // The kernel then routes only through that interface, so a
            // connection to a peer address can never follow a LAN, a second
            // VPN or CGNAT route that overlaps 100.64.0.0/10. (Same-host
            // traffic still reaches a bound listener; verification rejects
            // it, see local_address_reuse_is_not_a_peer.) Needs only
            // 127.0.0.1, so it runs on a stock Mac too.
            let me = Device::new("a", "a", A.parse()?, true);
            let net = Network::new(me.clone(), Vec::new(), "home");
            let listener = listen(&net, 0)?;
            let stream = dial(&net, &me, listener.local_addr()?.port(), TIMEOUT)?;
            assert_eq!(stream.local_addr()?.ip(), me.ip);
            let (listener, stream) = (Socket::from(listener), Socket::from(stream));
            #[cfg(target_os = "linux")]
            for socket in [&listener, &stream] {
                assert_eq!(socket.device()?, Some(LOOPBACK.as_bytes().to_vec()));
            }
            #[cfg(target_os = "macos")]
            for socket in [&listener, &stream] {
                assert_eq!(socket.device_index_v4()?, Some(socket::index(LOOPBACK)?));
            }
            Ok(())
        }
    }
}
