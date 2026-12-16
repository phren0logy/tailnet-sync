# Changelog

## 0.3.0-alpha.1 — Unreleased (branch `embedded-only`)

Breaking change. Start one persistent `Node` per application process.
Use its discovery, connect, listen and interrupt methods. The system CLI,
interface binding, native listener handles and optional feature are gone.
Go tsnet now serves all connections directly. Existing policies still pin
the same tailnet, but each installation has a new node ID. Review exclusions
before migration. Wire compatibility with 0.2 is retained.

## Earlier prototype (branch `phone-proto`)

Experimental, outside the 0.2 freeze: the `embedded` feature, a Tailscale
node inside the app for phones. `Node` (start, state, discover, connect,
listen, interrupt), `NodeListener`, `NodeState`. The `node` example and
the `ios/` test app use it. Interrupts also cancel identity lookups and
prevent stale operations from joining the next session.

Additive desktop and embedded API changes include optional `SessionTimings`
and `Session::set_frame_timeout`. Failed checks and transfers now close
the stream. The default deadline, eligibility rules and hello are unchanged.

## 0.2.0 — 2026-12-15

The API frozen for the pilot; see [docs/api-0.2.md](docs/api-0.2.md). No
eligibility changes, and the session hello is byte for byte the 0.1 hello,
so 0.1.x and 0.2 devices sync with each other.

Breaking changes:

- `App` holds the app string and policy path. `App::connect` replaces
  `Session::connect`; `App::listen` replaces `listen` and returns a
  `Listener`. Its `accept` and `try_accept` return an `Incoming` without any
  Tailscale call; `Incoming::authenticate` replaces `Session::accept`.
- Every function returns `tailnet_sync::Error`, with `kind()` giving an
  `ErrorKind`. `?` in `anyhow` code keeps working. `Policy::update` keeps
  the closure's own error type (`E: From<Error>`); a closure whose only
  return is `Ok(..)` may need `Ok::<_, anyhow::Error>(..)`.
- `Device`, `Network` and `Policy` are non-exhaustive: use `Device::new`,
  `Network::new` and `Policy::default` instead of struct literals.
- `Policy::save` (unlocked) is removed, and the `tailnet` and `policy`
  module paths are private; everything is at the crate root.

Added:

- `App::status`: a read-only snapshot for sync screens, with no Tailscale
  call and no writes.
- `Policy::check` (why sync is not allowed), `exclude`, `include` and
  `record_sync`. The last two remember a device's display name in the
  policy's `names` map, which 0.1.7 reads and keeps.
- The hello accepts an optional `version`. A later transport version gets
  `VersionMismatch` ("update the other device") instead of a vague error.
- `Listener` exposes its OS socket (`AsFd`/`AsRawFd`, `AsSocket`/
  `AsRawSocket`). On Windows, authenticating clears a `WSAEventSelect`
  registration the stream inherited before making it blocking.

## 0.1.7 — 2026-12-15

No eligibility changes. One additive field.

- `Policy` reads and keeps an optional `names` map (device ID to last seen
  display name). 0.1 builds never write new names; the field exists so a
  policy written by 0.2, which records names for status, still loads after
  rolling back to 0.1.7. A policy without names is written exactly as
  before. The field is public, so code that builds a `Policy` from its
  fields or destructures it without `..` needs updating; neither pilot app
  does.
- Sessions put their stream back in blocking mode. On macOS and Windows a
  stream accepted from a non-blocking (polled) listener stays non-blocking,
  and every wait for a frame became a busy loop that used a full CPU core
  for up to 12 seconds. Results were still correct.

## 0.1.6 — 2026-12-15

No API or eligibility changes.

- macOS: `tailscale` commands run with `TAILSCALE_BE_CLI=1`. The Mac app's
  binary is both the menu-bar app and the CLI. Without a shell's
  environment, as for an app opened from Finder, it acted as the GUI:
  it printed "The Tailscale GUI failed to start" and exited 0, so every
  check failed with "invalid Tailscale reply" and the app never synced.
  Checked on a Mac with an empty environment: without the variable, the
  GUI message; with it, valid JSON and a real exchange with a Linux peer.

## 0.1.5 — 2026-12-13

No API or eligibility changes.

- `receive` no longer checks before reading, only after. The check before
  the read could only fail sooner; the check after it is the one that
  discards a frame from an excluded or changed peer, and it is unchanged.
  A round trip now runs four checks instead of six, so a third fewer
  `tailscale` commands. Latency gains are small over the internet because
  the removed check ran while waiting for the reply: Windows and macOS
  round trips to a Linux peer about 50 ms away stayed near 320 ms and
  390 ms. Measured per check: about 17 ms on Linux, 105 ms on Windows,
  130 ms on macOS.
- `examples/exchange.rs` has a `bench` mode.

## 0.1.4 — 2026-12-13

No API or eligibility changes.

- macOS: listening and connecting sockets are bound to the interface that
  owns the Tailscale address (`IP_BOUND_IF`), as Linux already was. Traffic
  can no longer use a LAN or VPN route that overlaps 100.64.0.0/10.
- The interface-binding test now needs only 127.0.0.1, so it also runs on
  a stock Mac. Tested on a Mac (the Tailscale address on one utun device):
  build, clippy, tests, and real exchanges with a Linux peer in both
  directions.

## 0.1.3 — 2026-12-13

No API or eligibility changes.

- macOS and Windows tested: build, clippy, tests and a real exchange with
  a Linux peer on each (Windows on MSVC with Build Tools 17.14; macOS also
  as the listener in Dashtext's paired test).
- The `tailscale` command is also found in the Mac app bundle, Homebrew and
  `%ProgramFiles%\Tailscale`, not just on the search path.
- Windows: no console window when running `tailscale`; policy saves retry
  while another process has the file open.
- Linux-only tests are gated, and loopback session tests skip instead of
  hanging where 127.0.0.2–4 are unavailable (stock macOS).
- `examples/exchange.rs`: a two-device smoke test.

## 0.1.2 — 2026-12-13

No API or eligibility changes.

- The crate no longer runs the coreutils `timeout` command. It starts
  `tailscale` directly, reads its output on a separate thread, and kills it
  after 4 seconds. This removes an outside dependency on Linux and one of
  the blockers for macOS and Windows (which still need the `tailscale`
  command on the search path and have never been run).
- Replies from `tailscale` are capped at 16 MiB.

## 0.1.1 — 2026-12-13

Fixes from an outside review. No API changes.

- A signal delivered to the app no longer ends a session: interrupted socket
  reads and writes are retried. A socket timeout now reports "frame timed
  out".
- Sessions set `TCP_NODELAY`, so small frames no longer wait for a delayed
  ACK (about 40 ms).
- `Policy::save` and `Policy::update` accept a bare file name such as
  `policy.json`; before, they replaced the file and then reported an error.
- `listen` sets `SO_REUSEADDR` only on Unix; on Windows it would let another
  program share the port.
- Docs: Linux only today (macOS and Windows lack `timeout`); the 12 s
  deadline includes waiting for the peer; listeners should refresh
  discovery on a timer, not per connection; `Policy::update` is not
  re-entrant; `listen` does not block same-machine connections.
- Also documented: product decisions and the ownership split
  (`docs/decisions.md`), alternatives considered (`docs/alternatives.md`),
  API docs for every public item, local checks (`scripts/check.sh`) in place
  of hosted CI.

## 0.1.0 — 2026-12-13

First pilot release, tested by Dashtext and Heddly between two Linux
devices with synthetic libraries.

- `discover`, `verify`, `Device`, `Network`: identity from the local
  Tailscale daemon only. Eligible peers are the same owner's untagged,
  unexpired devices in this tailnet. Missing or ambiguous data fails closed.
- `Policy` with `load`, `save`, `update`, `pin`, `allows`. Sync is on by
  default; `update` locks so concurrent writers cannot undo an exclusion.
- `listen` and `Session::connect` bind to this device's Tailscale address and,
  on Linux, to the interface that owns it.
- `Session`: opaque frames up to 2 MiB with a 12 second deadline each.
  Identity and policy are re-checked around every frame, so exclusion, sync
  off, an account switch or a reassigned address ends the session.
