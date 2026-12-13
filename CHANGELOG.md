# Changelog

## Unreleased

Documentation only: Omatags renamed Heddly; product decisions and the ownership split (`docs/decisions.md`), alternatives
considered (`docs/alternatives.md`), API docs for every public item, local
checks (`scripts/check.sh`) in place of hosted CI.

## 0.1.0 — 2026-12-13

First pilot release, tested by Dashtext and Heddly (then called Omatags) between two Linux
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
