import SwiftUI

struct ContentView: View {
    @State private var state = "Not started"
    @State private var loginURL: URL?
    @State private var me = ""
    @State private var peers: [Probe.Peer] = []
    @State private var log: [String] = []
    @State private var busy = false
    @State private var started = false

    var body: some View {
        NavigationStack {
            List {
                Section("Node") {
                    Text(state)
                    if !me.isEmpty { Text("This device: \(me)") }
                    if let url = loginURL {
                        Link("Log in to Tailscale", destination: url)
                        Text(url.absoluteString).font(.caption).textSelection(.enabled)
                    }
                    Button("Listen for one session") { run("listen") { try Probe.listenOnce() } }
                        .disabled(busy || me.isEmpty)
                }
                Section("Eligible peers (tap to exchange)") {
                    ForEach(peers) { peer in
                        Button {
                            run("connect \(peer.name)") { try Probe.connect(peer.name) }
                        } label: {
                            HStack {
                                Text(peer.name)
                                Spacer()
                                Text(peer.online ? peer.ip : "offline").foregroundStyle(.secondary)
                            }
                        }
                        .disabled(busy)
                    }
                }
                Section("Log") {
                    ForEach(Array(log.enumerated().reversed()), id: \.offset) { Text($0.element).font(.caption) }
                }
            }
            .navigationTitle("Tailnet Probe")
            .toolbar { Button("Refresh") { refresh() }.disabled(!started) }
        }
        .task { await startNode() }
    }

    private func note(_ s: String) { log.append(s) }

    private func run(_ what: String, _ body: @escaping () throws -> String) {
        busy = true
        note("\(what)…")
        DispatchQueue.global().async {
            let result: String
            do { result = try body() } catch { result = "\(what) failed: \(error)" }
            DispatchQueue.main.async { note(result); busy = false }
        }
    }

    private func startNode() async {
        guard !started else { return }
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("tailnet-sync", isDirectory: true)
        do {
            try await Task.detached { try Probe.start(dir: dir, hostname: "tailnet-sync-phone") }.value
            started = true
            state = "Starting"
        } catch {
            state = "Start failed: \(error)"
            return
        }
        // Poll until logged in, then list peers.
        while true {
            if let l = try? await Task.detached(operation: { try Probe.login() }).value {
                state = l.state
                loginURL = l.running ? nil : l.url
                if l.running { break }
            }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        for _ in 0..<30 {
            refresh()
            if !peers.isEmpty { break }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
    }

    private func refresh() {
        do {
            let d = try Probe.discover()
            me = d.me
            peers = d.peers
        } catch {
            note("discover failed: \(error)")
        }
    }
}
