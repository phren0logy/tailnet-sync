import Foundation

/// Swift side of tsprobe.h. Every call blocks; run them off the main thread.
enum Probe {
    struct Failure: Error, CustomStringConvertible {
        let description: String
    }

    static func call(_ body: () -> UnsafeMutablePointer<CChar>?) throws -> Any {
        guard let p = body() else { throw Failure(description: "no reply") }
        defer { tsp_free(p) }
        let data = Data(bytes: p, count: strlen(p))
        let obj = try JSONSerialization.jsonObject(with: data, options: [.fragmentsAllowed])
        guard let dict = obj as? [String: Any] else { throw Failure(description: "bad reply") }
        if let error = dict["error"] as? String {
            let kind = dict["kind"] as? String
            throw Failure(description: kind.map { "\($0): \(error)" } ?? error)
        }
        return dict["ok"] ?? NSNull()
    }

    static func start(dir: URL, hostname: String) throws {
        _ = try call { tsp_start(dir.path, hostname) }
    }

    static func state() throws -> (ready: Bool, state: String, url: URL?) {
        let o = try call { tsp_state() } as? [String: Any] ?? [:]
        let url = (o["url"] as? String).flatMap(URL.init(string:))
        return (o["ready"] as? Bool ?? false, o["state"] as? String ?? "", url)
    }

    static func interrupt() { tsp_interrupt() }

    static func sendNote(_ peer: String, _ note: String) throws -> String {
        let o = try call { tsp_send_note(peer, note) } as? [String: Any] ?? [:]
        return "delivered to \(o["peer"] ?? "?") in \(o["ms"] ?? "?") ms"
    }

    struct Peer: Identifiable, Hashable {
        let id: String
        let name: String
        let ip: String
        let online: Bool
    }

    static func discover() throws -> (me: String, peers: [Peer]) {
        let o = try call { tsp_discover() } as? [String: Any] ?? [:]
        func peer(_ d: [String: Any]) -> Peer {
            Peer(id: d["id"] as? String ?? "", name: d["name"] as? String ?? "",
                 ip: d["ip"] as? String ?? "", online: d["online"] as? Bool ?? false)
        }
        let me = peer(o["me"] as? [String: Any] ?? [:])
        let peers = (o["peers"] as? [[String: Any]] ?? []).map(peer)
        return ("\(me.name) (\(me.ip))", peers)
    }

    static func connect(_ peer: String) throws -> String {
        let o = try call { tsp_connect(peer) } as? [String: Any] ?? [:]
        return "4 frames echoed by \(o["peer"] ?? "?") in \(o["ms"] ?? "?") ms"
    }

    static func listenOnce() throws -> String {
        let o = try call { tsp_listen_once() } as? [String: Any] ?? [:]
        return "echoed \(o["frames"] ?? "?") frames for \(o["peer"] ?? "?") in \(o["ms"] ?? "?") ms"
    }
}
