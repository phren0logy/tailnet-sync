#!/bin/sh
# Build the Rust library (with the Go node inside) for the iPhone or the
# simulator: ./build-rust.sh iphonesimulator | iphoneos
# Xcode runs this before compiling, with PLATFORM_NAME set.
set -eu
platform="${1:-${PLATFORM_NAME:-iphonesimulator}}"
here="$(cd "$(dirname "$0")" && pwd)"
min=16.0
export PATH="$HOME/.cargo/bin:$HOME/.local/share/mise/shims:/opt/homebrew/bin:$PATH"
export IPHONEOS_DEPLOYMENT_TARGET=$min
sdk="$(xcrun --sdk "$platform" --show-sdk-path)"
case "$platform" in
  iphonesimulator) target=aarch64-apple-ios-sim; clang_target=arm64-apple-ios$min-simulator ;;
  iphoneos) target=aarch64-apple-ios; clang_target=arm64-apple-ios$min ;;
  *) echo "unknown platform $platform" >&2; exit 1 ;;
esac
export TSN_CC="$(xcrun --sdk "$platform" --find clang)"
export TSN_CGO_CFLAGS="-target $clang_target -isysroot $sdk"
# Xcode's environment confuses the host build scripts; drop the worst of it.
unset SDKROOT LD_RUNPATH_SEARCH_PATHS 2>/dev/null || true
cd "$here/ffi"
cargo build --release --target "$target"
mkdir -p "$here/build/$platform"
cp "target/$target/release/libtsprobe.a" "$here/build/$platform/libtsprobe.a"
echo "built $here/build/$platform/libtsprobe.a"
