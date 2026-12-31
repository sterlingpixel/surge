import AVKit
import ReplayKit
import SwiftUI
import UniformTypeIdentifiers

@main
struct SurgeApp: App {
    @StateObject private var engine = SurgeEngine.shared

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(engine)
                .onAppear { engine.startIfNeeded() }
        }
    }
}

struct ContentView: View {
    @EnvironmentObject var engine: SurgeEngine
    @State private var selectedTarget: String?
    @State private var manualAddr: String = ""
    @State private var pickingFiles = false
    @State private var pickingMedia = false

    var body: some View {
        NavigationStack {
            List {
                Section("Nearby Devices (\(engine.peers.count))") {
                    ForEach(engine.peers) { peer in
                        Button {
                            selectedTarget = peer.name
                            engine.prepareReplayKitTarget(peer.name)
                        } label: {
                            HStack {
                                VStack(alignment: .leading) {
                                    Text(peer.name).font(.headline)
                                    Text("\(peer.platform) · \(peer.addrs.first ?? "")")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if peer.trusted {
                                    Text("Paired")
                                        .font(.caption2.bold())
                                        .padding(.horizontal, 8)
                                        .padding(.vertical, 4)
                                        .background(Color.green.opacity(0.2), in: Capsule())
                                }
                                if selectedTarget == peer.name {
                                    Image(systemName: "checkmark.circle.fill")
                                        .foregroundStyle(.blue)
                                }
                            }
                        }
                        .tint(.primary)
                    }

                    HStack {
                        TextField("192.168.1.20:47800", text: $manualAddr)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                        Button("Use") {
                            let trimmed = manualAddr.trimmingCharacters(in: .whitespaces)
                            guard !trimmed.isEmpty else { return }
                            selectedTarget = trimmed
                            engine.prepareReplayKitTarget(trimmed)
                        }
                        .disabled(manualAddr.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                }

                Section("Actions") {
                    HStack(spacing: 12) {
                        Button("Send Files") { pickingFiles = true }
                            .buttonStyle(.borderedProminent)
                            .disabled(selectedTarget == nil)

                        Button("Cast Media") { pickingMedia = true }
                            .buttonStyle(.bordered)
                            .disabled(selectedTarget == nil)

                        BroadcastPickerButton()
                            .frame(width: 44, height: 36)
                            .opacity(selectedTarget == nil ? 0.4 : 1.0)
                            .disabled(selectedTarget == nil)
                    }
                    Text("Note: iOS screen broadcast via ReplayKit is view-only because iOS does not expose a system-wide input injection API.")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                if !engine.transfers.isEmpty {
                    Section("Activity") {
                        ForEach(engine.transfers) { row in
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text("\(row.direction.uppercased()) · \(row.peer)").bold()
                                    Spacer()
                                    if let mbps = row.mbps {
                                        Text(String(format: "%.1f MB/s", mbps))
                                            .font(.caption.monospacedDigit())
                                    }
                                }
                                if let code = row.pairingCode {
                                    Text("Pairing code: \(code)")
                                        .font(.subheadline.monospaced())
                                }
                                ProgressView(
                                    value: row.totalBytes > 0 ? Double(row.doneBytes) : 0,
                                    total: row.totalBytes > 0 ? Double(row.totalBytes) : 1
                                )
                            }
                        }
                    }
                }
            }
            .navigationTitle("Surge")
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Text("\(engine.myName) · \(engine.myId.prefix(8))")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                }
            }
            .fileImporter(
                isPresented: $pickingFiles,
                allowedContentTypes: [.item],
                allowsMultipleSelection: true
            ) { result in
                if case .success(let urls) = result, let t = selectedTarget {
                    engine.sendFiles(target: t, urls: urls)
                }
            }
            .fileImporter(
                isPresented: $pickingMedia,
                allowedContentTypes: [.movie, .audio],
                allowsMultipleSelection: false
            ) { result in
                if case .success(let urls) = result, let url = urls.first, let t = selectedTarget {
                    engine.castMedia(target: t, url: url)
                }
            }
            .sheet(item: $engine.pendingOffer) { inc in
                VStack(spacing: 18) {
                    Text("Incoming Files").font(.title2.bold())
                    Text("\(inc.fromName) wants to send \(inc.files) file(s) (\(ByteCountFormatter.string(fromByteCount: Int64(inc.totalBytes), countStyle: .file))).")
                        .multilineTextAlignment(.center)
                    if !inc.trusted {
                        Text(inc.pairingCode)
                            .font(.system(size: 38, weight: .bold, design: .monospaced))
                            .padding()
                            .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
                    }
                    HStack(spacing: 16) {
                        Button("Decline", role: .cancel) {
                            engine.respond(request: inc.request, accept: false)
                        }
                        .buttonStyle(.bordered)
                        Button(inc.trusted ? "Accept" : "Accept & Pair") {
                            engine.respond(request: inc.request, accept: true)
                        }
                        .buttonStyle(.borderedProminent)
                    }
                }
                .padding(24)
                .presentationDetents([.medium])
            }
            .fullScreenCover(item: $engine.activeMedia) { media in
                MediaPlayerSheet(session: media)
            }
            .fullScreenCover(item: $engine.activeScreen) { scr in
                ScreenViewerSheet(session: scr)
            }
        }
    }
}

struct MediaPlayerSheet: View {
    @EnvironmentObject var engine: SurgeEngine
    let session: MediaCastSession
    @State private var player = AVPlayer()

    var body: some View {
        ZStack(alignment: .topTrailing) {
            VideoPlayer(player: player)
                .ignoresSafeArea()
                .onAppear {
                    player.replaceCurrentItem(with: AVPlayerItem(url: session.url))
                    player.play()
                }
                .onDisappear {
                    player.pause()
                    engine.control(session: session.session, json: "\"stop\"")
                }
            Button("Done") {
                engine.activeMedia = nil
            }
            .buttonStyle(.borderedProminent)
            .padding()
        }
    }
}

struct ScreenViewerSheet: View {
    @EnvironmentObject var engine: SurgeEngine
    let session: ScreenCastSession

    var body: some View {
        ZStack(alignment: .bottom) {
            SampleBufferLayerView(
                decoder: engine.frameDecoder,
                controllable: session.controllable
            ) { action, x, y in
                let payload = """
                {"Touch":{"action":"\(action)","pointer":0,"x":\(x),"y":\(y)}}
                """
                engine.control(session: session.session, json: payload)
            }
            .ignoresSafeArea()
            .onAppear {
                engine.control(session: session.session, json: "\"keyframe\"")
            }
            .onDisappear {
                engine.control(session: session.session, json: "\"stop\"")
            }

            HStack(spacing: 24) {
                if session.controllable {
                    Button("Back") { engine.control(session: session.session, json: "{\"Nav\":\"Back\"}") }
                    Button("Home") { engine.control(session: session.session, json: "{\"Nav\":\"Home\"}") }
                    Button("Recents") { engine.control(session: session.session, json: "{\"Nav\":\"Recents\"}") }
                }
                Button("Close") { engine.activeScreen = nil }
            }
            .buttonStyle(.bordered)
            .padding(12)
            .background(.ultraThinMaterial, in: Capsule())
            .padding(.bottom, 20)
        }
    }
}

struct SampleBufferLayerView: UIViewRepresentable {
    let decoder: VideoToolboxDecoder?
    let controllable: Bool
    let onTouch: (String, Float, Float) -> Void

    func makeUIView(context: Context) -> TouchLayerContainer {
        let v = TouchLayerContainer()
        v.onTouch = controllable ? onTouch : nil
        if let layer = decoder?.displayLayer {
            v.attach(layer)
        }
        return v
    }

    func updateUIView(_ uiView: TouchLayerContainer, context: Context) {
        uiView.onTouch = controllable ? onTouch : nil
    }
}

final class TouchLayerContainer: UIView {
    var onTouch: ((String, Float, Float) -> Void)?
    private weak var videoLayer: AVSampleBufferDisplayLayer?

    func attach(_ l: AVSampleBufferDisplayLayer) {
        l.frame = bounds
        layer.addSublayer(l)
        videoLayer = l
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        videoLayer?.frame = bounds
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        emit("Down", touches.first)
    }
    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        emit("Move", touches.first)
    }
    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        emit("Up", touches.first)
    }
    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        emit("Up", touches.first)
    }

    private func emit(_ action: String, _ touch: UITouch?) {
        guard let touch, let cb = onTouch, bounds.width > 0, bounds.height > 0 else { return }
        let p = touch.location(in: self)
        let x = Float(min(max(p.x / bounds.width, 0), 1))
        let y = Float(min(max(p.y / bounds.height, 0), 1))
        cb(action, x, y)
    }
}

struct BroadcastPickerButton: UIViewRepresentable {
    func makeUIView(context: Context) -> RPSystemBroadcastPickerView {
        let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 44, height: 36))
        picker.preferredExtension = "dev.surge.app.SurgeBroadcast"
        picker.showsMicrophoneButton = false
        return picker
    }

    func updateUIView(_ uiView: RPSystemBroadcastPickerView, context: Context) {}
}
