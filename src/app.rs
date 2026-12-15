//! The app-facing entry points: one [`App`] per app string and policy file.
use std::fmt;
use std::io::ErrorKind as IoKind;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::Device;
use crate::Network;
use crate::Policy;
use crate::Session;
use crate::Status;
use crate::error::ErrorKind;
use crate::error::Kind;
use crate::error::Result;
use crate::error::require;
use crate::session::Link;
use crate::session::TIMEOUT;
use crate::socket;
use crate::status;
use crate::tailnet::Cli;
use crate::tailnet::Daemon;

/// The longest app string accepted. The hello that carries it is capped at
/// 2 KiB.
const MAX_APP: usize = 256;

/// One app's sync identity: its app string and its policy file.
///
/// The app string names the protocol, version and namespace, such as
/// `"notes/1"`. Both ends must use exactly the same string, so change it
/// when the app's wire format changes. Different apps (or test runs) must
/// use different strings; a session between two strings always fails with
/// [`AppMismatch`](ErrorKind::AppMismatch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    name: String,
    policy: PathBuf,
}

impl App {
    /// Fails with [`InvalidArgument`](ErrorKind::InvalidArgument) for an
    /// empty or overlong app string, one with control characters or
    /// surrounding spaces, or a policy path without a file name.
    pub fn new(name: impl Into<String>, policy: impl Into<PathBuf>) -> Result<Self> {
        let name = name.into();
        let policy = policy.into();
        require!(
            !name.is_empty()
                && name.len() <= MAX_APP
                && name.trim() == name
                && !name.contains(char::is_control),
            InvalidArgument,
            "invalid app string"
        );
        require!(
            policy.file_name().is_some(),
            InvalidArgument,
            "the policy path needs a file name"
        );
        Ok(Self { name, policy })
    }

    /// The app string.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// This app's policy file. Read and change it with [`Policy::load`] and
    /// [`Policy::update`].
    pub fn policy_path(&self) -> &Path {
        &self.policy
    }

    /// Listen on this device's Tailscale address only.
    ///
    /// On Linux and macOS the listener is also bound to the interface that
    /// owns that address (`tailscale0` or a `utun` device), so traffic
    /// arriving on a LAN or another VPN never reaches it. Windows binds the
    /// address; its strong host model keeps that traffic on the Tailscale
    /// adapter. `SO_REUSEADDR` (Unix only) lets a restarted app rebind while
    /// old connections are in `TIME_WAIT`; it never lets a second listener
    /// share a live port. Fails with [`AddressInUse`](ErrorKind::AddressInUse)
    /// or [`Bind`](ErrorKind::Bind), for example in Tailscale's
    /// userspace-networking mode, where no interface owns the address.
    pub fn listen(&self, net: &Network, port: u16) -> Result<Listener> {
        let inner = socket::listen(net, port).or_kind(ErrorKind::Bind)?;
        Ok(Listener { inner })
    }

    /// Connect to `peer`, a member of `net.peers`, from this device's
    /// Tailscale address, and authenticate the session.
    pub fn connect(&self, net: &Network, peer: &Device, port: u16) -> Result<Session> {
        self.precheck(net, peer)?;
        let stream = socket::dial(net, peer, port, TIMEOUT).or_kind(ErrorKind::Connect)?;
        Session::open(
            Link::tcp(stream),
            Arc::new(Cli),
            net,
            Some(&peer.id),
            &self.name,
            &self.policy,
        )
    }

    /// Refuse a peer outside the network, or one the policy does not
    /// allow, before dialing.
    pub(crate) fn precheck(&self, net: &Network, peer: &Device) -> Result<()> {
        require!(
            net.peers.contains(peer),
            UnknownPeer,
            "the peer is not in this network"
        );
        Policy::load(&self.policy)?.check(&net.tailnet, &peer.id)
    }

    /// A read-only snapshot for a sync screen, from the app's latest
    /// discovery result (`None` when discovery failed) and the policy file.
    /// It runs no Tailscale command and never writes or pins. Fails only with
    /// [`PolicyRead`](ErrorKind::PolicyRead).
    pub fn status(&self, net: Option<&Network>) -> Result<Status> {
        Ok(status::snapshot(&Policy::load(&self.policy)?, net))
    }
}

/// A listener on this device's Tailscale address, from [`App::listen`].
///
/// Accepting is cheap: it never calls Tailscale or reads from the peer.
/// Authenticate each [`Incoming`] connection separately, on a worker thread
/// if the accepting thread must stay responsive.
///
/// The OS socket is available (`AsFd` on Unix, `AsSocket` on Windows) so an
/// app can wait on it together with other events.
#[derive(Debug)]
pub struct Listener {
    inner: TcpListener,
}

impl Listener {
    /// Wait for the next connection. In non-blocking mode this polls every
    /// 10 ms. An error always means the listening socket failed; rebuild it.
    pub fn accept(&self) -> Result<Incoming> {
        loop {
            match self.try_accept()? {
                Some(incoming) => return Ok(incoming),
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// The next waiting connection, or `None` if there is none (use with
    /// [`set_nonblocking(true)`](Self::set_nonblocking)). An error always
    /// means the listening socket failed; rebuild it.
    pub fn try_accept(&self) -> Result<Option<Incoming>> {
        loop {
            match self.inner.accept() {
                Ok((stream, addr)) => {
                    return Ok(Some(Incoming {
                        pending: Pending::Tcp(stream),
                        addr,
                        daemon: Arc::new(Cli),
                    }));
                }
                Err(e) if e.kind() == IoKind::Interrupted => {}
                Err(e) if e.kind() == IoKind::WouldBlock => return Ok(None),
                // A connection that was reset before we accepted it is that
                // connection's problem, not the listener's.
                Err(e)
                    if matches!(
                        e.kind(),
                        IoKind::ConnectionAborted | IoKind::ConnectionReset
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e).or_kind(ErrorKind::Listener),
            }
        }
    }

    /// Switch between blocking and polling. Accepted connections are always
    /// returned to blocking mode when they are authenticated.
    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<()> {
        self.inner
            .set_nonblocking(nonblocking)
            .or_kind(ErrorKind::Listener)
    }

    /// The bound address and port.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.inner.local_addr().or_kind(ErrorKind::Listener)
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for Listener {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.inner.as_fd()
    }
}

#[cfg(unix)]
impl std::os::fd::AsRawFd for Listener {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.inner.as_raw_fd()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for Listener {
    fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
        self.inner.as_socket()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for Listener {
    fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        self.inner.as_raw_socket()
    }
}

/// One accepted, not yet authenticated connection. Dropping it closes the
/// connection.
pub struct Incoming {
    pending: Pending,
    addr: SocketAddr,
    daemon: Arc<dyn Daemon>,
}

enum Pending {
    Tcp(TcpStream),
    #[cfg_attr(not(feature = "embedded"), allow(dead_code))]
    Ready(Link),
}

impl Incoming {
    #[cfg(feature = "embedded")]
    pub(crate) fn embedded(link: Link, addr: SocketAddr, daemon: Arc<dyn Daemon>) -> Self {
        Self {
            pending: Pending::Ready(link),
            addr,
            daemon,
        }
    }
}

impl Incoming {
    /// The address the connection comes from.
    pub fn peer_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The device in `net` that uses this address, if any. A cheap,
    /// advisory pre-filter only: it calls no daemon, and
    /// [`authenticate`](Self::authenticate) repeats every check.
    pub fn peer<'a>(&self, net: &'a Network) -> Option<&'a Device> {
        net.peers.iter().find(|p| p.ip == self.addr.ip())
    }

    /// Verify the peer with Tailscale, check the policy and exchange
    /// hellos. Runs Tailscale commands and can wait up to the 12 second
    /// frame deadline for the peer, so call it off any thread that must
    /// stay responsive. An error concerns this connection only.
    pub fn authenticate(self, app: &App, net: &Network) -> Result<Session> {
        let daemon = self.daemon.clone();
        self.authenticate_with(daemon, app, net)
    }

    pub(crate) fn authenticate_with(
        self,
        daemon: Arc<dyn Daemon>,
        app: &App,
        net: &Network,
    ) -> Result<Session> {
        let link = match self.pending {
            Pending::Tcp(stream) => Link::tcp(stream),
            Pending::Ready(link) => Ok(link),
        };
        Session::open(link, daemon, net, None, &app.name, &app.policy)
    }
}

impl fmt::Debug for Incoming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Incoming")
            .field("addr", &self.addr)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_strings_are_checked_once() {
        assert!(App::new("notes/1", "dir/policy.json").is_ok());
        for name in ["", " notes", "notes\n", &"x".repeat(MAX_APP + 1)] {
            let error = App::new(name, "policy.json").unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidArgument, "{name:?}");
        }
        assert_eq!(
            App::new("notes/1", "/").unwrap_err().kind(),
            ErrorKind::InvalidArgument
        );
    }

    #[test]
    fn status_reads_only_the_policy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = App::new("notes/1", dir.path().join("policy.json"))?;
        assert_eq!(app.status(None)?.state, crate::State::NotPinned);
        assert!(!app.policy_path().exists(), "status must not write");
        std::fs::write(app.policy_path(), "{")?;
        assert_eq!(app.status(None).unwrap_err().kind(), ErrorKind::PolicyRead);
        Ok(())
    }
}
