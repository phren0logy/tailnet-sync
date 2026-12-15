# iPhone prototype

A minimal SwiftUI app that runs tailnet-sync's experimental embedded node
(`--features embedded`) on an iPhone and exchanges frames with a desktop
running `cargo run --example exchange`. Not part of the library.

Needs a Mac with Xcode, rustup with the `aarch64-apple-ios` and
`aarch64-apple-ios-sim` targets, Go 1.25 or later, and XcodeGen.

    ./build-rust.sh iphonesimulator   # or iphoneos
    xcodegen
    open TailnetProbe.xcodeproj

On first start the app shows a Tailscale login link. The node joins the
tailnet as `tailnet-sync-phone`; remove it in the admin console when done.
