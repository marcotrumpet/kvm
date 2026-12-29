import Combine
import os
import UIKit

/// A computer this device can control.
struct Computer: Codable, Identifiable, Hashable {
    let id: String
    var name: String
}

/// Paired computers, the pairing flow and the live link. Main thread only, except where
/// noted. This device is only ever a remote control: it never takes input from the computer.
final class AppModel: ObservableObject {
    enum LinkState: Equatable {
        case idle, connecting, connected, stalled
    }

    struct PendingPairing: Equatable {
        let id: String
        let name: String
        /// Known once the computer has the request.
        var code: String?
    }

    @Published private(set) var computers: [Computer] = Store.computers
    @Published private(set) var pairing: PendingPairing?
    @Published var message: String?
    /// The computer being controlled (connected or reconnecting).
    @Published private(set) var active: Computer?
    @Published private(set) var link = LinkState.idle
    @Published private(set) var direct: Bool?
    @Published private(set) var latencyMs: Double?
    /// The computer's displays, while viewing its screen.
    @Published private(set) var displays: [DisplayInfo] = []
    /// The display viewed and pointed at (0: the computer's main display).
    @Published var selectedDisplay: UInt32 = 0 {
        didSet {
            guard oldValue != selectedDisplay, var p = videoParams else { return }
            p.display = selectedDisplay
            requestVideo(p)
            confineToViewedDisplay()
            if !followingPointer { forgetPointer() }
            placePointer()
        }
    }
    /// Where the computer's pointer is on the display shown, as fractions of it; nil while
    /// unknown. The computer doesn't say, so it is put somewhere known when its screen first
    /// shows, then followed by what is sent (its displays' sizes are in the same points).
    private(set) var pointer: CGPoint?
    /// The display's place when the pointer was last put on it.
    private var pointerBounds: CGRect?
    /// `selectedDisplay` is changing because the pointer went there.
    private var followingPointer = false

    /// The computer's keyboard focus went into a text field or out of one, or to another
    /// text field, while viewing it with `VideoParams.textFocus` and controlling it. Main thread.
    let textFocus = PassthroughSubject<TextFocus, Never>()

    struct TextFocus: Equatable {
        var editing: Bool
        /// A password field.
        var secure: Bool
    }

    let core: Core?
    /// Files to and from the computer; nil if KVM couldn't start.
    let files: FileTransfers?
    /// In the background, keeping the link only until the files are across.
    private var finishingFiles: AnyCancellable?
    private var backgroundTask = UIBackgroundTaskIdentifier.invalid
    let startError: String?
    /// Set while viewing; called on the core's thread with each encoded frame. Boxed in a
    /// class: a bare closure in the lock's generic state gained reabstraction thunks on every
    /// `withLock` (two per frame), and freeing thousands of them overflowed the stack.
    private let frameSink = OSAllocatedUnfairLock<FrameSink?>(initialState: nil)
    /// Where the computer's pointer is and how it looks, while viewing (core thread).
    private let cursorSink = OSAllocatedUnfairLock<CursorSink?>(initialState: nil)
    /// What we asked the computer to stream, re-sent after reconnecting.
    private var videoParams: VideoParams?
    private let audio = AudioPlayer()
    /// This device's microphone, sent while controlling the computer (`Prefs.sendMicrophone`).
    private let microphone = MicrophoneSender()
    private let latency = OSAllocatedUnfairLock(initialState: (ema: 0.0, published: Date.distantPast))

    init() {
        let fm = FileManager.default
        let support = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("KVM")
        let caches = fm.urls(for: .cachesDirectory, in: .userDomainMask)[0]
        do {
            let core = try Core(stateDir: support, logFile: caches.appendingPathComponent("kvm.log"),
                                name: UIDevice.current.name)
            self.core = core
            startError = nil
            files = FileTransfers(core: core)
            Core.setClipboardDirectory(caches.appendingPathComponent("Clipboard"))
        } catch {
            core = nil
            files = nil
            startError = "\(error)"
            return
        }
        core?.onEvent = { [weak self] in self?.handle($0) }
        microphone.onPayload = { [weak self] in self?.core?.sendMicrophone($0) }
        core?.onMachineEvent = { [weak self] event in DispatchQueue.main.async { self?.handle(event) } }
        core?.watchMachines()
        // Not SwiftUI's scenePhase: the home screen isn't told while the control screen covers it.
        for (name, react) in [(UIApplication.didEnterBackgroundNotification, AppModel.suspend),
                              (UIApplication.didBecomeActiveNotification, AppModel.resume)] {
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                guard let self else { return }
                react(self)()
            }
        }
    }

    // MARK: Pairing

    /// Asks the computer to accept this device. Its KVM Settings must be open.
    func pair(id rawID: String, name: String?) {
        let id = rawID.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard let core, id.count == 64, id.allSatisfy(\.isHexDigit), id != core.id else {
            message = "That isn't a KVM computer ID."
            return
        }
        guard core.requestPairing(id, remote: true) else { return }
        message = nil
        pairing = PendingPairing(id: id, name: name ?? "the computer")
    }

    /// Opens `kvm://pair?id=…&name=…` (the code in the Mac's KVM Settings). False if it isn't one.
    @discardableResult
    func open(_ url: URL) -> Bool {
        guard url.scheme == "kvm", url.host == "pair",
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems,
              let id = items.first(where: { $0.name == "id" })?.value else { return false }
        pair(id: id, name: items.first(where: { $0.name == "name" })?.value)
        return true
    }

    /// Stops waiting for the answer (a late "allow" on the computer is ignored).
    func cancelPairing() {
        pairing = nil
    }

    func remove(_ computer: Computer) {
        if active?.id == computer.id { disconnect() }
        computers.removeAll { $0.id == computer.id }
        Store.computers = computers
        SavedPassword.delete(for: computer.id)
    }

    private func handle(_ event: MachineEvent) {
        if case .pairCode(let id, let code) = event, pairing?.id == id {
            pairing?.code = code
            return
        }
        guard case .pairResult(let id, let accepted, let detail, let failed) = event, let pending = pairing, pending.id == id else { return }
        pairing = nil
        if accepted {
            let computer = Computer(id: id, name: detail.isEmpty ? pending.name : detail)
            computers.removeAll { $0.id == id }
            computers.append(computer)
            computers.sort { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
            Store.computers = computers
            message = nil
            connect(computer)
            MainActor.assumeIsolated { RemotePresenter.present(self) }
        } else if !failed {
            // Declined, or not in pairing mode (it declines without asking).
            message = "\(detail.isEmpty ? pending.name : detail) declined. Open KVM Settings on it and try again."
        } else {
            message = "Couldn't pair with \(pending.name): \(detail)"
        }
    }

    // MARK: Link

    func connect(_ computer: Computer) {
        guard let core else { return }
        if active?.id == computer.id, link != .idle { return }
        disconnect()
        active = computer
        link = .connecting
        _ = core.dialPeer(computer.id)
    }

    func disconnect() {
        stopFinishingFiles()
        core?.leave()
        core?.clearPeer()
        files?.connectionLost()
        active = nil
        resetLink(to: .idle)
        videoParams = nil
        selectedDisplay = 0
        forgetPointer()
    }

    /// The app went to the background: iOS suspends it, so drop the link cleanly. With files
    /// on their way, first use the half a minute or so iOS gives to finish them.
    func suspend() {
        guard active != nil else { return }
        core?.leave()
        guard let files, files.active, link == .connected, finishingFiles == nil else {
            dropLink()
            return
        }
        core?.stopVideo()
        audio.stop()
        microphone.stop()
        backgroundTask = UIApplication.shared.beginBackgroundTask { [weak self] in
            self?.stopFinishingFiles()
            self?.dropLink()
        }
        finishingFiles = files.objectWillChange.receive(on: DispatchQueue.main).sink { [weak self] in
            guard let self, finishingFiles != nil, !files.active else { return }
            dropLink()
            stopFinishingFiles()
        }
    }

    private func dropLink() {
        core?.clearPeer()
        files?.connectionLost()
        resetLink(to: .connecting)
    }

    private func stopFinishingFiles() {
        finishingFiles = nil
        guard backgroundTask != .invalid else { return }
        UIApplication.shared.endBackgroundTask(backgroundTask)
        backgroundTask = .invalid
    }

    func resume() {
        if finishingFiles != nil {
            // Back while the files were still going: the link is there, take control again.
            stopFinishingFiles()
            guard link == .connected else { return }
            if !Prefs.viewOnly { core?.enter() }
            updateMicrophone()
            if let videoParams { core?.requestVideo(videoParams) }
            return
        }
        guard let active, let core, link == .connecting, !core.isConnected else { return }
        _ = core.dialPeer(active.id)
    }

    /// Only watch: give control back (the computer then ignores this device's input), or
    /// take it again.
    func setViewOnly(_ on: Bool) {
        Prefs.viewOnly = on
        guard link == .connected else { return }
        if on {
            core?.leave()
        } else {
            core?.enter()
            pointerBounds = nil // it may have been moved meanwhile
            placePointer()
        }
    }

    func setMicrophone(_ on: Bool) {
        Prefs.sendMicrophone = on
        updateMicrophone()
    }

    /// Main thread: the microphone goes to the computer while connected to it, if wanted.
    private func updateMicrophone() {
        guard Prefs.sendMicrophone, link == .connected else {
            microphone.stop()
            return
        }
        microphone.start { [weak self] granted in
            if !granted { self?.message = "KVM can't use the microphone: allow it in Settings > Privacy & Security > Microphone." }
        }
    }

    private func resetLink(to state: LinkState) {
        link = state
        updateMicrophone()
        direct = nil
        latencyMs = nil
        displays = []
        pointerBounds = nil
        latency.withLock { $0.ema = 0 }
    }

    // MARK: Screen

    /// Starts (or updates) the stream; `sink` gets each frame on the core's thread, and
    /// `cursor` the computer's pointer, when it sends it apart from the picture.
    func view(_ params: VideoParams, sink: @escaping (Data) -> Void, cursor: @escaping (RemoteCursorChange) -> Void) {
        frameSink.withLock { $0 = FrameSink(send: sink) }
        cursorSink.withLock { $0 = CursorSink(send: cursor) }
        var params = params
        params.display = selectedDisplay
        requestVideo(params)
    }

    /// Silences the computer's sound until it is asked for again.
    func stopAudio() {
        audio.stop()
    }

    func stopViewing() {
        frameSink.withLock { $0 = nil }
        cursorSink.withLock { $0 = nil }
        audio.stop()
        videoParams = nil
        displays = []
        forgetPointer() // it roams over every display now
        core?.stopVideo()
        core?.confine(display: UInt32.max, edges: 0) // without a picture, the pointer roams freely
    }

    // MARK: Pointer

    /// The display viewed.
    var shownDisplay: DisplayInfo? {
        displays.first { selectedDisplay == 0 ? $0.main : $0.id == selectedDisplay }
    }

    /// Moves the computer's pointer by whole points of its desktop.
    func movePointer(dx: Int64, dy: Int64) {
        core?.sendMotion(dx: dx, dy: dy)
        guard !Prefs.viewOnly, let p = pointer, let b = shownDisplay?.bounds, b.width > 0, b.height > 0 else { return }
        pointer = CGPoint(x: min(max(p.x + CGFloat(dx) / b.width, 0), 1), y: min(max(p.y + CGFloat(dy) / b.height, 0), 1))
    }

    /// The computer says where its pointer is (fractions of the display shown), counting
    /// the motion still on its way: better than adding up the motion sent.
    func pointerReported(at p: CGPoint) {
        if !Prefs.viewOnly, videoParams != nil { pointer = p }
    }

    /// Puts the computer's pointer at a spot on the display shown (fractions of it).
    func point(at p: CGPoint) {
        core?.pointerAbs(x: p.x, y: p.y, display: selectedDisplay)
        if !Prefs.viewOnly { pointer = p }
    }

    /// The computer shown takes Apple Pencil as a drawing tablet's pen.
    var takesPen: Bool { videoParams != nil && !Prefs.viewOnly && displays.contains { $0.pen == true } }

    /// Apple Pencil on the display shown (samples in fractions of it).
    func pen(_ phase: PenEvent.Phase, eraser: Bool, _ samples: [PenEvent.Sample]) {
        core?.sendPen(PenEvent(phase: phase, eraser: eraser, display: selectedDisplay, samples: samples))
        if !Prefs.viewOnly, let last = samples.last { pointer = CGPoint(x: last.x, y: last.y) }
    }

    private func forgetPointer() {
        pointer = nil
        pointerBounds = nil
    }

    /// Puts the pointer where it was last known to be, or in the middle, when the display
    /// shown is new or changed its size. Not for a computer that doesn't give its displays'
    /// sizes in points: its pointer can't be followed.
    private func placePointer() {
        guard videoParams != nil, !Prefs.viewOnly, let b = shownDisplay?.bounds, b != pointerBounds else { return }
        pointerBounds = b
        point(at: pointer ?? CGPoint(x: 0.5, y: 0.5))
    }

    /// With several displays, keep the pointer on the one shown, so it can't vanish off the
    /// picture; pushing past an edge switches displays (`edgeExit`).
    private func confineToViewedDisplay() {
        guard videoParams != nil, displays.count > 1,
              let shown = displays.first(where: { selectedDisplay == 0 ? $0.main : $0.id == selectedDisplay }) else { return }
        core?.confine(display: shown.id, edges: Edge.all)
    }

    /// The pointer was pushed past an edge of the display shown: follow it onto the display
    /// next to it (the list is ordered left to right), entering at the matching spot.
    private func edgeExit(edge: Int, along: UInt16) {
        guard edge == 0 || edge == 1,
              let i = displays.firstIndex(where: { selectedDisplay == 0 ? $0.main : $0.id == selectedDisplay }) else {
            confineToViewedDisplay() // re-arm: no display that way
            return
        }
        let j = edge == 0 ? i - 1 : i + 1
        guard displays.indices.contains(j) else {
            confineToViewedDisplay()
            return
        }
        let next = displays[j]
        let entry = CGPoint(x: edge == 0 ? 0.99 : 0.01, y: Double(along) / 65535)
        core?.pointerAbs(x: entry.x, y: entry.y, display: next.id)
        pointer = entry
        pointerBounds = next.bounds
        followingPointer = true
        selectedDisplay = next.main ? 0 : next.id // re-requests the stream and confines
        followingPointer = false
    }

    /// After a decoding failure: ask again, which starts with a keyframe.
    func restartVideo() {
        if let videoParams { core?.requestVideo(videoParams) }
    }

    private func requestVideo(_ params: VideoParams) {
        videoParams = params
        core?.requestVideo(params)
    }

    // MARK: Clipboard

    /// Puts this device's clipboard on the computer's, for pasting there.
    func sendClipboard() {
        guard let payload = Clipboard.encodeGeneral() else {
            message = "The clipboard is empty."
            return
        }
        core?.sendClipboard(payload)
    }

    // MARK: Core events (core thread)

    private func handle(_ event: CoreEvent) {
        switch event {
        case .videoFrame(let data, _):
            frameSink.withLock { $0 }?.send(data)
        case .cursor(let position):
            cursorSink.withLock { $0 }?.send(.position(position))
        case .cursorImage(let image):
            cursorSink.withLock { $0 }?.send(.image(image))
        case .audio(let data):
            if videoParams?.audio == true { audio.handle(data) }
        case .textFocus(let editing, let secure):
            DispatchQueue.main.async { [self] in
                guard videoParams?.textFocus == true else { return }
                textFocus.send(TextFocus(editing: editing, secure: secure))
            }
        case .takenBack:
            DispatchQueue.main.async { [self] in
                message = "\(active?.name ?? "The computer") took back control."
                disconnect()
            }
        case .connected(let name, let peer):
            if !Prefs.viewOnly { core?.enter() }
            DispatchQueue.main.async { [self] in
                link = .connected
                guard finishingFiles == nil else {
                    core?.leave() // in the background: only the files go on
                    return
                }
                updateMicrophone()
                if let i = computers.firstIndex(where: { $0.id == peer }), computers[i].name != name, !name.isEmpty {
                    computers[i].name = name
                    Store.computers = computers
                    if active?.id == peer { active = computers[i] }
                }
                if let videoParams { core?.requestVideo(videoParams) }
            }
        case .recovered:
            DispatchQueue.main.async {
                self.link = .connected
                guard self.finishingFiles == nil else { return }
                if !Prefs.viewOnly { self.core?.enter() } // a stall hands control back; take it again
                self.updateMicrophone()
            }
        case .stalled:
            DispatchQueue.main.async {
                self.link = .stalled
                self.updateMicrophone()
            }
        case .disconnected:
            audio.stop()
            DispatchQueue.main.async {
                self.files?.connectionLost()
                self.resetLink(to: self.active == nil ? .idle : .connecting)
            }
        case .path(let direct, _):
            DispatchQueue.main.async { self.direct = direct }
        case .latency(let micros):
            let ms = Double(micros) / 1000
            let now = Date()
            let value = latency.withLock { l -> Double? in
                l.ema = l.ema == 0 ? ms : l.ema * 0.9 + ms * 0.1
                guard now.timeIntervalSince(l.published) >= 1 else { return nil }
                l.published = now
                return l.ema
            }
            if let value { DispatchQueue.main.async { self.latencyMs = value } }
        case .displayList(let data):
            let list = (try? JSONDecoder().decode([DisplayInfo].self, from: data)) ?? []
            DispatchQueue.main.async { [self] in
                displays = list
                if selectedDisplay != 0, !list.contains(where: { $0.id == selectedDisplay }) { selectedDisplay = 0 }
                confineToViewedDisplay()
                placePointer()
            }
        case .edgeExit(let edge, let along, _):
            DispatchQueue.main.async { self.edgeExit(edge: edge, along: along) }
        case .clipboard(let payload):
            DispatchQueue.main.async { Clipboard.write(payload) }
        case .fileSendProgress, .fileSendDone, .fileReceiveProgress, .fileReceived, .fileReceiveFailed:
            DispatchQueue.main.async { self.files?.handle(event) }
        default:
            break // this device is never controlled and never hosts its screen
        }
    }
}

/// The computer's pointer, sent apart from the picture.
enum RemoteCursorChange {
    case position(RemoteCursorPosition)
    case image(RemoteCursorImage)
}

private final class CursorSink: @unchecked Sendable {
    let send: (RemoteCursorChange) -> Void

    init(send: @escaping (RemoteCursorChange) -> Void) {
        self.send = send
    }
}

private final class FrameSink: @unchecked Sendable {
    let send: (Data) -> Void

    init(send: @escaping (Data) -> Void) {
        self.send = send
    }
}

private enum Store {
    static var computers: [Computer] {
        get {
            UserDefaults.standard.data(forKey: "computers").flatMap { try? JSONDecoder().decode([Computer].self, from: $0) } ?? []
        }
        set { UserDefaults.standard.set(try? JSONEncoder().encode(newValue), forKey: "computers") }
    }
}
