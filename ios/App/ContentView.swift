import SwiftUI

struct ContentView: View {
    @State private var state = "Not started"
    @State private var loginURL: URL?
    @State private var me = ""
    @State private var peers: [Probe.Peer] = []
    @State private var log: [String] = []
    @State private var busy = false
    @State private var started = false
    /// Notes saved on the phone and not yet confirmed by the peer.
    @State private var pending: [String] = []
    @State private var flushing = false
    @State private var saved = 0
    @Environment(\.scenePhase) private var phase
    private let notePeer = ProcessInfo.processInfo.environment["TSP_NOTE_PEER"] ?? "strix"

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
                Section("Notes for \(notePeer)") {
                    Button("Save a note") { saveNote() }.disabled(me.isEmpty)
                    Text(pending.isEmpty ? "Nothing pending" : "Pending: \(pending.joined(separator: ", "))")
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
        .onChange(of: phase) { newPhase in
            switch newPhase {
            case .background:
                note("background: interrupting")
                Probe.interrupt()
            case .active:
                note("active")
                flush()
            default:
                break
            }
        }
    }

    /// Save locally first, then try to deliver; anything interrupted stays
    /// pending and is retried when the app is active again.
    private func saveNote() {
        saved += 1
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss"
        let text = "note-\(saved) \(formatter.string(from: Date()))"
        pending.append(text)
        note("saved \(text)")
        flush()
    }

    private func flush() {
        guard !flushing, let next = pending.first, !me.isEmpty else { return }
        flushing = true
        let peer = notePeer
        DispatchQueue.global().async {
            let result: Result<String, Error>
            do { result = .success(try Probe.sendNote(peer, next)) } catch { result = .failure(error) }
            DispatchQueue.main.async {
                flushing = false
                switch result {
                case .success(let msg):
                    pending.removeAll { $0 == next }
                    note("\(next) \(msg)")
                    flush()
                case .failure(let error):
                    note("\(next) still pending: \(error)")
                }
            }
        }
    }

    private func note(_ s: String) {
        log.append(s)
        print("probe: \(s)")
    }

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
            if let l = try? await Task.detached(operation: { try Probe.state() }).value {
                if l.state != state { note("state \(l.state)") }
                state = l.state
                let url = l.ready ? nil : l.url
                if let url, url != loginURL { note("log in at \(url.absoluteString)") }
                loginURL = url
                if l.ready { break }
            }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        for _ in 0..<30 {
            refresh()
            if !peers.isEmpty { break }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        note("running as \(me), peers: \(peers.map(\.name).joined(separator: ", "))")
        // For unattended tests: TSP_CONNECT=<peer> or TSP_LISTEN=1 at launch.
        let env = ProcessInfo.processInfo.environment
        if let peer = env["TSP_CONNECT"] {
            run("connect \(peer)") { try Probe.connect(peer) }
        } else if env["TSP_LISTEN"] != nil {
            run("listen") { try Probe.listenOnce() }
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
