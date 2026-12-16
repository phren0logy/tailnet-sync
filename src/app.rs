//! The app-facing entry points: one [`App`] per app string and policy file.
use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::Device;
use crate::Network;
use crate::Policy;
use crate::Session;
use crate::Status;
#[cfg(test)]
use crate::error::ErrorKind;
use crate::error::Result;
use crate::error::require;
use crate::session::Link;
use crate::status;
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
/// [`AppMismatch`](crate::ErrorKind::AppMismatch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    name: String,
    policy: PathBuf,
}

impl App {
    /// Fails with [`InvalidArgument`](crate::ErrorKind::InvalidArgument) for an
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
    /// [`PolicyRead`](crate::ErrorKind::PolicyRead).
    pub fn status(&self, net: Option<&Network>) -> Result<Status> {
        Ok(status::snapshot(&Policy::load(&self.policy)?, net))
    }
}

/// One accepted, not yet authenticated connection. Dropping it closes the
/// connection.
pub struct Incoming {
    link: Link,
    addr: SocketAddr,
    daemon: Arc<dyn Daemon>,
}

impl Incoming {
    pub(crate) fn embedded(link: Link, addr: SocketAddr, daemon: Arc<dyn Daemon>) -> Self {
        Self { link, addr, daemon }
    }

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
    /// hellos. Queries the embedded node and can wait up to the 12 second
    /// frame deadline for the peer, so call it off any thread that must
    /// stay responsive. An error concerns this connection only.
    pub fn authenticate(self, app: &App, net: &Network) -> Result<Session> {
        Session::open(
            Ok(self.link),
            self.daemon,
            net,
            None,
            &app.name,
            &app.policy,
        )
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
