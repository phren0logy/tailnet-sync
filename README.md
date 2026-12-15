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

Status: pilot release `v0.1.6`, used by Dashtext and Heddly. Tested on
Linux, macOS and Windows (see [Platform notes](#platform-notes)); macOS and
Windows support arrived in `v0.1.3`. Desktop only (see
[docs/decisions.md](docs/decisions.md)). Not on crates.io; depend on
a git tag:

```toml
tailnet-sync = { git = "https://github.com/phren0logy/tailnet-sync", tag = "v0.1.6" }
```

## Model

- **Identity comes only from the local Tailscale daemon** (`tailscale status
  --json` and `tailscale whois --json`). Request bodies, DNS names and
  anything the peer says are never trusted as identity. The hello exchanged
  at the start of a session is a consistency check, not a credential.
- **Eligible devices** are this person's own devices: in the current
  tailnet's network map, owned by the same Tailscale user as this device,
  untagged, not expired, not shared in from another tailnet,
  with exactly one Tailscale IPv4 address and a single-label name under the
  tailnet's MagicDNS suffix. Other members' devices in a shared or work
  tailnet are never eligible. This device must also be authorized; peer
  lookups omit that flag, and Tailscale leaves unauthorized peers out of the
  network map. Any ambiguity (two devices with one ID or address) stops
  discovery.
- **Policy is per app and local.** Sync is on by default. Each app stores a
  `Policy` file with `enabled`, the pinned stable tailnet ID, `excluded`
  device IDs and `last_sync` times. Only a missing file means "first run";
  a malformed or unexpected file is an error, never a silent reset.
- **Sessions are short-lived.** Before every send and after every receive,
  the session re-asks the daemon who owns the peer's address and
  reloads the policy. Excluding a device, turning sync off, switching
  Tailscale accounts, or the address moving to another device ends the
  session at the next frame. A frame that arrives after an exclusion is
  discarded with an error.
- **Sockets stay on Tailscale.** `listen` binds to this device's Tailscale
  address; `Session::connect` connects from it. On Linux and macOS both
  sockets are also bound to the interface that owns the address (normally
  `tailscale0` or a `utun` device), and Windows keeps address-bound traffic
  on the owning adapter by itself. So a connection can never follow a LAN,
  second VPN or CGNAT route that overlaps Tailscale's 100.64.0.0/10 range.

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
| `Device { id, name, ip, online }` | `id` is Tailscale's stable node ID; use it for exclusions and receipts (it changes if the device logs out and back in). `name` is the MagicDNS host label, for display only. |
| `Policy` | `load`, `save`, `update`, `pin`, `allows`. Prefer `update` for writes; it locks `<path>.lock`. |
| `listen(&Network, port) -> TcpListener` | Listener on the Tailscale address, interface-bound on Linux and macOS, `SO_REUSEADDR` for quick restarts (never a shared live port). |
| `Session::connect` / `Session::accept` | Open a session. `app` is the protocol name, version and namespace, such as `"heddly/2"`; both ends must match exactly, so bump it when your wire format changes. |
| `Session::send` / `receive` | One frame each, at most `MAX_FRAME` (2 MiB), 12 s deadline per frame. The deadline includes waiting for the peer to start sending, so keep work between frames short; a full frame needs roughly 1.4 Mbit/s. |
| `Session::peer`, `tailnet`, `check` | The verified peer, the pinned tailnet ID, and an explicit re-check. |

Errors are `anyhow::Error`. Treat any error as the end of the session: drop
it, keep your own durable state, and retry later with a new session.

## Trust boundary

- **The device is the unit of trust, not the app.** Any process on an
  eligible device can claim any app name in the hello, and any local process
  can listen on an app's port while that app is not running. App names keep
  honest apps apart; they do not protect one app's data from other software
  on your own devices. Adding a per-app secret would mean keys, which this
  crate deliberately avoids.
- **Exclusions name a device ID.** If an excluded device logs out and back in
  (or rejoins as a new node), Tailscale gives it a new ID and it becomes
  eligible again. Turning sync off is the reliable way to stop all sync.
- **Use `listen`.** `Session::accept` also works with a listener the app
  built itself, but then the interface binding is missing.
- **Use `Policy::update` for writes.** `Policy::save` is kept for
  compatibility; it does not lock.
- **Sessions have per-frame limits, not a total time limit.** Apps decide
  how long a session may stay open and how many to accept at once. Addresses
  that are not known peers are refused before any daemon call.

## What it does not do

- No encryption or authentication of its own; it relies on Tailscale's
  WireGuard tunnel and the daemon's view of who owns an address.
- No payload logging, inspection, compression or CRDT logic.
- No background service, retries, scheduling or peer selection.
- No IPv6 (peers must have exactly one Tailscale IPv4 address).
- No Tailscale userspace-networking mode (there is no interface to bind).

## Platform notes

- Tested platforms. Linux runs the full suite. On macOS the build,
  the tests and real exchanges with a Linux peer pass in both directions
  (the Mac connecting in this repo's smoke test, and listening in
  Dashtext's paired test). Ten synthetic session tests skip there because macOS answers
  only on 127.0.0.1; add aliases with
  `sudo ifconfig lo0 alias 127.0.0.N up` (N = 2, 3, 4) to run them. On
  Windows the full suite (including the session tests) and a real exchange
  with a Linux peer pass on the MSVC toolchain.
- Finds the `tailscale` command on the search path, then in the standard
  install locations: the Mac app bundle
  (`/Applications/Tailscale.app/Contents/MacOS/Tailscale`), Homebrew, and
  `%ProgramFiles%\Tailscale` on Windows. Apps started from Finder or the
  Start menu often have a short search path. On macOS it sets
  `TAILSCALE_BE_CLI=1` for the command, because without a shell's
  environment the app binary starts as the GUI instead of the CLI. On
  Windows it runs without a console window.
- On Windows, a policy save retries for up to 2 seconds while another
  process has the file open, because Windows refuses to replace an open
  file.
- An OS firewall can block or prompt for the listening side. On Windows,
  Tailscale's own "Tailscale-In" firewall rule allows inbound connections
  to the Tailscale address. On macOS the firewall is off by default; when
  it is on, signed apps are allowed and unsigned ones prompt.
- Each daemon query is
  limited to 4 seconds and a 16 MiB reply; the crate kills a command that
  takes longer, with no external `timeout` command.
- Each `Session::check` runs three short `tailscale` commands (status, plus
  `whois` for this device and the peer). `send` checks before writing and
  `receive` after reading, so a round trip costs four checks, two per
  device. Measured per check: about 17 ms on Linux, 105 ms on Windows and
  130 ms on macOS, where the CLI is the Tailscale app itself. The cost is
  per frame, not per byte, so batch records into large frames.
- Discovery runs `tailscale status` and one `whois`. A listener should
  refresh its `Network` on a timer or after a failed connection, not for
  every incoming connection, so unknown addresses stay cheap to refuse.
- Interface binding: Linux uses `SO_BINDTODEVICE` (Linux 5.7 or later for
  unprivileged use) and macOS `IP_BOUND_IF`, both on the interface that
  owns the Tailscale address. Windows binds only the address, which is
  enough there: Windows uses the strong host model by default, so a socket
  bound to the Tailscale address can send only through the adapter that
  owns it. A send that would leave by another adapter fails instead of
  leaking (checked on Windows 11, where weak host send and receive were
  off on every adapter).

## Alternatives considered

We reviewed existing libraries in December 2026, including Tailscale's own
`tailscale-rs`, `truffle`, the daemon clients `tslocal` and
`tailscale-localapi`, `iroh` and `samod`. None meets the requirements without
extra keys, extra devices or weaker identity checks, so we are not using them
for now. We will keep reviewing them. The reasons, and what would make us
revisit each one, are in [docs/alternatives.md](docs/alternatives.md).
Other product decisions, such as same-owner sync and desktop only, are in
[docs/decisions.md](docs/decisions.md).

## Development

```sh
scripts/check.sh
```

This is the project's CI and runs locally. It checks formatting, runs
clippy and the tests on the host, then uses Rust containers (Podman or
Docker) to check the minimum supported Rust version and that the crate
compiles for macOS and Windows. Run it before every push and tag.

Tests are synthetic: they use fake daemon replies over loopback and never
call Tailscale or touch real app data.

## Versioning

Changes are listed in [CHANGELOG.md](CHANGELOG.md). Within `0.1.x` the API
only grows: no signature changes or removals. Changes that make eligibility
stricter (as the same-owner rule did) are released only after both apps pass
their synthetic two-device tests on the exact revision.

## License

MIT. See [LICENSE](LICENSE).
