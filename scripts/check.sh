#!/usr/bin/env bash
# Local CI. Host toolchain for format, lint and tests; Rust containers for
# the minimum Rust version and the macOS/Windows compile checks, so the host
# install is never changed. Needs podman (or docker) and network access to
# pull images and crates the first time.
set -euo pipefail
cd "$(dirname "$0")/.."

engine=${CONTAINER_ENGINE:-$(command -v podman || command -v docker)}
msrv=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
export RUSTFLAGS="-D warnings"

step() { printf '\n== %s\n' "$*"; }

step "format"
cargo fmt --check
(cd embedded/go && test -z "$(gofmt -l .)" && go vet ./... && go test -race ./...)
(cd ios/ffi && cargo fmt --check && cargo clippy --locked)
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
step "clippy"
cargo clippy --locked --all-targets
step "tests (synthetic, loopback only)"
cargo test --locked
cargo test --locked --example exchange

run() {
  local image=$1; shift
  "$engine" run --rm \
    -v "$PWD":/src:ro,z -w /src \
    -v tailnet-sync-cargo:/usr/local/cargo/registry \
    -e CARGO_TARGET_DIR=/tmp/target -e RUSTFLAGS \
    "$image" bash -ec "$*"
}

# These containers type-check only the Rust side. Cargo's links override
# suppresses the native build script without changing production builds.
step "minimum Rust version $msrv"
run "docker.io/library/rust:$msrv" '
  host=$(rustc -vV | sed -n "s/^host: //p")
  cargo check --locked --all-targets --config "target.$host.tsn.rustc-link-lib=[\"static=tsn\"]"'
step "macOS and Windows compile checks"
run docker.io/library/rust:1.100 "
  rustup target add aarch64-apple-darwin x86_64-pc-windows-msvc >/dev/null
  cargo check --locked --target aarch64-apple-darwin --config 'target.aarch64-apple-darwin.tsn.rustc-link-lib=[\"static=tsn\"]'
  cargo check --locked --target x86_64-pc-windows-msvc --config 'target.x86_64-pc-windows-msvc.tsn.rustc-link-lib=[\"static=tsn\"]' "
if cargo audit --version >/dev/null 2>&1; then
  step "dependency advisories"
  cargo audit
else
  step "dependency advisories skipped (install with: cargo install cargo-audit)"
fi
step "all checks passed"
