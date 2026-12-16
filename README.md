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

Status: pilot release `v0.2.0`, used by Dashtext and Heddly. Tested on
Linux, macOS and Windows (see [Platform notes](#platform-notes)); macOS and
Windows support arrived in `v0.1.3`. Desktop only (see
[docs/decisions.md](docs/decisions.md)). Not on crates.io; depend on
a git tag:

```toml
tailnet-sync = { git = "https://github.com/phren0logy/tailnet-sync", tag = "v0.2.0" }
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
- **Sockets stay on Tailscale.** `App::listen` binds to this device's
  Tailscale address; `App::connect` connects from it. On Linux and macOS both
  sockets are also bound to the interface that owns the address (normally
  `tailscale0` or a `utun` device), and Windows keeps address-bound traffic
  on the owning adapter by itself. So a connection can never follow a LAN,
  second VPN or CGNAT route that overlaps Tailscale's 100.64.0.0/10 range.

## API

```rust,no_run
use tailnet_sync::{discover, App, ErrorKind, Policy};

fn main() -> anyhow::Result<()> {
    // The app string names the protocol, version and namespace; both ends
    // must match exactly. The policy file is this app's own.
    let app = App::new("notes/1", "/home/me/.local/share/notes/sync-policy.json")?;
    let net = discover()?; // this device, eligible peers, stable tailnet ID
    // Pin the tailnet on first use. Fails if sync is off or the account changed.
    Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;

    // Listening side. Accepting is cheap; authenticating calls Tailscale and
    // waits for the peer's hello, so do it on a worker thread.
    let listener = app.listen(&net, 49372)?;
    let incoming = listener.accept()?; // an error here means: rebuild the listener
    match incoming.authenticate(&app, &net) {
        Ok(mut session) => {
            let frame = session.receive()?;
            session.send(&frame)?;
        }
        // Another app sharing the port; normal, not worth a log line.
        Err(e) if e.kind() == ErrorKind::AppMismatch => {}
        Err(e) => eprintln!("refused a connection: {e}"),
    }

    // Connecting side.
    if let Some(peer) = net.peers.first() {
        let mut session = app.connect(&net, peer, 49372)?;
        session.send(b"opaque bytes")?;
        let _reply = session.receive()?;

        // Record a sync only after both ends committed. Use update for every
        // write so two processes cannot lose each other's changes.
        Policy::update(app.policy_path(), |p| {
            p.check(session.tailnet(), &peer.id)?;
            p.record_sync(peer, 1_700_000_000);
            Ok::<_, anyhow::Error>(())
        })?;
    }

    // What a sync screen shows. No Tailscale call, no writes.
    let status = app.status(Some(&net))?;
    println!("{:?}: {} devices", status.state, status.peers.len());
    Ok(())
}
```

| Item | Purpose |
| --- | --- |
| `discover() -> Network` | Ask the daemon for this device (`me`), eligible `peers` and the stable `tailnet` ID. Candidates only. |
| `verify(&Network, IpAddr) -> Device` | Re-run discovery and `whois` for a socket's peer address. Sessions call this for you. |
| `Device { id, name, ip, online }` | `id` is Tailscale's stable node ID; use it for exclusions and receipts (it changes if the device logs out and back in). `name` is the MagicDNS host label, for display only. `Device::new` and `Network::new` build test values; sessions never trust them. |
| `App::new(name, policy_path)` | One app string (such as `"notes/1"`; bump it when your wire format changes) and its policy file. |
| `App::listen(&net, port) -> Listener` | Listener on the Tailscale address, interface-bound on Linux and macOS, `SO_REUSEADDR` for quick restarts (never a shared live port). |
| `Listener::accept` / `try_accept` | The next connection as an `Incoming`, without any Tailscale call. `try_accept` returns `None` when nothing waits (after `set_nonblocking(true)`). Errors mean the listener failed. The OS socket is exposed (`AsFd`, `AsSocket`) for apps that wait on several sources. |
| `Incoming::peer(&net)` / `authenticate(&app, &net)` | A cheap, advisory lookup of the sender, and the full check (Tailscale, policy, hello) that returns a `Session`. Errors concern that connection only. |
| `App::connect(&net, &peer, port) -> Session` | Connect and authenticate. |
| `Session::send` / `receive` | One frame each, at most `MAX_FRAME` (2 MiB), 12 s default deadline per frame. The deadline includes waiting for the peer to start sending, so keep work between frames short; a full frame needs roughly 1.4 Mbit/s. |
| `Session::set_frame_timeout(Duration)` | Set a local 1 ms–120 s deadline per subsequent data frame. Configure both ends independently. The handshake, connection and daemon limits stay unchanged. |
| `Session::enable_timings()` / `timings()` | Start or reset cumulative verification, reading and writing durations. Disabled by default. Reading includes waiting for the peer. Writing measures local socket I/O, not delivery. |
| `Session::peer`, `tailnet`, `check` | The verified peer, the pinned tailnet ID, and an explicit re-check. |
| `Policy` | `load` and `update` (locked) by path; `pin`, `allows`, `check` (says why not), `exclude`, `include`, `record_sync`. |
| `App::status(Option<&Network>) -> Status` | A read-only snapshot: `State` (`Off`, `TailnetChanged`, `NotPinned`, `TailscaleUnavailable`, `Ready`) and each known device with its name, exclusion and last sync. |

Errors are `tailnet_sync::Error`, which works with `?` in `anyhow` code.
`error.kind()` gives an `ErrorKind`: Tailscale unavailable; paused (`SyncOff`,
`Excluded`, `NotPinned`, `TailnetChanged`); identity (`UnknownPeer`,
`PeerChanged`, `LocalIdentityChanged`); compatibility (`AppMismatch`,
`VersionMismatch`); listener (`AddressInUse`, `Bind`, `Listener`); transfer
(`Connect`, `Interrupted`, `Timeout`, `InvalidFrame`); policy file
(`PolicyRead`, `PolicyWrite`). `is_paused()` and `is_transient()` group them.
A failed check, send or receive shuts down the stream. Further checks and
transfers return the original error kind. Drop the session, keep your own
durable state, and retry later with a new session. The design notes are in
[docs/api-0.2.md](docs/api-0.2.md).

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
- **`Incoming::peer` is advisory.** It only looks the address up in the
  network you pass. `authenticate` repeats every check with the daemon.
- **Use `Policy::update` for writes.** It locks the file, so two processes
  cannot lose each other's changes.
- **Sessions have per-frame limits, not a total time limit.** Apps decide
  how long a session may stay open and how many to accept at once. Addresses
  that are not known peers are refused before any daemon call.

## What it does not do

- No encryption or authentication of its own; it relies on Tailscale's
  WireGuard tunnel and the daemon's view of who owns an address.
- No payload logging, inspection, compression or CRDT logic.
- No background service, retries, scheduling or peer selection.
- No IPv6 (peers must have exactly one Tailscale IPv4 address).
- No Tailscale userspace-networking mode (there is no interface to bind),
  except through the experimental embedded node below.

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

## Experimental: phones (embedded node)

The `embedded` feature runs Tailscale's own node (Go `tsnet`, built by
`build.rs`; needs Go 1.25 or later) inside the app, for phones, where the
system Tailscale app cannot be asked about peers. It is a pilot feature:
not covered by the 0.2 freeze, and it may change in any release.

- The node logs in once through a Tailscale login link and joins as its own
  device owned by the user, so desktops on any 0.1 or 0.2 release accept it
  with no changes, keys or pairing. Identity checks use the node's own
  status and whois replies, the same JSON the CLI prints.
- `embedded::Node::start`, then poll `Node::state` (starting, needs login
  with its URL, needs approval, ready, offline). `discover`, `connect` and
  `listen` work like their `App` counterparts.
- iOS suspends a backgrounded app, and the node with it: the phone is then
  unreachable, and desktops should treat it as temporarily offline. Call
  `Node::interrupt` when the app leaves the foreground: pending connects and
  accepts, identity lookups and open sessions fail at once with `ErrorKind::Interrupted`, and
  listeners close. Listen and sync again when the app returns; the node
  reconnects by itself within seconds.
- Results from a real iPhone, and the test app, are in
  [docs/phone-prototype.md](docs/phone-prototype.md) and `ios/`.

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

Changes are listed in [CHANGELOG.md](CHANGELOG.md). `0.2` is the API frozen
for the pilot: within `0.2.x` it only grows, with no signature changes or
removals. Types marked non-exhaustive may gain fields and variants. The
session hello is unchanged from `0.1`, so `0.1.x` and `0.2.x` devices sync
with each other. Changes that make eligibility
stricter (as the same-owner rule did) are released only after both apps pass
their synthetic two-device tests on the exact revision.

## License

MIT. See [LICENSE](https://github.com/phren0logy/tailnet-sync/blob/main/LICENSE).
