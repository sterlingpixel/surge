import Foundation
import UIKit
import SurgeFFI

struct PeerDevice: Identifiable, Equatable {
    let id: String
    let name: String
    let platform: String
    let addrs: [String]
    let trusted: Bool
}

struct PendingOffer: Identifiable {
    var id: UInt64 { request }
    let request: UInt64
    let fromName: String
    let files: Int
    let totalBytes: UInt64
    let pairingCode: String
    let trusted: Bool
}

struct TransferRow: Identifiable {
    let id: UInt64
    let direction: String
    let peer: String
    var doneBytes: UInt64 = 0
    var totalBytes: UInt64 = 0
    var pairingCode: String?
    var mbps: Double?
    var status: String = "active"
}

struct MediaCastSession: Identifiable {
    var id: UInt64 { session }
    let session: UInt64
    let name: String
    let url: URL
}

struct ScreenCastSession: Identifiable {
    var id: UInt64 { session }
    let session: UInt64
    let name: String
    let codec: String
    let width: Int
    let height: Int
    let controllable: Bool
}

@MainActor
final class SurgeEngine: ObservableObject {
    static let shared = SurgeEngine()
    static let appGroup = "group.dev.surge.app"

    @Published var myName: String = UIDevice.current.name
    @Published var myId: String = ""
    @Published var peers: [PeerDevice] = []
    @Published var pendingOffer: PendingOffer?
    @Published var transfers: [TransferRow] = []
    @Published var activeMedia: MediaCastSession?
    @Published var activeScreen: ScreenCastSession?

    private nonisolated(unsafe) var handle: OpaquePointer?
    nonisolated(unsafe) var frameDecoder: VideoToolboxDecoder?

    private init() {}

    func startIfNeeded() {
        guard handle == nil else { return }
        let fm = FileManager.default
        let docs = fm.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let support = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Surge", isDirectory: true)
        let downloads = docs.appendingPathComponent("Surge", isDirectory: true)
        try? fm.createDirectory(at: support, withIntermediateDirectories: true)
        try? fm.createDirectory(at: downloads, withIntermediateDirectories: true)

        let cfg: [String: Any] = [
            "name": myName,
            "port": 47800,
            "config_dir": support.path,
            "download_dir": downloads.path,
            "untrusted": "ask",
        ]
        let cfgStr = String(data: try! JSONSerialization.data(withJSONObject: cfg), encoding: .utf8)!
        let retained = Unmanaged.passUnretained(self).toOpaque()

        let h = cfgStr.withCString { cstr in
            surge_start(cstr, surgeEventBridge, surgeFrameBridge, retained)
        }
        guard let h else {
            let err = surge_last_error().map { String(cString: $0) } ?? "unknown"
            fatalError("surge_start failed: \(err)")
        }
        handle = h

        if let infoPtr = surge_info(h) {
            defer { surge_string_free(infoPtr) }
            if let data = String(cString: infoPtr).data(using: .utf8),
               let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                myId = obj["id"] as? String ?? ""
            }
        }
        refreshPeers()
    }

    func refreshPeers() {
        guard let h = handle, let ptr = surge_peers(h) else { return }
        defer { surge_string_free(ptr) }
        guard let data = String(cString: ptr).data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else { return }
        peers = arr.compactMap { o in
            guard let id = o["id"] as? String else { return nil }
            return PeerDevice(
                id: id,
                name: o["name"] as? String ?? "?",
                platform: o["platform"] as? String ?? "?",
                addrs: o["addrs"] as? [String] ?? [],
                trusted: o["trusted"] as? Bool ?? false
            )
        }
    }

    func sendFiles(target: String, urls: [URL]) {
        guard let h = handle, !urls.isEmpty else { return }
        let staged = urls.compactMap { stageSecurityScoped($0) }
        guard let json = try? JSONSerialization.data(withJSONObject: staged.map(\.path)),
              let pathsStr = String(data: json, encoding: .utf8) else { return }
        target.withCString { t in
            pathsStr.withCString { p in
                _ = surge_send(h, t, p)
            }
        }
    }

    func castMedia(target: String, url: URL) {
        guard let h = handle, let local = stageSecurityScoped(url) else { return }
        target.withCString { t in
            local.path.withCString { p in
                _ = surge_cast_media(h, t, p)
            }
        }
    }

    /// Saves the chosen cast target into the shared App Group so the ReplayKit
    /// Broadcast Upload Extension knows which peer address to connect to.
    func prepareReplayKitTarget(_ target: String) {
        let resolved: String
        if let peer = peers.first(where: { $0.name == target || $0.id == target }),
           let addr = peer.addrs.first {
            resolved = addr
        } else {
            resolved = target
        }
        UserDefaults(suiteName: Self.appGroup)?.set(resolved, forKey: "broadcast_target")
    }

    func respond(request: UInt64, accept: Bool) {
        guard let h = handle else { return }
        _ = surge_respond(h, request, accept ? 1 : 0)
        if pendingOffer?.request == request { pendingOffer = nil }
    }

    func control(session: UInt64, json: String) {
        guard let h = handle else { return }
        json.withCString { c in
            _ = surge_session_control(h, session, c)
        }
    }

    fileprivate func handleEventJson(_ raw: String) {
        guard let data = raw.data(using: .utf8),
              let ev = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let type = ev["type"] as? String else { return }

        switch type {
        case "peer_found":
            refreshPeers()
        case "incoming_offer":
            pendingOffer = PendingOffer(
                request: (ev["request"] as? NSNumber)?.uint64Value ?? 0,
                fromName: ev["from_name"] as? String ?? "Device",
                files: ev["files"] as? Int ?? 0,
                totalBytes: (ev["total_bytes"] as? NSNumber)?.uint64Value ?? 0,
                pairingCode: ev["pairing_code"] as? String ?? "",
                trusted: ev["trusted"] as? Bool ?? false
            )
        case "transfer_started":
            let id = (ev["transfer"] as? NSNumber)?.uint64Value ?? 0
            transfers.insert(
                TransferRow(
                    id: id,
                    direction: ev["direction"] as? String ?? "send",
                    peer: ev["peer"] as? String ?? "",
                    totalBytes: (ev["total_bytes"] as? NSNumber)?.uint64Value ?? 0
                ),
                at: 0
            )
        case "connected":
            let id = (ev["transfer"] as? NSNumber)?.uint64Value ?? 0
            let trusted = ev["trusted"] as? Bool ?? false
            if let idx = transfers.firstIndex(where: { $0.id == id }), !trusted {
                transfers[idx].pairingCode = ev["pairing_code"] as? String
            }
        case "transfer_progress":
            let id = (ev["transfer"] as? NSNumber)?.uint64Value ?? 0
            if let idx = transfers.firstIndex(where: { $0.id == id }) {
                transfers[idx].doneBytes = (ev["done"] as? NSNumber)?.uint64Value ?? 0
                transfers[idx].totalBytes = (ev["total"] as? NSNumber)?.uint64Value ?? 0
            }
        case "transfer_done":
            let id = (ev["transfer"] as? NSNumber)?.uint64Value ?? 0
            if let idx = transfers.firstIndex(where: { $0.id == id }) {
                let bytes = (ev["bytes"] as? NSNumber)?.uint64Value ?? 0
                transfers[idx].doneBytes = bytes
                transfers[idx].totalBytes = bytes
                transfers[idx].mbps = ev["mbps"] as? Double
                transfers[idx].pairingCode = nil
                transfers[idx].status = "done"
            }
        case "media_session":
            if let urlStr = ev["url"] as? String, let url = URL(string: urlStr) {
                activeMedia = MediaCastSession(
                    session: (ev["session"] as? NSNumber)?.uint64Value ?? 0,
                    name: ev["name"] as? String ?? "Media",
                    url: url
                )
            }
        case "screen_session":
            let s = ScreenCastSession(
                session: (ev["session"] as? NSNumber)?.uint64Value ?? 0,
                name: ev["name"] as? String ?? "Screen",
                codec: ev["codec"] as? String ?? "h264",
                width: ev["width"] as? Int ?? 1920,
                height: ev["height"] as? Int ?? 1080,
                controllable: ev["controllable"] as? Bool ?? false
            )
            frameDecoder = VideoToolboxDecoder(codec: s.codec)
            activeScreen = s
        case "session_ended":
            let id = (ev["session"] as? NSNumber)?.uint64Value ?? 0
            if activeMedia?.session == id { activeMedia = nil }
            if activeScreen?.session == id {
                activeScreen = nil
                frameDecoder = nil
            }
        default:
            break
        }
    }

    private func stageSecurityScoped(_ url: URL) -> URL? {
        let accessed = url.startAccessingSecurityScopedResource()
        defer { if accessed { url.stopAccessingSecurityScopedResource() } }
        let dstDir = FileManager.default.temporaryDirectory.appendingPathComponent("surge_out", isDirectory: true)
        try? FileManager.default.createDirectory(at: dstDir, withIntermediateDirectories: true)
        let dst = dstDir.appendingPathComponent(url.lastPathComponent)
        try? FileManager.default.removeItem(at: dst)
        do {
            try FileManager.default.copyItem(at: url, to: dst)
            return dst
        } catch {
            return nil
        }
    }
}

private func surgeEventBridge(jsonPtr: UnsafePointer<CChar>?, user: UnsafeMutableRawPointer?) {
    guard let jsonPtr, let user else { return }
    let str = String(cString: jsonPtr)
    let engine = Unmanaged<SurgeEngine>.fromOpaque(user).takeUnretainedValue()
    Task { @MainActor in
        engine.handleEventJson(str)
    }
}

private func surgeFrameBridge(
    session: UInt64,
    data: UnsafePointer<UInt8>?,
    len: Int,
    ptsUs: UInt64,
    keyframe: Int32,
    config: Int32,
    user: UnsafeMutableRawPointer?
) {
    guard let data, len > 0, let user else { return }
    let engine = Unmanaged<SurgeEngine>.fromOpaque(user).takeUnretainedValue()
    let packet = Data(bytes: data, count: len)
    engine.frameDecoder?.decodeAnnexB(packet, ptsUs: ptsUs, isConfig: config != 0)
}
