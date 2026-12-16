//! C interface for the iPhone prototype app: the same exchange as the
//! `node` example, driven from SwiftUI.
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::c_char;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::Context;
use anyhow::ensure;
use serde_json::Value;
use serde_json::json;
use tailnet_sync::App;
use tailnet_sync::Device;
use tailnet_sync::MAX_FRAME;
use tailnet_sync::Network;
use tailnet_sync::Policy;
use tailnet_sync::embedded::Node;
use tailnet_sync::embedded::NodeState;

const PORT: u16 = 49390;
const APP: &str = "tailnet-sync-smoke/1";

struct Probe {
    node: Node,
    dir: PathBuf,
}

static PROBE: OnceLock<Probe> = OnceLock::new();

fn reply(result: anyhow::Result<Value>) -> *mut c_char {
    let value = match result {
        Ok(ok) => json!({ "ok": ok }),
        Err(e) => {
            let kind = e
                .downcast_ref::<tailnet_sync::Error>()
                .map(|e| format!("{:?}", e.kind()));
            json!({ "error": format!("{e:#}"), "kind": kind })
        }
    };
    CString::new(value.to_string())
        .unwrap_or_default()
        .into_raw()
}

fn arg(p: *const c_char) -> anyhow::Result<String> {
    ensure!(!p.is_null(), "missing argument");
    // SAFETY: the caller passes a NUL-terminated string that outlives the call.
    Ok(unsafe { CStr::from_ptr(p) }.to_str()?.to_owned())
}

fn probe() -> anyhow::Result<&'static Probe> {
    PROBE.get().context("the node is not started")
}

fn device(d: &Device) -> Value {
    json!({ "id": d.id, "name": d.name, "ip": d.ip.to_string(), "online": d.online })
}

fn app(probe: &Probe, net: &Network) -> anyhow::Result<App> {
    let app = App::new(APP, probe.dir.join("smoke-policy.json"))?;
    Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;
    Ok(app)
}

/// # Safety
/// `dir` and `hostname` are NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tsp_start(dir: *const c_char, hostname: *const c_char) -> *mut c_char {
    reply((|| {
        let dir = PathBuf::from(arg(dir)?);
        let hostname = arg(hostname)?;
        ensure!(PROBE.get().is_none(), "the node is already started");
        let node = Node::start(&dir.join("node"), &hostname, false)?;
        let _ = PROBE.set(Probe { node, dir });
        Ok(Value::Null)
    })())
}

#[unsafe(no_mangle)]
pub extern "C" fn tsp_state() -> *mut c_char {
    reply((|| {
        let state = probe()?.node.state()?;
        let (name, url) = match &state {
            NodeState::Starting => ("starting", None),
            NodeState::NeedsLogin { url } => ("needs login", url.clone()),
            NodeState::NeedsApproval => ("needs approval", None),
            NodeState::Ready => ("ready", None),
            NodeState::Offline => ("offline", None),
            _ => ("unknown", None),
        };
        Ok(json!({ "state": name, "url": url, "ready": state.is_ready() }))
    })())
}

#[unsafe(no_mangle)]
pub extern "C" fn tsp_interrupt() {
    if let Some(probe) = PROBE.get() {
        probe.node.interrupt();
    }
}

/// # Safety
/// `peer` and `note` are NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tsp_send_note(peer: *const c_char, note: *const c_char) -> *mut c_char {
    reply((|| {
        let name = arg(peer)?;
        let note = arg(note)?;
        let probe = probe()?;
        let net = probe.node.discover()?;
        let peer = net
            .peers
            .iter()
            .find(|p| p.name == name)
            .with_context(|| format!("{name} is not an eligible peer"))?;
        let app = app(probe, &net)?;
        let started = Instant::now();
        let mut session = probe.node.connect(&app, &net, peer, PORT)?;
        session.send(note.as_bytes())?;
        ensure!(
            session.receive()? == format!("ack {note}").as_bytes(),
            "missing note receipt"
        );
        Ok(json!({ "peer": session.peer().name, "ms": started.elapsed().as_millis() as u64 }))
    })())
}

#[unsafe(no_mangle)]
pub extern "C" fn tsp_discover() -> *mut c_char {
    reply((|| {
        let net = probe()?.node.discover()?;
        Ok(json!({
            "me": device(&net.me),
            "peers": net.peers.iter().map(device).collect::<Vec<_>>(),
            "tailnet": net.tailnet,
        }))
    })())
}

/// # Safety
/// `peer` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tsp_connect(peer: *const c_char) -> *mut c_char {
    reply((|| {
        let name = arg(peer)?;
        let probe = probe()?;
        let net = probe.node.discover()?;
        let peer = net
            .peers
            .iter()
            .find(|p| p.name == name)
            .with_context(|| format!("{name} is not an eligible peer"))?;
        let app = app(probe, &net)?;
        let started = Instant::now();
        let mut session = probe.node.connect(&app, &net, peer, PORT)?;
        for size in [0, 5, 1024 * 1024, MAX_FRAME] {
            let frame: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            session.send(&frame)?;
            ensure!(session.receive()? == frame, "echo of {size} bytes differs");
        }
        Ok(json!({ "peer": session.peer().name, "ms": started.elapsed().as_millis() as u64 }))
    })())
}

#[unsafe(no_mangle)]
pub extern "C" fn tsp_listen_once() -> *mut c_char {
    reply((|| {
        let probe = probe()?;
        let net = probe.node.discover()?;
        let app = app(probe, &net)?;
        let listener = probe.node.listen(PORT)?;
        let incoming = listener.accept()?;
        let started = Instant::now();
        let mut session = incoming.authenticate(&app, &net)?;
        let mut frames = 0u64;
        while let Ok(frame) = session.receive() {
            session.send(&frame)?;
            frames += 1;
        }
        Ok(json!({
            "peer": session.peer().name,
            "frames": frames,
            "ms": started.elapsed().as_millis() as u64,
        }))
    })())
}

/// # Safety
/// `p` came from one of the calls above and is freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tsp_free(p: *mut c_char) {
    if !p.is_null() {
        // SAFETY: p was made by CString::into_raw in reply.
        drop(unsafe { CString::from_raw(p) });
    }
}
