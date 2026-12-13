//! A short-lived exchange over a Tailscale socket. Both endpoints consult their
//! own daemon. A hello is a consistency check, never an identity credential.
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;

use crate::Device;
use crate::Network;
use crate::Policy;
use crate::verify;

pub const MAX_FRAME: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(12);
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Hello {
    app: String,
    tailnet: String,
    node: String,
    target: String,
}

impl Hello {
    fn check(&self, other: &Self) -> Result<()> {
        ensure!(
            other.app == self.app
                && other.tailnet == self.tailnet
                && other.node == self.target
                && other.target == self.node,
            "peer or protocol mismatch"
        );
        Ok(())
    }
}
fn remaining(end: Instant) -> Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|v| !v.is_zero())
        .context("frame timed out")
}
fn write(stream: &mut TcpStream, data: &[u8], limit: usize) -> Result<()> {
    ensure!(data.len() <= limit, "oversized frame");
    let end = Instant::now() + TIMEOUT;
    for mut bytes in [&(data.len() as u32).to_be_bytes()[..], data] {
        while !bytes.is_empty() {
            stream.set_write_timeout(Some(remaining(end)?))?;
            let n = stream.write(bytes)?;
            ensure!(n != 0, "connection closed");
            bytes = &bytes[n..];
        }
    }
    Ok(())
}
fn read(stream: &mut TcpStream, limit: usize) -> Result<Vec<u8>> {
    let end = Instant::now() + TIMEOUT;
    let mut fill = |mut bytes: &mut [u8]| -> Result<()> {
        while !bytes.is_empty() {
            stream.set_read_timeout(Some(remaining(end)?))?;
            let n = stream.read(bytes)?;
            ensure!(n != 0, "incomplete frame");
            bytes = &mut bytes[n..];
        }
        Ok(())
    };
    let mut size = [0; 4];
    fill(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    ensure!(len <= limit, "oversized frame");
    let mut bytes = vec![0; len];
    fill(&mut bytes)?;
    Ok(bytes)
}

/// Discard the session after any error. The app owns retries and durable receipts.
pub struct Session {
    stream: TcpStream,
    network: Network,
    peer: Device,
    policy: PathBuf,
}
impl Session {
    pub fn tailnet(&self) -> &str {
        &self.network.tailnet
    }
    pub fn connect(
        net: &Network,
        peer: &Device,
        port: u16,
        app: &str,
        path: &Path,
    ) -> Result<Self> {
        ensure!(
            net.peers.contains(peer) && Policy::load(path)?.allows(&net.tailnet, &peer.id),
            "peer not allowed"
        );
        let stream = TcpStream::connect_timeout(&SocketAddr::new(peer.ip, port), TIMEOUT)?;
        Self::open(stream, net, Some(&peer.id), app, path)
    }
    pub fn accept(stream: TcpStream, net: &Network, app: &str, path: &Path) -> Result<Self> {
        Self::open(stream, net, None, app, path)
    }
    fn open(
        mut stream: TcpStream,
        net: &Network,
        expected: Option<&str>,
        app: &str,
        path: &Path,
    ) -> Result<Self> {
        ensure!(
            !app.is_empty() && stream.local_addr()?.ip() == net.me.ip,
            "wrong local endpoint"
        );
        let peer = verify(net, stream.peer_addr()?.ip())?;
        ensure!(
            expected.is_none_or(|id| id == peer.id)
                && Policy::load(path)?.allows(&net.tailnet, &peer.id),
            "peer not allowed"
        );
        let hello = Hello {
            app: app.into(),
            tailnet: net.tailnet.clone(),
            node: net.me.id.clone(),
            target: peer.id.clone(),
        };
        write(&mut stream, &serde_json::to_vec(&hello)?, 2048)?;
        hello.check(&serde_json::from_slice(&read(&mut stream, 2048)?)?)?;
        Ok(Self {
            stream,
            network: net.clone(),
            peer,
            policy: path.to_owned(),
        })
    }
    pub fn peer(&self) -> &Device {
        &self.peer
    }
    pub fn check(&self) -> Result<()> {
        ensure!(
            verify(&self.network, self.stream.peer_addr()?.ip())?.id == self.peer.id,
            "peer changed"
        );
        ensure!(
            Policy::load(&self.policy)?.allows(&self.network.tailnet, &self.peer.id),
            "sync paused"
        );
        Ok(())
    }
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        self.check()?;
        write(&mut self.stream, data, MAX_FRAME)
    }
    pub fn receive(&mut self) -> Result<Vec<u8>> {
        self.check()?;
        let data = read(&mut self.stream, MAX_FRAME)?;
        self.check()?;
        Ok(data)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reciprocal_identity() -> Result<()> {
        let local = Hello {
            app: "draft/1".into(),
            node: "x".into(),
            target: "y".into(),
            tailnet: "a".into(),
        };
        let mut remote = Hello {
            app: "draft/1".into(),
            node: "y".into(),
            target: "x".into(),
            tailnet: "a".into(),
        };
        local.check(&remote)?;
        remote.app = "tags/1".into();
        assert!(local.check(&remote).is_err());
        remote.app = local.app.clone();
        remote.node = "z".into();
        assert!(local.check(&remote).is_err());
        remote.node = "y".into();
        remote.tailnet = "b".into();
        assert!(local.check(&remote).is_err());
        Ok(())
    }
    #[test]
    fn bounded_frames() -> Result<()> {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut a = TcpStream::connect(l.local_addr()?)?;
        let mut b = l.accept()?.0;
        write(&mut a, b"ok", 2)?;
        assert_eq!(read(&mut b, 2)?, b"ok");
        assert!(write(&mut a, b"abc", 2).is_err());
        a.write_all(&u32::MAX.to_be_bytes())?;
        assert!(read(&mut b, MAX_FRAME).is_err());
        a.write_all(&[0, 0, 0, 2, 1])?;
        drop(a);
        assert!(read(&mut b, 2).is_err());
        Ok(())
    }
}
