//! Smoke test between two real devices on the same tailnet.
//!
//! On one device:     cargo run --example exchange -- listen [count]
//! On the other:      cargo run --example exchange -- connect <peer-name>
//!
//! The listener echoes every frame from `count` sessions (default 1). The
//! connecting side sends frames of 0 bytes, 5 bytes, 1 MiB and `MAX_FRAME`
//! and checks each echo. Both sides use a throwaway policy file and the
//! namespace `tailnet-sync-smoke/1` on port 49390, so no app data is touched.
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use tailnet_sync::MAX_FRAME;
use tailnet_sync::Policy;
use tailnet_sync::Session;
use tailnet_sync::discover;
use tailnet_sync::listen;

const PORT: u16 = 49390;
const APP: &str = "tailnet-sync-smoke/1";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = tempfile::tempdir()?;
    let policy = dir.path().join("policy.json");
    let net = discover()?;
    Policy::update(&policy, |p| p.pin(&net.tailnet))?;
    let os = std::env::consts::OS;
    match args.first().map(String::as_str) {
        Some("listen") => {
            let count: usize = args.get(1).map_or(Ok(1), |n| n.parse())?;
            let listener = listen(&net, PORT)?;
            println!("{os}: listening on port {PORT} for {count} session(s)");
            for _ in 0..count {
                let (stream, _) = listener.accept()?;
                let started = Instant::now();
                let mut session = match Session::accept(stream, &net, APP, &policy) {
                    Ok(session) => session,
                    Err(e) => {
                        println!("{os}: refused a connection: {e:#}");
                        continue;
                    }
                };
                let peer = session.peer().name.clone();
                let mut frames = 0;
                while let Ok(frame) = session.receive() {
                    session.send(&frame)?;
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
            let mut session = Session::connect(&net, peer, PORT, APP, &policy)?;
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
        _ => anyhow::bail!("usage: exchange listen [count] | exchange connect <peer-name>"),
    }
    Ok(())
}
