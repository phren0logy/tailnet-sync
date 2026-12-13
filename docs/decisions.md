# Decisions

Product decisions made by the project owner. Revisit them only when the
situation they describe changes.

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
