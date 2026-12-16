//! Set TSN_STATE to a private per-install directory. The node prints a login URL on first use.
//! Smoke test between two real devices on the same tailnet.
//!
//! On one device:     cargo run --example exchange -- listen [count]
//! On the other:      cargo run --example exchange -- connect <peer-name>
//! Or, to measure:    cargo run --release --example exchange -- bench <peer-name> [count]
//!
//! The listener echoes every frame from `count` sessions (default 1). The
//! connecting side sends frames of 0 bytes, 5 bytes, 1 MiB and `MAX_FRAME`
//! and checks each echo. Both sides use a throwaway policy file and the
//! namespace `tailnet-sync-smoke/1` on port 49390, so no app data is touched.
//! `bench` times `Session::check` on this device, then `count` round trips
//! (default 50) of 1 KiB frames. Each round trip includes the identity and
//! policy checks on both devices.
#[path = "support/notes.rs"]
mod notes;
use std::time::{Duration, Instant};

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use tailnet_sync::App;
use tailnet_sync::MAX_FRAME;
use tailnet_sync::Policy;
use tailnet_sync::{ErrorKind, Node, NodeState};

const PORT: u16 = 49390;
const APP: &str = "tailnet-sync-smoke/1";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Unknown commands must not start or register a node.
    ensure!(
        matches!(
            args.first().map(String::as_str),
            Some("listen" | "connect" | "bench" | "interrupt")
        ),
        "usage: exchange listen [count] | connect <peer-name> | bench <peer-name> [count] | interrupt <peer-name>"
    );
    let state = std::env::var_os("TSN_STATE").map_or_else(
        || {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .expect("HOME or USERPROFILE");
            std::path::PathBuf::from(home).join(".local/state/tailnet-sync-node")
        },
        Into::into,
    );
    let hostname = std::env::var("TSN_HOSTNAME").unwrap_or_else(|_| "tailnet-sync-node".into());
    let node = Node::start(&state, &hostname, false)?;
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
    // TAILNET_SYNC_SMOKE_APP overrides the namespace, to check that two
    // different namespaces refuse each other.
    let name = std::env::var("TAILNET_SYNC_SMOKE_APP").unwrap_or_else(|_| APP.to_owned());
    let app = App::new(name, dir.path().join("policy.json"))?;

    Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;
    let os = std::env::consts::OS;
    match args.first().map(String::as_str) {
        Some("listen") => {
            let count: usize = args.get(1).map_or(Ok(1), |n| n.parse())?;
            let receipts = std::env::var_os("TSP_RECEIPTS").map(std::path::PathBuf::from);
            if let Some(dir) = &receipts {
                std::fs::create_dir_all(dir)?;
            }
            let mut drop_ack = std::env::var_os("TSP_DROP_FIRST_ACK").is_some();
            let listener = node.listen(PORT)?;
            println!("{os}: listening on port {PORT} for {count} session(s)");
            let mut net = net.clone();
            let mut refreshed = Instant::now();
            for _ in 0..count {
                let incoming = listener.accept()?;
                let started = Instant::now();
                // Refresh the device list now and then, so devices that
                // joined since the listener started are recognized.
                if refreshed.elapsed().as_secs() >= 10 {
                    net = node.discover()?;
                    refreshed = Instant::now();
                }
                let mut session = match incoming.authenticate(&app, &net) {
                    Ok(session) => session,
                    Err(e) => {
                        println!("{os}: refused a connection ({:?}): {e}", e.kind());
                        continue;
                    }
                };
                let peer = session.peer().name.clone();
                let mut frames = 0;
                while let Ok(frame) = session.receive() {
                    // Show short text frames, such as the phone app's notes.
                    if (1..=200).contains(&frame.len())
                        && let Ok(text) = std::str::from_utf8(&frame)
                    {
                        println!("{os}: received {text:?} from {peer}");
                    }
                    let reply = if let Some(dir) = &receipts
                        && frame.starts_with(b"note-v1 ")
                    {
                        match notes::commit(dir, &session.peer().id, &frame) {
                            Ok(fresh) => {
                                println!(
                                    "note {}",
                                    if fresh {
                                        "committed"
                                    } else {
                                        "already committed"
                                    }
                                );
                                if fresh && std::mem::take(&mut drop_ack) {
                                    println!("simulating lost acknowledgement");
                                    break;
                                }
                                [b"ack ".as_slice(), &frame].concat()
                            }
                            Err(e) => {
                                eprintln!("note refused: {e}");
                                break;
                            }
                        }
                    } else {
                        frame
                    };
                    if let Err(e) = session.send(&reply) {
                        eprintln!("reply interrupted: {e}");
                        break;
                    }
                    frames += 1;
                }
                println!(
                    "{os}: echoed {frames} frames for {peer} in {} ms",
                    started.elapsed().as_millis()
                );
            }
        }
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
                "{os}: 4 frames echoed by {} in {} ms",
                session.peer().name,
                started.elapsed().as_millis()
            );
        }
        Some("bench") => {
            let name = args.get(1).context("bench needs a peer name")?;
            let count: u32 = args.get(2).map_or(Ok(50), |n| n.parse())?;
            let peer = net
                .peers
                .iter()
                .find(|p| &p.name == name)
                .with_context(|| format!("{name} is not an eligible peer"))?;
            let mut session = node.connect(&app, &net, peer, PORT)?;
            let started = Instant::now();
            for _ in 0..10 {
                session.check()?;
            }
            let check = started.elapsed().as_secs_f64() * 1000.0 / 10.0;
            session.enable_timings();
            let frame = vec![7u8; 1024];
            let started = Instant::now();
            for _ in 0..count {
                session.send(&frame)?;
                ensure!(session.receive()? == frame, "echo differs");
            }
            let total = started.elapsed().as_secs_f64();
            println!("local totals: {:?}", session.timings().unwrap());
            println!(
                "{os}: check {check:.0} ms; {count} round trips of 1 KiB in {:.1} s = {:.0} ms each, {:.1} per second",
                total,
                total * 1000.0 / f64::from(count),
                f64::from(count) / total
            );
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
        _ => unreachable!("validated command"),
    }
    Ok(())
}
