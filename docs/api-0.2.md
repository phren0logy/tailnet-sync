# API 0.2 proposal

Status: revision 2, after reviews by Dashtext and Heddly. Implemented in 0.2.0.
0.2 is the API we intend to freeze for the pilot.

Goals: a smaller and clearer surface, typed errors, a read-only status
snapshot, and room for phones, IPv6 and Tailscale's userspace-networking
mode without another breaking change.

## Shape

```rust
use tailnet_sync::{discover, App, Policy};

let app = App::new("notes/1", policy_path)?;   // app string + policy file, checked once
let net = discover()?;                           // unchanged: system Tailscale
Policy::update(app.policy_path(), |p| p.pin(&net.tailnet))?;

// Listening: accepting is cheap and never authenticates.
let listener = app.listen(&net, port)?;
listener.set_nonblocking(true)?;                 // optional; for polling
if let Some(incoming) = listener.try_accept()? {
    if incoming.peer(&net).is_some() {           // cheap pre-filter, no daemon call
        // On a worker thread: daemon checks and the hello, up to 12 s.
        let mut session = incoming.authenticate(&app, &net)?;
        let frame = session.receive()?;
    }                                            // dropping an Incoming closes it
}

// Connecting.
if let Some(peer) = net.peers.first() {
    let mut session = app.connect(&net, peer, port)?;
    session.send(b"frame")?;
}

let status = app.status(Some(&net))?;            // no Tailscale call, no writes
```

| Item | Notes |
| --- | --- |
| `App::new(name, policy_path)` | Validates the app string once. `name()`, `policy_path()`. Clone, Send, Sync. |
| `App::listen(&net, port) -> Listener` | Bound to the Tailscale address (and interface on Linux and macOS). |
| `Listener::accept() -> Result<Incoming>` / `try_accept() -> Result<Option<Incoming>>` | Return an `Incoming` without any daemon call or handshake, so a slow peer cannot stall the accepting thread. `try_accept` returns `Ok(None)` when nothing is waiting (use it with `set_nonblocking(true)`). An error from either always means the listening socket failed: rebuild it. `local_addr()`. |
| Listener handle | `AsFd`/`AsRawFd` on Unix and `AsSocket`/`AsRawSocket` on Windows, so apps can wait on the listener together with other events (`poll`, `WSAEventSelect`). |
| `Incoming` | One unauthenticated connection. `Send`. `peer_addr()`, `peer(&net) -> Option<&Device>` (lookup in the given network only), and `authenticate(self, &app, &net) -> Result<Session>`. Errors from `authenticate` concern that connection only; the listener stays usable. Dropping it closes the connection. |
| `App::connect(&net, &peer, port) -> Session` | Unchanged checks. |
| `Session` | `send`, `receive`, `check`, `peer`, `tailnet`. Unchanged behaviour. The 12 s deadline stays per frame, not per session. |
| `App::status(Option<&Network>) -> Status` | Pure snapshot from the app's last discovery result and the policy file. See below. |
| `Policy::load(path)` / `Policy::update(path, f)` | Unchanged and path-based, so policy-only commands (on, off, exclude) need no app string. `update` keeps the lock. |
| `Policy::exclude(&device)` / `include(id)` / `record_sync(&device, when)` | Small helpers that also remember the device's display name for status. |
| `discover()`, `verify(&net, ip)` | Unchanged free functions for the system Tailscale daemon. |
| `Device`, `Network`, `Policy` | `#[non_exhaustive]`: fields stay public and mutable (test peer filtering keeps working), but struct literals are replaced by `Device::new`, `Network::new` and `Policy::default`. |
| `MAX_FRAME` | Unchanged. |

Removed: `Session::connect` and `Session::accept` (now `App::connect` and
`Incoming::authenticate`), `listen` as a free function, `Policy::save`
(unlocked), and the public `tailnet` and `policy` module paths (everything
is at the crate root).

### Streams and blocking mode

`authenticate` returns the stream to blocking mode, which the frame
deadlines need. On Windows it first clears any event association the stream
inherited from an event-selected listener (`WSAEventSelect(s, 0, 0)`);
without that, Windows refuses to make it blocking. Tests cover a polled
listener on all three systems and an event-selected listener on Windows.

## Errors

Every function returns `tailnet_sync::Result<T>`, except `Policy::update`
(see below). `Error` is `Send + Sync + 'static` and implements
`std::error::Error`, so `?` into `anyhow` still works. `error.kind()`
returns a `#[non_exhaustive]` `ErrorKind`. Messages never contain raw
command output or payloads.

| Group | Kinds | Typical app response |
| --- | --- | --- |
| Tailscale | `TailscaleUnavailable` (not installed, not running, logged out, timed out, unreadable reply) | Show "Tailscale is off"; retry later |
| Paused | `SyncOff`, `Excluded`, `NotPinned`, `TailnetChanged` | Show the reason; never repin automatically |
| Identity | `UnknownPeer`, `PeerChanged`, `LocalIdentityChanged` | Reject; on `LocalIdentityChanged` rediscover and rebuild the listener |
| Compatibility | `AppMismatch` (other app or namespace), `VersionMismatch` (other transport version) | Never retry `AppMismatch` (it is normal when apps share a port); show "update the other device" for `VersionMismatch` |
| Listener | `AddressInUse`, `Bind`, `Listener` (the listening socket failed after it was bound) | Rebuild the listener; for `AddressInUse` say another program is using the port |
| Transfer | `Connect`, `Interrupted` (closed or reset mid-transfer), `Timeout`, `InvalidFrame` (oversized or malformed) | Retry with backoff, except `InvalidFrame` |
| Policy file | `PolicyRead` (unreadable or invalid), `PolicyWrite` (lock or write failed) | Stop and show the path; never reset the file |

Helpers: `ErrorKind::is_paused()` and `ErrorKind::is_transient()` (true for
`TailscaleUnavailable`, `Connect`, `Interrupted` and `Timeout`).

### `Policy::update`

```rust
pub fn update<T, E>(path: &Path, f: impl FnOnce(&mut Policy) -> std::result::Result<T, E>)
    -> std::result::Result<T, E>
where
    E: From<tailnet_sync::Error>;
```

The closure keeps its own error type, and the crate's own failures (lock,
read, write) arrive as `E` through `From`. With `anyhow`, closures that use
`ensure!`, `bail!` or `?` infer `E = anyhow::Error`. A closure whose only
return is `Ok(())`, or that uses only a bare `?` on `tailnet_sync` results, may need one annotation, for example
`Ok::<_, anyhow::Error>(())`. `p.pin(...)` returns `tailnet_sync::Result`, so
`Policy::update(path, |p| p.pin(&net.tailnet))` infers
`E = tailnet_sync::Error`. Tests cover all three forms.

## Status

```rust
#[non_exhaustive]
pub struct Status { pub state: State, pub peers: Vec<PeerStatus> }

#[non_exhaustive]
pub enum State { Off, NotPinned, TailnetChanged, TailscaleUnavailable, Ready }

#[non_exhaustive]
pub struct PeerStatus {
    pub id: String,              // stable device ID, always present
    pub name: Option<String>,    // current name, else the last one remembered
    pub device: Option<Device>,  // address and online; None if not in the network given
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
- Otherwise, peers: every eligible device in the network, plus devices known
  only from `excluded` or `last_sync`, so an exclusion and the last receipt
  stay visible while a device is offline or discovery fails. A policy file
  that cannot be read is an `Err` with `PolicyRead`.

### Remembered names

`Policy` gains a `names` map (device ID to last seen display name), written
by `exclude` and `record_sync`, so a device known only from the policy is
not shown as a bare ID. The field is optional when reading, so 0.1 policy
files load unchanged. A 0.1 build cannot read a file that has it, so going
back to 0.1 after a 0.2 build has written a name needs the field removed.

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
  (for example `App::with_node(...)`) behind the same `Incoming`, `Session`
  and `Status`, with no `tailscale` command or OS interface in the
  app-facing types. Its listener may be a different type, since an embedded
  node may have no OS socket to expose. Either side can open a session, so
  a phone that only connects outward and never listens already works.
  Whether an embedded node (a separate tailnet device per app) is
  acceptable is Andy's product decision, to be made with the phone
  prototype.
- **IPv6 and several addresses.** `Device` is non-exhaustive, so it can gain
  an address list without breaking apps.
- **Frame deadlines.** A per-session timeout setter can be added if a slow
  mobile link needs it.
