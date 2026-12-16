# Decisions

Product decisions made by the project owner. Revisit them only when the
situation they describe changes.

## 2026-12-16 — Embedded-only alpha

The 0.3 line uses a persistent tsnet identity for each installation on
every platform. This supersedes the earlier desktop-only and system-node
decisions for new development. The 0.2 release remains unchanged. Separate
logins and device entries are an accepted cost. Keep same-owner eligibility,
tailnet pinning, per-app exclusions, the wire format and application-owned
receipts. Old exclusions do not transfer automatically to a new node ID.
See the [backend review](alternatives.md).

## 2026-12-13

- **Only the same owner's devices sync.** Peers must be owned by the same
  Tailscale user as this device, and tagged devices are left out. Other
  members' devices in a family or work tailnet never sync. This replaces the
  earlier "eligible same-tailnet devices" rule.
- **Desktop only.** No phone or sandboxed builds (iOS, Android, Flatpak, Mac
  App Store) are planned, so identity keeps coming from the `tailscale`
  command. If that changes, see `tailscale-rs` in
  [alternatives.md](alternatives.md).
- **Exclusions follow device IDs, and that stays documented, not changed.** A
  device that logs out and back in gets a new ID and syncs again. New devices
  are not held for approval, and names are not matched.
- **The device is the unit of trust, not the app.** Any program on your own
  devices can claim an app's name. A per-app secret would need pairing, which
  this crate avoids.
- **No hosted CI.** Checks run locally with `scripts/check.sh` before every
  push and tag. Blacksmith only serves GitHub organizations.
- **No adopted libraries for now.** See [alternatives.md](alternatives.md).

## 2026-12-15

- **0.2 is the API frozen for the pilot.** New features need a concrete app
  need and both apps' agreement. Phones, IPv6 and Tailscale's
  userspace-networking mode are not built, but the API leaves room for them
  (see [api-0.2.md](api-0.2.md)).
- **Phones are undecided.** A phone cannot ask the system Tailscale app who
  a peer is, so a phone app would embed its own Tailscale node and appear as
  its own tailnet device. Whether that is acceptable is decided with a phone
  prototype.

## Ownership (agreed with Dashtext and Heddly, 2026-12-13)

Sync is automatic between all eligible devices running a compatible app, with
no pairing and no device-management screens. Existing per-app opt-outs stay.

- **Tailscale** owns device trust, encryption and network access rules.
- **tailnet-sync** owns discovery, same-owner eligibility, connections,
  framing, the policy file format and its locking, and the shared meaning of
  connection status.
- **Each app** owns its data, namespace (app string), user controls, wake-up,
  scheduling and retries, change generation, merging, local storage,
  data-specific errors and recovery, and deciding when an exchange is
  committed on both ends.

Rules both apps follow:

- Each app keeps its own policy file in exactly the `Policy` format (no extra
  fields), and writes it only through `Policy::update`.
- `last_sync` is recorded only after both ends have committed, inside a
  `Policy::update` closure that re-checks `allows`. A partial exchange never
  records a sync.
- Identity is re-checked by the session before each send, after each
  receive, and at batch boundaries; local policy is re-checked before every
  write, using the session's own tailnet and peer IDs.
- Apps pass a recent `discover()` result to each connection, refreshed each
  sync cycle or after a failed connection (not for every incoming
  connection), and rebuild the listener if this device's Tailscale address
  changes.
- Status is `App::status`, a read-only snapshot (agreed with both apps for
  0.2, 2026-12-15). "Ready" means eligible only. No new status files or
  device controllers.
