# tailnet-sync

A small Rust transport for apps that sync between a person's own devices on
one [Tailscale](https://tailscale.com) network ("tailnet"). It finds eligible
devices, proves which device is on the other end of a TCP connection, applies
each app's own on/off switch and device exclusions, and moves opaque,
size-limited frames.

It deliberately knows nothing about the data. Each app keeps its own
namespace, storage (Automerge, SQLite, ...), merge and conflict rules, UI and
scheduling. There are no extra keys and no pairing step: membership of the
same tailnet, as reported by the local Tailscale daemon, is the credential.

Status: pilot, used by Dashtext and Omatags. Linux is the tested platform.
Pin an exact git revision until a release is tagged.

## Model

- **Identity comes only from the local Tailscale daemon** (`tailscale status
  --json` and `tailscale whois --json`). Request bodies, DNS names and
  anything the peer says are never trusted as identity. The hello exchanged
  at the start of a session is a consistency check, not a credential.
- **Eligible devices** are devices in the current tailnet's network map that
  are not expired, not shared in from another tailnet, have exactly one
  Tailscale IPv4 address, and have a single-label name under the tailnet's
  MagicDNS suffix. Any ambiguity (two devices with one ID or address) stops
  discovery.
- **Policy is per app and local.** Sync is on by default. Each app stores a
  `Policy` file with `enabled`, the pinned stable tailnet ID, `excluded`
  device IDs and `last_sync` times. Only a missing file means "first run";
  a malformed or unexpected file is an error, never a silent reset.
- **Sessions are short-lived.** Before every send and before and after every
  receive, the session re-asks the daemon who owns the peer's address and
  reloads the policy. Excluding a device, turning sync off, switching
  Tailscale accounts, or the address moving to another device ends the
  session at the next frame. A frame that arrives after an exclusion is
  discarded with an error.
- **Sockets stay on Tailscale.** `listen` binds to this device's Tailscale
  address; `Session::connect` connects from it. On Linux both sockets are
  also bound (`SO_BINDTODEVICE`) to the interface that owns the address,
  normally `tailscale0`, so a connection can never follow a LAN, second VPN
  or CGNAT route that overlaps Tailscale's 100.64.0.0/10 range.

## API

```rust,no_run
use std::path::Path;
use tailnet_sync::{discover, listen, Policy, Session};

fn main() -> anyhow::Result<()> {
    let policy = Path::new("/home/me/.local/share/myapp/sync-policy.json");
    let net = discover()?; // this device, eligible peers, stable tailnet ID
    // Pin the tailnet on first use. Fails if sync is off or the account changed.
    Policy::update(policy, |p| p.pin(&net.tailnet))?;

    // Listening side.
    let listener = listen(&net, 49372)?;
    let mut session = Session::accept(listener.accept()?.0, &net, "myapp/1", policy)?;
    let frame = session.receive()?;
    session.send(&frame)?;

    // Connecting side.
    let peer = &net.peers[0];
    let mut session = Session::connect(&net, peer, 49372, "myapp/1", policy)?;
    session.send(b"opaque bytes")?;
    let _reply = session.receive()?;

    // Exclude a device. Use update for every write so two processes cannot
    // lose each other's changes.
    Policy::update(policy, |p| {
        p.excluded.insert(peer.id.clone());
        Ok(())
    })?;
    Ok(())
}
```

| Item | Purpose |
| --- | --- |
| `discover() -> Network` | Ask the daemon for this device (`me`), eligible `peers` and the stable `tailnet` ID. Candidates only. |
| `verify(&Network, IpAddr) -> Device` | Re-run discovery and `whois` for a socket's peer address. Sessions call this for you. |
| `Device { id, name, ip, online }` | `id` is Tailscale's stable node ID; use it for exclusions and receipts. `name` is the MagicDNS host label. |
| `Policy` | `load`, `save`, `update`, `pin`, `allows`. Prefer `update` for writes; it locks `<path>.lock`. |
| `listen(&Network, port) -> TcpListener` | Listener on the Tailscale address, interface-bound on Linux, `SO_REUSEADDR` for quick restarts (never a shared live port). |
| `Session::connect` / `Session::accept` | Open a session. `app` is the protocol name and namespace, such as `"omatags/1"`; both ends must match. |
| `Session::send` / `receive` | One frame each, at most `MAX_FRAME` (2 MiB), 12 s deadline per frame. |
| `Session::peer`, `tailnet`, `check` | The verified peer, the pinned tailnet ID, and an explicit re-check. |

Errors are `anyhow::Error`. Treat any error as the end of the session: drop
it, keep your own durable state, and retry later with a new session.

## What it does not do

- No encryption or authentication of its own; it relies on Tailscale's
  WireGuard tunnel and the daemon's view of who owns an address.
- No payload logging, inspection, compression or CRDT logic.
- No background service, retries, scheduling or peer selection.
- No IPv6 (peers must have exactly one Tailscale IPv4 address).
- No Tailscale userspace-networking mode (there is no interface to bind).

## Platform notes

- Requires the `tailscale` CLI and the coreutils `timeout` command. Each
  daemon query is limited to about 4 seconds.
- Each `Session::check` runs three short `tailscale` commands (status, plus
  `whois` for this device and the peer); `receive` checks twice.
- Interface binding is Linux-only and needs Linux 5.7 or later for
  unprivileged use. Other platforms bind only the address.

## Prior art

Surveyed on crates.io in December 2026 (lib.rs refused automated search):

- [`truffle`](https://crates.io/crates/truffle) is the closest match: an
  actively developed, well-tested MIT mesh library with WhoIs-verified
  peers. It runs an embedded Tailscale node (a downloaded Go `tsnet` sidecar)
  per app, so each app joins the tailnet as an extra device with its own
  login, and identity belongs to that node rather than the real device. That
  conflicts with "no extra keys or pairing" and per-device exclusions.
- [`libtailscale`](https://crates.io/crates/libtailscale),
  [`tsnet`](https://crates.io/crates/tsnet) and
  [`tailscale-rs`](https://github.com/tailscale/tailscale-rs) embed a node
  in the same way; none can vouch for peers of the system daemon.
- [`tailscale-localapi`](https://docs.rs/tailscale-localapi),
  [`tslocal`](https://docs.rs/tslocal), `tailscale-cli` and
  `flashmind-tailscale` are daemon clients. None reads the stable tailnet ID
  this crate pins to, and typed structs default missing fields to
  `false`/`0`, which is unsafe for fail-closed membership checks.
- [`iroh`](https://crates.io/crates/iroh) is robust but dials by its own
  public keys, which would add the key exchange this crate avoids.
- [`samod`](https://crates.io/crates/samod) (automerge-repo in Rust) is
  app-level document sync, not a transport. An app could run its sync
  messages over a `Session`.

## Development

```sh
cargo test
cargo clippy --all-targets
```

Tests are synthetic: they use fake daemon replies over loopback and never
call Tailscale or touch real app data.

## License

MIT. See [LICENSE](LICENSE).
