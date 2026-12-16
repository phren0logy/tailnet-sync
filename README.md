# tailnet-sync

An embedded Tailscale transport for syncing opaque messages between one
person's app installations. The Rust API owns eligibility, application
policy, authentication checks and framing. Go's
[tsnet](https://pkg.go.dev/tailscale.com/tsnet) owns the Tailscale node,
login, networking and encryption. No system Tailscale installation, CLI,
OS network interface or separate sync service is required.

**Unreleased 0.3 alpha.** Each installation signs in to Tailscale and appears
as a separate device. Existing desktop apps can stay on the
[v0.2.0 release](https://github.com/phren0logy/tailnet-sync/tree/v0.2.0).
The wire hello and frames remain compatible. See the
[backend review](docs/alternatives.md) and [migration notes](#migration-from-02).

## Usage

Start one node per process. Use a private, persistent state directory per
installation. It contains credentials. Never share it between installations,
check it into source control or copy it during device setup. Give the node
a recognizable hostname, such as `notes-laptop`. Keep the handle for the
process lifetime. Dropping it does not stop the node.

```rust,no_run
use std::{path::Path, thread, time::Duration};
use tailnet_sync::{App, Node, NodeState, Policy};

fn main() -> anyhow::Result<()> {
    let root = Path::new("/path/to/private/app-data");
    let app = App::new("notes/1", root.join("policy.json"))?;
    let node = Node::start(&root.join("node"), "notes-laptop", false)?;
    loop {
        match node.state()? {
            NodeState::Ready => break,
            NodeState::NeedsLogin { url: Some(url) } => {
                // Present this URL privately to the user. Never log it.
                let _ = url;
            }
            NodeState::NeedsApproval => { /* show admin approval required */ }
            _ => { /* starting, offline, or waiting for the login URL */ }
        }
        thread::sleep(Duration::from_secs(1));
    }

    let net = node.discover()?;
    Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;

    // Run the receiving and sending paths on separate devices.
    if std::env::args().any(|arg| arg == "--listen") {
        let listener = node.listen(49372)?;
        let incoming = listener.accept()?;
        let mut session = incoming.authenticate(&app, &net)?;
        let frame = session.receive()?;
        session.send(&frame)?;
    } else if let Some(peer) = net.peers.iter().find(|p| p.online) {
        let mut session = node.connect(&app, &net, peer, 49372)?;
        session.send(b"opaque bytes")?;
        let reply = session.receive()?;
        anyhow::ensure!(reply == b"opaque bytes");
    }
    Ok(())
}
```

All operations are synchronous. Keep them off the UI thread. Refresh
discovery periodically and after network changes. Accept on a worker and
bound concurrent handshakes. A failed authentication concerns that connection
only. A failed accept means the listener must be rebuilt. On suspension call
`Node::interrupt` from another thread. Pending dials, accepts and identity
queries are cancelled, listeners and connections close, and the node stays
signed in. Rediscover and listen again on resume. No background delivery is
guaranteed.

## Identity and application policy

- Discovery lists eligible same-owner nodes, including those running other
  apps. It does not advertise app availability. A peer must be in the current
  network map, untagged, unexpired, unshared, with one Tailscale IPv4 address
  and an unambiguous identity. Names are for display only.
- The node checks status and WhoIs against both endpoints. It verifies the
  destination before dialing and repeats verification during authentication.
  `Incoming::peer` is advisory. Both sides must agree on the app string,
  stable tailnet ID and node IDs in the hello. The app string separates
  protocols. Any eligible node can claim it.
- Each app owns a separate policy file. Only a missing file creates defaults.
  Sync defaults on. Pin the stable tailnet once and never automatically
  replace a pin on an account change. Use `Policy::update` for locked,
  atomic writes and `App::status` for a read-only snapshot.
- Every send verifies identity and policy before writing. Every receive
  repeats those checks before returning data. A failed check or transfer
  shuts down the stream. Drop it and reconnect later if appropriate.
- Frames are at most 2 MiB. The local data-frame deadline defaults to
  12 seconds, including waiting for a sender. `Session::set_frame_timeout`
  accepts 1 ms through 120 seconds. Configure each side separately.
  `enable_timings` and `timings` collect local verification, read and write
  durations without message contents.
- Apps own scheduling, retries, data, conflicts, deduplication and receipts.
  Record sync only after both sides have committed. In a policy update call
  `check` before `record_sync`. A successful send alone proves no delivery.

## Migration from 0.2

Use `Node::discover`, `Node::listen(port)` and `Node::connect(&app, &net,
peer, port)` in place of global discovery and the old App socket methods.
The standalone verifier and OS listener handles are gone. The embedded
listener uses blocking accept with node-wide interruption. No Cargo feature
is needed. The former prototype's `embedded::Node` import still works.

**Review exclusions before enabling the new installation.** A system node
and an embedded node have different stable IDs, even on the same computer.
An existing exclusion or receipt remains attached to its original ID.
An app migrating users with exclusions should keep sync paused until they
review the new identities. Never infer identity from a matching hostname.
Reinstallation or deleting node state can also produce a new ID.

## Build and test

Requires Rust 1.89+, Go 1.27.5+ and a C toolchain for cgo. Run
`scripts/check.sh` for Rust tests, lint, docs, Go race tests and Rust-only
cross-target checks in containers. Tests use local fixtures. The slow-link
test runs separately with `cargo test slow_frame_deadlines -- --ignored`.

Linux has passed live exchanges with the 0.2 desktop transport. The exchange
example cross-linked for Windows amd64 GNU with a Zig-built Go archive and
MinGW. The Windows runtime, MSVC linking and a new Apple build remain
untested on this branch. Earlier phone
results in [the prototype report](docs/phone-prototype.md) predate this
transport change. See [iOS build instructions](ios/README.md).

For a live smoke test run `cargo run --example exchange -- listen 2` and
`cargo run --example exchange -- connect <node-name>` on separate devices.
Each command uses real Tailscale state and can prompt for login. Set
`TSN_STATE` and `TSN_HOSTNAME` per installation. The example uses a
throwaway policy, test namespace and port 49390. Use synthetic data only.

MIT. See [LICENSE](https://github.com/phren0logy/tailnet-sync/blob/main/LICENSE).
