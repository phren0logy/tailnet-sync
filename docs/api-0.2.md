# API 0.2 proposal

Status: draft for review by Andy, Dashtext and Heddly. Nothing here is
implemented yet. 0.2 is the API we intend to freeze for the pilot.

Goals: a smaller and clearer surface, typed errors, a read-only status
snapshot, and room for phones, IPv6 and Tailscale's userspace-networking
mode without another breaking change.

## Shape

```rust
use tailnet_sync::{discover, App, ErrorKind};

let app = App::new("notes/1", policy_path)?;      // app string + policy file, checked once
let net = discover()?;                              // unchanged: system Tailscale
app.update_policy(|p| p.pin(&net.tailnet))?;

let listener = app.listen(&net, port)?;             // Listener, not a raw TcpListener
if let Some(mut session) = listener.try_accept(&net)? {   // poll without blocking
    let frame = session.receive()?;
}
if let Some(peer) = net.peers.first() {
    let mut session = app.connect(&net, peer, port)?;
    session.send(b"frame")?;
}

let status = app.status(Some(&net))?;               // no Tailscale call, no writes
```

| Item | Notes |
| --- | --- |
| `App::new(name, policy_path)` | Validates the app string once. `name()`, `policy_path()`. |
| `App::policy()` / `App::update_policy(f)` | Load, and locked update. The closure stays fallible: `FnOnce(&mut Policy) -> Result<T, E>` where `E: From<tailnet_sync::Error>`, so anyhow closures keep working. |
| `App::listen(&net, port) -> Listener` | Bound to the Tailscale address (and interface on Linux and macOS). |
| `Listener::accept(&net)` / `try_accept(&net)` | `try_accept` never blocks on an empty queue: it returns `Ok(None)`, so apps can stop a listener. Once a connection is waiting, both authenticate it before returning, which runs Tailscale checks and the hello and can block up to the frame deadline (12 s); call them from a background worker. The stream is always returned to blocking mode. `local_addr()` reports the bound address for rebinding after it changes. See "Listener errors" below. |
| `App::connect(&net, &peer, port) -> Session` | Unchanged checks. |
| `Session` | `send`, `receive`, `check`, `peer`, `tailnet`. Unchanged behaviour. |
| `App::status(Option<&Network>) -> Status` | Pure snapshot from the app's last discovery result and the policy file. See below. |
| `discover()`, `verify(&net, ip)` | Unchanged free functions for the system Tailscale daemon. |
| `Device`, `Network`, `Policy` | `#[non_exhaustive]`: fields stay public and mutable (test peer filtering keeps working), but struct literals are replaced by `Device::new`, `Network::new` and `Policy::default`. |
| `MAX_FRAME` | Unchanged. |

Removed: `Session::connect` and `Session::accept` (now on `App` and
`Listener`), `listen` as a free function, `Policy::save` (unlocked), and the
public `tailnet` and `policy` module paths (everything is at the crate root).

## Errors

Every function returns `tailnet_sync::Result<T>`, except `update_policy`
(see below). `Error` is `Send + Sync +
'static` and implements `std::error::Error`, so `?` into `anyhow` still works.
`error.kind()` returns a `#[non_exhaustive]` `ErrorKind`. Messages never
contain raw command output or payloads.

| Group | Kinds | Typical app response |
| --- | --- | --- |
| Tailscale | `TailscaleUnavailable` (not installed, not running, logged out, timed out, unreadable reply) | Show "Tailscale is off"; retry later |
| Paused | `SyncOff`, `Excluded`, `NotPinned`, `TailnetChanged` | Show the reason; never repin automatically |
| Identity | `UnknownPeer`, `PeerChanged`, `LocalIdentityChanged` | Reject; on `LocalIdentityChanged` rediscover and rebuild the listener |
| Compatibility | `AppMismatch` (other app or namespace), `VersionMismatch` (other transport version) | Never retry `AppMismatch`; show "update the other device" for `VersionMismatch` |
| Listener | `AddressInUse`, `Bind`, `Listener` (the listening socket failed after it was bound) | Rebuild the listener; show a local setup problem if it persists |
| Transfer | `Connect`, `Interrupted` (closed or reset mid-transfer), `Timeout`, `InvalidFrame` (oversized or malformed) | Retry with backoff, except `InvalidFrame` |
| Policy file | `PolicyRead` (unreadable or invalid), `PolicyWrite` (lock or write failed) | Needs the user's attention; never reset the file |

Helpers: `ErrorKind::is_paused()` and `ErrorKind::is_transient()` (true for
`TailscaleUnavailable`, `Connect`, `Interrupted` and `Timeout`).

### `update_policy`

```rust
pub fn update_policy<T, E>(&self, f: impl FnOnce(&mut Policy) -> Result<T, E>)
    -> std::result::Result<T, E>
where
    E: From<tailnet_sync::Error>;
```

The closure keeps its own error type, and the crate's own failures (lock,
read, write) arrive as `E` through `From`. With `anyhow`, closures that use
`ensure!`, `bail!` or `?` infer `E = anyhow::Error`. A closure whose only
return is `Ok(())` needs one annotation, for example
`Ok::<_, anyhow::Error>(())`. `p.pin(...)` returns `tailnet_sync::Result`, so
`app.update_policy(|p| p.pin(&net.tailnet))` infers `E = tailnet_sync::Error`.
Tests cover all three forms.

### Listener errors

`accept` and `try_accept` return `Result<Option<Session>>` with a clear
split. A problem with one incoming connection (a failed handshake, a
rejected or unknown peer, a timeout) is an error whose kind is not
`Bind`/`AddressInUse`, and the listener stays usable: log it and keep
accepting. Only `ErrorKind::Listener` failures (the listening socket itself
failed) mean the listener must be rebuilt. `Error::is_listener()` answers
that directly.

## Status

```rust
#[non_exhaustive]
pub struct Status { pub state: State, pub peers: Vec<PeerStatus> }

#[non_exhaustive]
pub enum State { Off, NotPinned, TailnetChanged, TailscaleUnavailable, Ready }

#[non_exhaustive]
pub struct PeerStatus {
    pub id: String,              // stable device ID, always present
    pub device: Option<Device>,  // name, address, online; None if not in the last discovery
    pub excluded: bool,
    pub last_sync: Option<u64>,  // Unix seconds, kept when discovery fails
}
```

- No Tailscale command, network probe, write or pin. Pass the app's latest
  `Network`, or `None` when discovery failed.
- State order: `Off` (sync disabled), then `TailnetChanged` (pinned to
  another tailnet), then `NotPinned`, then `TailscaleUnavailable` (no
  network given), then `Ready`. "Ready" means eligible only; listener state,
  attempts, partial transfers and conflicts stay in the app.
- On `TailnetChanged`, peers come from the policy file only (exclusions and
  receipts for the pinned tailnet). Devices from the new network are not
  listed, so they never look eligible next to old receipts.
- With no network and no pin, the state is `NotPinned`; an app that wants to
  explain a failed first discovery uses its own discovery error.
- Otherwise, peers: every eligible device in the network, plus devices known only from
  `excluded` or `last_sync`, so an exclusion and the last receipt stay
  visible while a device is offline or discovery fails. A policy file that
  cannot be read is an `Err` with `PolicyRead`.

## Wire compatibility

0.2 sends exactly the 0.1 hello, so 0.1.6 and 0.2 devices keep syncing
during a rolling upgrade. 0.2 also accepts an optional `version` field
(absent means 1). A future transport change will send `version: 2`: 0.2
peers then fail with `VersionMismatch` ("update the other device"), and
0.1 peers fail closed with their existing mismatch error. Before the
freeze we test 0.1.6 against 0.2 in both directions, plus refusal across
app namespaces.

## Room for later (not in 0.2)

- **Phones and userspace networking.** Both need a Tailscale node built
  into the app, since neither can identify a peer through the system
  daemon and an OS interface. That would be a second way to build an `App`
  (for example `App::with_node(...)`) behind the same `Listener`, `Session`
  and `Status`, with no raw sockets, `tailscale` command or interface in the
  app-facing types. Either side can open a session, so a phone that only
  connects outward and never listens already works. Whether an embedded node
  (a separate tailnet device per app) is acceptable is Andy's product
  decision, to be made with the phone prototype.
- **IPv6 and several addresses.** `Device` is non-exhaustive, so it can gain
  an address list without breaking apps.
- **Frame deadlines.** A per-session timeout setter can be added if a slow
  mobile link needs it.
