//! Prototype: an embedded Tailscale node exchanging frames with a desktop
//! running the `exchange` example. This is the phone design, run on a
//! desktop first.
//!
//!   cargo run --features embedded --example node -- connect <peer-name>
//!   cargo run --features embedded --example node -- listen [count]
//!   cargo run --features embedded --example node -- interrupt <peer-name>
//!
//! `interrupt` checks that `Node::interrupt` ends a pending accept, a
//! pending connect and an open session promptly. The peer should run
//! `exchange listen 2`.
//!
//! The node keeps its state in `$TSN_STATE` (default
//! `~/.local/state/tailnet-sync-node`) and joins the tailnet as
//! `tailnet-sync-node`. The first run prints a login URL to open. Remove
//! the device in the Tailscale admin console when done.
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use tailnet_sync::App;
use tailnet_sync::ErrorKind;
use tailnet_sync::MAX_FRAME;
use tailnet_sync::Policy;
use tailnet_sync::embedded::Node;
use tailnet_sync::embedded::NodeState;

const PORT: u16 = 49390;
const APP: &str = "tailnet-sync-smoke/1";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let state = std::env::var_os("TSN_STATE").map_or_else(
        || {
            let home = std::env::var_os("HOME").expect("HOME");
            std::path::PathBuf::from(home).join(".local/state/tailnet-sync-node")
        },
        Into::into,
    );
    let node = Node::start(&state, "tailnet-sync-node", false)?;
    let started = Instant::now();
    let mut shown = None;
    loop {
        let state = node.state()?;
        if state.is_ready() {
            break;
        }
        if let NodeState::NeedsLogin { url: Some(url) } = &state
            && shown.as_ref() != Some(url)
        {
            println!("node: log in at {url}");
            shown = Some(url.clone());
        }
        ensure!(
            started.elapsed() < Duration::from_secs(600),
            "not ready after 10 minutes ({state:?})"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // A running node can need a moment before its peers appear.
    let net = loop {
        let net = node.discover()?;
        if !net.peers.is_empty() || started.elapsed() > Duration::from_secs(30) {
            break net;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    println!(
        "node: running as {} ({}), {} eligible peers: {}",
        net.me.name,
        net.me.ip,
        net.peers.len(),
        net.peers
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let dir = tempfile::tempdir()?;
    let app = App::new(APP, dir.path().join("policy.json"))?;
    Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;
    match args.first().map(String::as_str) {
        Some("connect") => {
            let name = args.get(1).context("connect needs a peer name")?;
            let peer = net
                .peers
                .iter()
                .find(|p| &p.name == name)
                .with_context(|| format!("{name} is not an eligible peer"))?;
            let started = Instant::now();
            let mut session = node.connect(&app, &net, peer, PORT)?;
            for size in [0, 5, 1024 * 1024, MAX_FRAME] {
                let frame: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
                session.send(&frame)?;
                ensure!(session.receive()? == frame, "echo of {size} bytes differs");
            }
            println!(
                "node: 4 frames echoed by {} in {} ms",
                session.peer().name,
                started.elapsed().as_millis()
            );
        }
        Some("listen") => {
            let count: usize = args.get(1).map_or(Ok(1), |n| n.parse())?;
            let listener = node.listen(PORT)?;
            println!("node: listening on port {PORT} for {count} session(s)");
            for _ in 0..count {
                let incoming = listener.accept()?;
                let started = Instant::now();
                let mut session = match incoming.authenticate(&app, &net) {
                    Ok(session) => session,
                    Err(e) => {
                        println!("node: refused a connection ({:?}): {e}", e.kind());
                        continue;
                    }
                };
                let mut frames = 0;
                while let Ok(frame) = session.receive() {
                    session.send(&frame)?;
                    frames += 1;
                }
                println!(
                    "node: echoed {frames} frames for {} in {} ms",
                    session.peer().name,
                    started.elapsed().as_millis()
                );
            }
        }
        Some("interrupt") => {
            let name = args.get(1).context("interrupt needs a peer name")?;
            let peer = net
                .peers
                .iter()
                .find(|p| &p.name == name)
                .with_context(|| format!("{name} is not an eligible peer"))?;
            // Interrupt `body` from another thread after `delay`, and report
            // how long the call took to fail and with which kind.
            let check = |what: &str, delay: u64, body: &dyn Fn() -> tailnet_sync::Result<()>| {
                let started = Instant::now();
                let result = std::thread::scope(|s| {
                    s.spawn(|| {
                        std::thread::sleep(Duration::from_millis(delay));
                        node.interrupt();
                    });
                    body()
                });
                let kind = result.as_ref().err().map(|e| e.kind());
                println!(
                    "node: {what} ended after {} ms: {kind:?}",
                    started.elapsed().as_millis()
                );
                ensure!(kind == Some(ErrorKind::Interrupted), "{what}: {result:?}");
                Ok(())
            };
            check("pending accept", 1000, &|| {
                node.listen(PORT)?.accept().map(drop)
            })?;
            // A dial to an offline device waits until the frame deadline
            // unless interrupted.
            match net.peers.iter().find(|p| !p.online) {
                Some(asleep) => check(
                    &format!("pending connect to {}", asleep.name),
                    1000,
                    &|| node.connect(&app, &net, asleep, PORT).map(drop),
                )?,
                None => println!("node: no offline peer; skipping the pending connect check"),
            }
            check("open session", 1500, &|| {
                let mut session = node.connect(&app, &net, peer, PORT)?;
                let frame = vec![7u8; 64 * 1024];
                loop {
                    session.send(&frame)?;
                    session.receive()?;
                }
            })?;
            // The node still works afterwards.
            let mut session = node.connect(&app, &net, peer, PORT)?;
            session.send(b"after")?;
            ensure!(
                session.receive()? == b"after",
                "echo after interrupts differs"
            );
            println!("node: a new session works after the interrupts");
        }
        _ => println!("usage: node connect <peer> | listen [count] | interrupt <peer>"),
    }
    Ok(())
}
