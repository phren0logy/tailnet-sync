# Alternatives considered

Decision, 2026-12-13: build and keep this small crate instead of adopting an
existing library. We will keep reviewing the options below and revisit the
decision when a trigger listed here occurs, and before any tagged release.

The requirements that ruled options out:

- **No extra keys or pairing.** Being a member of the same tailnet, as the
  system Tailscale daemon reports it, is the only credential.
- **The real device is the identity.** Exclusions name the person's actual
  machines, so each device must appear once on the tailnet, not once per app.
- **Fail closed.** A missing or ambiguous identity field stops sync. It must
  never quietly read as "allowed".
- **Apps keep their own data.** Storage, merge rules, conflicts and UI stay in
  each app. The transport only carries opaque frames.

## Reviewed

Versions are the ones reviewed on 2026-12-13, from crates.io source.

| Option | What it is | Why not now | Revisit when |
| --- | --- | --- | --- |
| [`tailscale-rs`](https://github.com/tailscale/tailscale-rs) (`tailscale` 0.7.1, BSD-3-Clause) | Tailscale's own Rust implementation of a Tailscale node, built into the app | Each app joins the tailnet as its own device with its own auth key or login, so every machine appears once per app. Pre-1.0 with no compatibility guarantees. Peer lookup by name is "coming soon". No Android or iOS. Tailnet Lock and node sharing unsupported. | An app needs a phone or sandboxed build that cannot use the system `tailscale` command, or it gains a supported way to join as the existing device. Then add it as a second identity source behind this API. |
| [`truffle`](https://crates.io/crates/truffle) 0.7.31 (MIT) | Mesh messaging library with Tailscale-verified peers; about 44,000 lines and 525 tests | Embeds a downloaded Go `tsnet` node per app: extra devices, extra logins, and identity tied to that node rather than the real device. Also brings its own data sync, which overlaps with the apps' own. | Same as `tailscale-rs`, or it adds a mode that uses the system daemon. |
| [`libtailscale`](https://crates.io/crates/libtailscale) 0.2.2, [`tsnet`](https://crates.io/crates/tsnet) 0.1.0 | Rust bindings to Tailscale's embeddable Go library | Same embedded-node problem; `tsnet` is unmaintained since 2023. | Same as `tailscale-rs`. |
| [`tslocal`](https://crates.io/crates/tslocal) 1.1.0, [`tailscale-localapi`](https://crates.io/crates/tailscale-localapi) 0.6.0, `tailscale-cli` 2.1.1, `flashmind-tailscale` 0.3.0 | Clients for the system daemon's local API or command line | None exposes the stable tailnet ID this crate pins to. `tslocal` defaults every missing field to `false`/`0`, so a missing "shared from another tailnet" flag reads as "not shared". | One exposes the needed fields and reports missing ones as errors. It could then replace the `tailscale` command calls in `src/tailnet.rs`, which would also make each check faster. |
| [`iroh`](https://crates.io/crates/iroh) 1.7.0 | Mature peer-to-peer QUIC connections | Devices connect using iroh's own public keys, which brings back the key exchange and pairing we avoid. | We decide pairing is acceptable, or need sync outside a tailnet. |
| [`samod`](https://crates.io/crates/samod) 0.16.0 (automerge-repo in Rust) | App-level storage and sync for many Automerge documents | Not a transport, so it would sit in each app. Its storage cannot join Dashtext's single SQLite transaction (sync record, draft, tags and history saved together), and its write function cannot report failures. It expects long-lived connections run with Tokio, while sessions here are short and re-checked on every frame. It shares every document with every connected peer by default. It does not solve the apps' open conflict-modeling problems. | An app moves to many documents with live, always-connected editing. That would also need an idle-capable connection mode here. |

## Not found

No Rust crate offered framed sessions authenticated by the system Tailscale
daemon's identity. lib.rs blocked automated search, so the survey used the
crates.io search API (about 315 results for "tailscale", "tailnet", "tsnet"
and "headscale") and downloaded the source of the closest candidates.
