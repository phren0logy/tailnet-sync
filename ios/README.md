# iPhone prototype

A minimal SwiftUI app that runs tailnet-sync's embedded node
on an iPhone and exchanges frames with a desktop
running `cargo run --example exchange`. Not part of the library.

Needs a Mac with Xcode, rustup with the `aarch64-apple-ios` and
`aarch64-apple-ios-sim` targets, Go 1.27.5 or later, and XcodeGen.

    ./build-rust.sh iphonesimulator   # or iphoneos
    xcodegen
    open TailnetProbe.xcodeproj

On first start the app shows a Tailscale login link. The node joins the
tailnet as `tailnet-sync-phone`; remove it in the admin console when done.

## Save, interrupt and resume

Run the desktop example from the repository root with a private test directory.

    export TSN_HOSTNAME=tailnet-sync-node
    export TSP_RECEIPTS="$(mktemp -d)"
    TSP_DROP_FIRST_ACK=1 cargo run --example exchange -- listen 20

If the desktop has a different node name, set `TSP_NOTE_PEER` in the
iOS launch environment to match its MagicDNS label.

The phone writes a synthetic UUID note to its Application Support journal
before sending. The receiver stores one record per ID and deliberately
drops the first new note's acknowledgement. An ordinary echo cannot confirm
delivery. Retry the pending note after reopening the app. Expect one file,
an "already committed" log on retry and one more confirmed note on the phone.
Keep the same directory if restarting the listener. Omit TSP_DROP_FIRST_ACK
to acknowledge normally.

Repeat with a new note and lock immediately, then unlock and reopen. Also
try force-quitting with a pending note and switching Wi-Fi to cellular
before relaunch. Check the pending and confirmed counts and the desktop
files. This tests one durable effect per ID despite repeat transmissions.
It is an example protocol only. The library keeps no application records.
