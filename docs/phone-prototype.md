# Phone prototype results (2026-12-15)

Historical results on branch `phone-proto` (including the CLI benchmark script). An embedded Tailscale node (Go `tsnet`, feature
`embedded`) inside a SwiftUI test app (`ios/`), talking to an unchanged
v0.2.0 desktop running `examples/exchange.rs`. Each exchange sends frames of
0 B, 5 B, 1 MiB and 2 MiB and checks the echoes, with the usual identity and
policy checks on both sides. Times cover the whole exchange.

| Setup | Direction | Time |
|---|---|---|
| iOS simulator, home Wi-Fi | phone to Strix | 475 ms, 590 ms |
| iOS simulator, home Wi-Fi | Strix to phone | 486 ms |
| iPhone 17 Pro Max, iOS 27.3, home Wi-Fi, first connection | phone to Strix | 5.3 s |
| same, later connections | phone to Strix | 1.0 s, 0.9 s, 0.65 s |
| same | Strix to phone | 682 ms, 752 ms |
| same, cellular, first connection | phone to Strix | 11.4 s |
| same, cellular, second connection | phone to Strix | 8.0 s |

Findings:

- The phone logs in once through a Tailscale login link and joins as its own
  device owned by the user, so desktops accept it with no changes, keys or
  pairing. The login survives app restarts.
- The first connection on a network is slow while Tailscale finds a path.
  Over cellular it found a direct path (45 ms ping); the remaining time is
  mostly uploading about 3 MiB over the cellular uplink.
- In the background, iOS suspends the app and the node is unreachable:
  connections to it time out after the 12 s frame deadline, and Tailscale
  ping gets no answer. When the app returns to the foreground the node
  recovers by itself within seconds; a pending accept completes normally.
  So a phone syncs while its app is open, and desktops should treat the
  phone as often offline. Background sync would need iOS background tasks
  and is not tested.
- Each new desktop listener must discover again to recognize a device that
  joined after it started (the exchange example checks for a refresh on
  accept after ten seconds; apps already discover periodically).
- App size: about 23 MB for an unsigned release build (Go node plus Rust).

## Follow-up for the Dashtext pilot

Dashtext found foreground-only sync enough for an iPhone pilot and asked
for cancellation that never blocks the UI, clear sign-in/ready/offline
states, and quick resume. Added:

- `Node::interrupt`: ends pending connects and accepts, open sessions and
  listeners at once, from any thread, with `ErrorKind::Interrupted`. The
  test app calls it when it goes to the background.
- `Node::state` returning `NodeState` (starting, needs login with URL,
  needs approval, ready, offline) in place of Tailscale's raw state name.
- Error text from the Go shim is now per call, so concurrent calls cannot
  see each other's errors.
- The test app saves notes locally, sends each to a peer, keeps any that
  were interrupted as pending, and retries when the app is active again,
  to test save-then-lock.

## Follow-up experiments (Linux, 2026-12-16)

- `python3 scripts/bench-localapi.py` reads the real local Linux daemon.
  After warm-up, 30 samples each of status and two whois calls including JSON
  decoding took 20.745 ms median (23.087 ms p95) via CLI and 1.495 ms median
  (1.912 ms p95) over the Unix socket. The script compares selected identity
  fields and sends no peer traffic. This isolates lookup costs. It does not
  run the full Rust verifier or prove platform parity. The library still uses
  the CLI on desktops. Before changing that, test daemon endpoint discovery,
  permissions, bounded reads and identical eligibility decisions on each OS.
- `cargo test slow_frame_deadlines -- --ignored --nocapture` sends 2 MiB
  in 16 KiB chunks 125 ms apart over loopback. The 12 s default timed out
  at 12.006 s. A 30 s deadline completed in 16.217 s. This synthetic link
  models a slow sender. Real cellular results above are for whole exchanges,
  so they do not justify raising the default for everyone. Prefer smaller
  frames or configure both endpoints for large transfers.
