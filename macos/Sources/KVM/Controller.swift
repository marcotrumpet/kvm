import AppKit
import Combine
import os

/// Who uses this Mac's mouse and keyboard. Peers are named by their ids.
enum Mode: Equatable {
    case local
    /// This Mac's mouse and keyboard drive that peer.
    case controlling(String)
    /// That peer's mouse and keyboard drive this Mac.
    case controlledBy(String)

    /// This Mac may take control of that peer (not while any peer drives it).
    func canControl(_ id: String) -> Bool {
        if case .controlledBy = self { return false }
        return true
    }
}

/// What the UI shows. Main thread only. Any paired computer's `PeerState` changing also
/// counts as this changing, so views and the menu observing it stay current.
final class AppState: ObservableObject {
    /// The paired computers, in the order they were paired.
    @Published var links: [PeerLink] = []
    @Published var mode = Mode.local
    @Published var tapRunning = false
    /// At least one paired computer is connected (AWDL follows this).
    @Published var connected = false
}

/// One paired computer, as the UI shows it. Main thread only.
final class PeerState: ObservableObject {
    @Published var connected = false
    @Published var peerName: String?
    @Published var direct: Bool?
    @Published var latencyMs: Double?
    @Published var stalled = false
    /// It is viewing this screen.
    @Published var sharingScreen = false
    /// This Mac is viewing its screen.
    @Published var viewingPeer = false
    /// Its displays, where they are (kept from the last connection).
    @Published var peerDisplays: [DisplayInfo]
    /// Its stored settings (shortcut, edge).
    @Published var config: PeerConfig

    init(config: PeerConfig) {
        self.config = config
        peerName = config.name
        peerDisplays = config.peerDisplays
    }
}

/// Shares this Mac's mouse and keyboard between the paired computers: one at a time, it
/// controls one of them or is controlled by one. Owns what there is only one of (the event
/// tap, injection, the cursor, the microphone) and one `PeerLink` per paired computer.
/// Input paths run on the tap thread and the core's event threads; the mode lock keeps
/// them consistent.
final class Controller {
    /// The node: its id, pairing, discovery. Links to peers are on handles of their own.
    let core: Core
    let capture = InputCapture()
    let state = AppState()
    let injector = Injector()
    /// This Mac's microphone, sent to the peer it controls (if the user wants that).
    private let microphone = MicrophoneSender()
    private let mode = OSAllocatedUnfairLock(initialState: Mode.local)
    /// The links by peer id, for any thread (`state.links` is main-thread only).
    private let byID = OSAllocatedUnfairLock(initialState: [String: PeerLink]())
    private var subscriptions: [String: AnyCancellable] = [:]

    init(core: Core) {
        self.core = core
        capture.onHotkey = { [unowned self] in toggle(peer: $0) }
        capture.onHoverEnter = { [unowned self] peer, location in
            DispatchQueue.main.async { self.link(peer)?.hoverEntered(at: location) }
        }
        capture.onEdgePush = { [unowned self] peer, point in link(peer)?.crossToPeer(leaving: point) }
        injector.onEdgeExit = { [unowned self] edge, along, display in
            inControl?.core.edgeExit(edge: edge, along: along, display: display)
        }
        microphone.onPayload = { [unowned self] data in underControl?.core.sendMicrophone(data) }
        ScreenLock.observe { [unowned self] in
            guard Settings.lockTogether else { return }
            for link in state.links where link.state.connected { link.core.sendLock() }
        }
        NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main
        ) { [unowned self] _ in
            updateEdges()
            for link in state.links { link.screensChanged() }
        }
        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.activeSpaceDidChangeNotification, object: nil, queue: .main
        ) { [unowned self] _ in
            if case .controlling = mode.withLock({ $0 }) { capture.repark() }
        }
        for config in Settings.peers where Controller.isValidID(config.id) && config.id != core.id {
            start(config)
        }
        updateHotkeys()
    }

    // MARK: Paired computers (main thread)

    /// Any thread.
    func link(_ id: String) -> PeerLink? {
        byID.withLock { $0[id] }
    }

    /// The peer controlling this Mac, if one is. Any thread.
    private var inControl: PeerLink? {
        guard case .controlledBy(let id) = mode.withLock({ $0 }) else { return nil }
        return link(id)
    }

    /// The peer this Mac controls, if any. Any thread.
    private var underControl: PeerLink? {
        guard case .controlling(let id) = mode.withLock({ $0 }) else { return nil }
        return link(id)
    }

    static func isValidID(_ id: String) -> Bool {
        id.count == 64 && id.allSatisfy(\.isHexDigit)
    }

    /// Pairs with one more computer, next to the others. Returns false if the id is invalid.
    @discardableResult
    func addPeer(_ id: String, name: String? = nil, settingsFrom old: PeerConfig? = nil) -> Bool {
        guard Controller.isValidID(id), id != core.id else { return false }
        if link(id) != nil { return true }
        var config = PeerConfig(id: id, name: name)
        if let old {
            config.hotkey = old.hotkey
            config.edgeEnabled = old.edgeEnabled
            config.edgePlacement = old.edgePlacement
            config.edgeOffset = old.edgeOffset
        } else if !Settings.peers.contains(where: { $0.hotkey == .default }) {
            // The first computer gets the usual shortcut; later ones are switched to from
            // their screen viewer until given one.
            config.hotkey = .default
        }
        Settings.peers.append(config)
        start(config)
        updateHotkeys()
        updateEdges()
        return true
    }

    /// Forgets a paired computer.
    func removePeer(_ id: String) {
        guard let link = link(id) else { return }
        returnToLocal(notifyPeer: true, only: id)
        link.shutdown()
        releaseControl(by: link)
        byID.withLock { $0[id] = nil }
        subscriptions[id] = nil
        state.links.removeAll { $0 === link }
        Settings.peers.removeAll { $0.id == id }
        PeerPassword.delete(for: id)
        linksChanged()
        updateHotkeys()
        updateEdges()
    }

    /// Pairs with `id` instead of `old`, keeping `old`'s shortcut and arrangement.
    func replacePeer(_ old: String, with id: String, name: String?) -> Bool {
        guard Controller.isValidID(id) else { return false }
        let settings = Settings.peers.first { $0.id == old }
        removePeer(old)
        return addPeer(id, name: name, settingsFrom: settings)
    }

    private func start(_ config: PeerConfig) {
        // Indicator slot 1 is the remote controls' (RemoteHost).
        let slot = state.links.isEmpty ? 0 : state.links.count + 1
        let link = PeerLink(config: config, node: Core(secondaryOf: core), controller: self, slot: slot)
        byID.withLock { $0[config.id] = link }
        state.links.append(link)
        subscriptions[config.id] = link.state.objectWillChange.sink { [weak self] in
            self?.state.objectWillChange.send()
        }
        link.start()
    }

    /// Main thread: a link connected or disconnected.
    func linksChanged() {
        let connected = state.links.contains { $0.state.connected }
        if state.connected != connected { state.connected = connected }
    }

    /// Gives `peer` this shortcut (nil: none). Another peer with the same one loses it.
    func setHotkey(_ hotkey: Hotkey?, for peer: String) {
        for link in state.links where link.id != peer && hotkey != nil && link.state.config.hotkey == hotkey {
            link.update { $0.hotkey = nil }
        }
        link(peer)?.update { $0.hotkey = hotkey }
    }

    /// Main thread: tell the event tap about the shortcuts.
    func updateHotkeys() {
        capture.setHotkeys(state.links.compactMap { link in link.state.config.hotkey.map { ($0, link.id) } })
    }

    /// Main thread: tell the event tap whether and where to watch for moving across. One
    /// peer per side: the first paired wins.
    func updateEdges() {
        var edges: [Edge: String] = [:]
        for link in state.links where link.state.connected {
            if let side = link.state.config.edgeSide, edges[side] == nil { edges[side] = link.id }
        }
        capture.setEdges(edges, displays: Displays.bounds().map(\.rect))
    }

    /// The other peer already moved to by pushing the pointer past `side`, if any. Main thread.
    func edgeOwner(of side: Edge, except peer: String) -> PeerLink? {
        state.links.first { $0.id != peer && $0.state.config.edgeSide == side }
    }

    /// Stops everything, for quitting. Main thread.
    func shutdown() {
        returnToLocal(notifyPeer: true)
        for link in state.links { link.shutdown() }
    }

    // MARK: Switching (any thread)

    var currentMode: Mode { mode.withLock { $0 } }

    func isControlling(_ link: PeerLink) -> Bool { currentMode == .controlling(link.id) }
    func isControlled(by link: PeerLink) -> Bool { currentMode == .controlledBy(link.id) }

    /// A peer's shortcut: control it, come back from it, or switch to it from another.
    func toggle(peer id: String) {
        guard let target = link(id) else { return }
        target.clearResume()
        let current = mode.withLock { $0 }
        Log.info("switch to \(id.prefix(8)) requested: mode=\(current) connected=\(target.core.isConnected)")
        switch current {
        case .local:
            target.controlPeer()
        case .controlling(id):
            returnToLocal(notifyPeer: true)
        case .controlling:
            // Not reachable: come back here rather than stay on the other one.
            if !target.core.isConnected { returnToLocal(notifyPeer: true) }
            target.controlPeer()
        case .controlledBy:
            break // the hotkey belongs to the machine in control
        }
    }

    /// Takes control of `link`, from this Mac or straight from another peer. False if this
    /// Mac is controlled by a peer (or already controls this one).
    func beginControl(of link: PeerLink) -> Bool {
        let previous = mode.withLock { m -> String?? in
            switch m {
            case .local:
                m = .controlling(link.id)
                return .some(nil)
            case .controlling(let other) where other != link.id:
                m = .controlling(link.id)
                return .some(other)
            default:
                return nil
            }
        }
        guard let previous else { return false }
        capture.beginRemote(to: link.core)
        if let previous, let old = self.link(previous) {
            old.core.leave()
            old.didLoseControl()
            Log.info("switched from \(previous.prefix(8)) to \(link.id.prefix(8))")
        } else {
            Cursor.detach()
        }
        link.core.enter()
        Log.info("controlling \(link.id.prefix(8))")
        publish()
        return true
    }

    /// Back to this Mac from the peer it controls (`only`: if it is that one).
    func returnToLocal(notifyPeer: Bool, only peer: String? = nil) {
        let left = mode.withLock { m -> String? in
            guard case .controlling(let id) = m, peer == nil || peer == id else { return nil }
            m = .local
            return id
        }
        guard let left else { return }
        capture.endRemote()
        capture.disarmHover()
        capture.disarmEdge()
        let link = link(left)
        link?.didLoseControl()
        if notifyPeer { link?.core.leave() }
        Cursor.attach()
        Log.info("back to this Mac")
        publish()
    }

    /// `link` took control of this Mac. Any other peer controlling it is told it was taken back.
    func takenControl(by link: PeerLink) {
        Log.info("\(link.id.prefix(8)) took control (accessibility=\(Permissions.accessibility))")
        if !Permissions.accessibility {
            Log.warn("Accessibility not granted: macOS drops the peer's input on this Mac")
        }
        returnToLocal(notifyPeer: true)
        let previous = mode.withLock { m -> String? in
            defer { m = .controlledBy(link.id) }
            if case .controlledBy(let other) = m, other != link.id { return other }
            return nil
        }
        if let previous, let old = self.link(previous) {
            _ = old.core.takeBack()
            Log.info("took this Mac back from \(previous.prefix(8)) for \(link.id.prefix(8))")
        }
        injector.begin()
        Wake.display()
        publish()
    }

    /// `link` stopped controlling this Mac (or went away).
    func releaseControl(by link: PeerLink) {
        let was = mode.withLock { m -> Bool in
            guard m == .controlledBy(link.id) else { return false }
            m = .local
            return true
        }
        guard was else { return }
        injector.end()
        Microphone.sink.stop()
        publish()
    }

    private func publish() {
        let mode = currentMode
        DispatchQueue.main.async {
            self.state.mode = mode
            for link in self.state.links { link.updateIndicator() }
            self.updateMicrophone()
        }
    }

    /// Main thread: the microphone goes to the controlled peer, if wanted.
    func updateMicrophone() {
        if Settings.sendMicrophone, case .controlling = state.mode {
            microphone.start { granted in
                if !granted { Log.warn("microphone access denied: allow KVM in System Settings > Privacy & Security > Microphone") }
            }
        } else {
            microphone.stop()
        }
    }
}

/// The link with one paired computer: its session, screen viewer, screen sharing, clipboard
/// and files, and how control of it was taken. Events arrive on the core's event thread.
final class PeerLink {
    let id: String
    let core: Core
    let state: PeerState
    let screenHost: ScreenHost
    let files: FileTransfers
    private unowned let controller: Controller
    private let clipboard: ClipboardSync
    private let viewer = ScreenViewer()
    private let audio = AudioPlayer()
    private let indicator: ControlIndicator
    /// How control of the peer was taken: it decides what an edge exit does.
    private enum Entry {
        case hotkey
        /// From the screen viewer (confined to the viewed display).
        case viewer
        /// Moving the pointer past this Mac's edge (confined to the peer's desktop).
        case edge
    }
    private let entry = OSAllocatedUnfairLock(initialState: Entry.hotkey)
    /// Control of the peer was dropped by a stall, not by the user: taken again if the link
    /// recovers before it is closed, so a brief hiccup doesn't need the hotkey again.
    private let resumeAfterStall = OSAllocatedUnfairLock<Entry?>(initialState: nil)
    /// Its settings, for any thread (the tap thread reads the arrangement).
    private let config: OSAllocatedUnfairLock<PeerConfig>
    /// The peer's displays, as it last told us.
    private let peerDisplays = OSAllocatedUnfairLock(initialState: [DisplayInfo]())
    private let latency = OSAllocatedUnfairLock(initialState: (ema: 0.0, published: Date.distantPast))

    init(config: PeerConfig, node: Core, controller: Controller, slot: Int) {
        id = config.id
        core = node
        state = PeerState(config: config)
        self.config = OSAllocatedUnfairLock(initialState: config)
        self.controller = controller
        indicator = ControlIndicator(slot: slot)
        screenHost = ScreenHost(core: node)
        files = FileTransfers(core: node)
        clipboard = ClipboardSync(core: node)
        core.onEvent = { [unowned self] in handle($0) }
        screenHost.onSharingChanged = { [unowned self] in
            state.sharingScreen = $0
            updateIndicator()
        }
        indicator.onTakeBack = { [unowned self] in
            if self.core.takeBack() { Log.info("took this Mac back from \(id.prefix(8))") }
        }
        viewer.onClose = { [unowned self] in
            self.core.stopVideo()
            audio.stop()
            state.viewingPeer = false
            updateHoverRect()
        }
        viewer.onClick = { [unowned self] point in controlFromViewer(at: point) }
        viewer.isControlling = { [unowned self] in controller.isControlling(self) }
        // The peer's pointer in the viewer follows this Mac's motion without waiting for it.
        core.onPointerMotion = { [unowned self] dx, dy in viewer.pointerMoved(dx: dx, dy: dy) }
        // Turning view only on while controlling from the viewer hands control back.
        viewer.onViewOnlyChanged = { [unowned self] in
            if Settings.viewerViewOnly, entry.withLock({ $0 }) == .viewer {
                controller.returnToLocal(notifyPeer: true, only: id)
            }
            updateHoverRect()
        }
        viewer.onPictureMoved = { [unowned self] in updateHoverRect() }
        viewer.onDecodeFailure = { [unowned self] in self.core.requestVideo(videoParams()) }
        viewer.onStreamSettingsChanged = { [unowned self] in
            if !Settings.viewerAudio { audio.stop() }
            if state.viewingPeer { self.core.requestVideo(videoParams()) }
        }
        viewer.onDrop = { [unowned self] urls in files.send(urls) }
        clipboard.onNotice = { [unowned self] message in files.report(message) }
        clipboard.start()
    }

    /// Main thread.
    var name: String { state.peerName ?? "Other computer" }

    /// Starts the link. Main thread.
    func start() {
        if !core.setPeer(id) { Log.warn("invalid peer id \(id.prefix(8))") }
    }

    /// Main thread: drops the link and closes what shows the peer.
    func shutdown() {
        resumeAfterStall.withLock { $0 = nil }
        viewer.close()
        screenHost.stop()
        audio.stop()
        indicator.update(name: name, controlling: false, viewing: false)
        core.clearPeer()
    }

    /// Changes and saves its settings. Main thread.
    func update(_ change: (inout PeerConfig) -> Void) {
        let new = config.withLock { c -> PeerConfig in
            change(&c)
            return c
        }
        guard new != state.config else { return }
        state.config = new
        Settings.updatePeer(id, change)
        controller.updateHotkeys()
        controller.updateEdges()
    }

    func clearResume() {
        resumeAfterStall.withLock { $0 = nil }
    }

    /// Control of it ended or moved to another peer. Any thread.
    func didLoseControl() {
        entry.withLock { $0 = .hotkey }
    }

    /// Opens the window with the peer's screen. Main thread only.
    func viewPeerScreen() {
        guard state.connected else { core.retryNow(); NSSound.beep(); return }
        let back = state.config.hotkey.map { "\($0.display) to return" } ?? "move out of the picture to return"
        viewer.show(title: "\(name) — click to control, \(back)")
        state.viewingPeer = true
        updateHoverRect()
        core.requestVideo(videoParams())
    }

    func stopViewing() {
        viewer.close()
    }

    /// What to ask the peer for, from the viewer's settings and window. Main thread only.
    private func videoParams() -> VideoParams {
        // Without matching, ask for up to 4K; the peer never sends more than its display has.
        let size = Settings.viewerMatchesWindow || viewer.fitsHost ? (viewer.videoPixelSize ?? CGSize(width: 1920, height: 1200))
                                                                   : CGSize(width: 3840, height: 2400)
        var params = Settings.viewerQuality.params(maxSize: size)
        params.display = viewer.selectedDisplay
        params.fitHost = viewer.fitsHost ? .size : .off
        params.hevc = VideoFrames.decodesHEVC
        params.audio = Settings.viewerAudio
        params.textSize = Settings.viewerTextSize
        return params
    }

    /// This Mac's displays were plugged in, removed or rearranged. Main thread.
    func screensChanged() {
        guard state.connected else { return }
        core.sendDisplayList(Displays.encode(Displays.current()))
        if state.sharingScreen { screenHost.displaysChanged() }
    }

    /// Both desktops side by side, if the peer has said where its displays are. Any thread.
    private func arrangement() -> Arrangement? {
        let (side, offset) = config.withLock { ($0.edgeSide, $0.edgeOffset) }
        guard let side else { return nil }
        let peer = peerDisplays.withLock { $0 }.compactMap { d in d.bounds.map { (id: d.id, rect: $0) } }
        guard !peer.isEmpty else { return nil }
        return Arrangement(side: side, offset: offset, local: Displays.bounds(), peer: peer)
    }

    /// Tap thread: the pointer was pushed past this Mac's edge towards the peer. Control
    /// goes across, the peer's pointer starting at the matching spot on its facing edge.
    func crossToPeer(leaving point: CGPoint) {
        guard controller.currentMode == .local, core.isConnected else { return }
        guard let arrangement = arrangement(), let start = arrangement.entry(leaving: point) else {
            Log.warn("can't move across: the other computer hasn't said where its displays are")
            return
        }
        controlPeer()
        guard controller.isControlling(self) else { return }
        entry.withLock { $0 = .edge }
        core.pointerAbs(x: start.x, y: start.y, display: start.display)
        core.confine(display: UInt32.max, edges: arrangement.side.opposite.mask)
    }

    /// Core thread: the link came back after a stall took control of the peer away. Takes it
    /// again the way it was taken, unless this Mac is doing something else by now.
    private func resumeControl(_ how: Entry) {
        guard controller.currentMode == .local, core.isConnected else { return }
        Log.info("link recovered: controlling \(id.prefix(8)) again")
        controlPeer()
        guard controller.isControlling(self) else { return }
        switch how {
        case .hotkey:
            break
        case .edge:
            guard let arrangement = arrangement() else { break }
            entry.withLock { $0 = .edge }
            core.confine(display: UInt32.max, edges: arrangement.side.opposite.mask)
        case .viewer:
            entry.withLock { $0 = .viewer }
            DispatchQueue.main.async {
                self.core.confine(display: self.viewer.selectedDisplay, edges: Edge.all)
            }
        }
    }

    /// Main thread: tell the event tap where the viewer's picture is.
    private func updateHoverRect() {
        let hover = Settings.viewerHoverControl && !Settings.viewerViewOnly && state.connected && state.viewingPeer
        controller.capture.setHoverRect(hover ? viewer.pictureRect : nil, peer: id)
    }

    /// Main thread: the pointer entered the picture.
    func hoverEntered(at location: CGPoint) {
        guard Settings.viewerHoverControl, !Settings.viewerViewOnly, NSEvent.pressedMouseButtons == 0,
              viewer.isFrontmost(at: location), let point = viewer.fraction(at: location) else { return }
        controlFromViewer(at: point)
    }

    /// Takes control like the hotkey does, from a point in the viewer's picture: the peer's
    /// pointer starts there, stays on the viewed display, and leaving it hands control back.
    /// Works from this Mac or while controlling another peer.
    private func controlFromViewer(at point: CGPoint) {
        guard !Settings.viewerViewOnly else { return }
        if !controller.isControlling(self) {
            controlPeer()
        }
        guard controller.isControlling(self) else { return }
        entry.withLock { $0 = .viewer }
        core.pointerAbs(x: point.x, y: point.y, display: viewer.selectedDisplay)
        core.confine(display: viewer.selectedDisplay, edges: Edge.all)
        viewer.cursorJumped(to: point)
    }

    /// Any thread.
    /// This Mac is controlling it.
    var isControlled: Bool { controller.isControlling(self) }

    func controlPeer() {
        guard core.isConnected else {
            core.retryNow()
            // Asleep, perhaps: try waking it (it connects back once it is up).
            if Settings.wakePeer, let mac = config.withLock({ $0.wakeAddress }), Core.wake(mac: mac) {
                Log.info("\(id.prefix(8)) not connected: sent it a wake-on-LAN packet")
            } else {
                Log.warn("can't control \(id.prefix(8)): not connected")
                NSSound.beep()
            }
            return
        }
        _ = controller.beginControl(of: self)
    }

    private func handle(_ event: CoreEvent) {
        let injector = controller.injector
        switch event {
        case .move(let dx, let dy):
            if controller.isControlled(by: self) { injector.move(dx: dx, dy: dy) }
        case .scroll(let dx, let dy):
            if controller.isControlled(by: self) { injector.scroll(dx: dx, dy: dy) }
        case .key(let hid, let down):
            if controller.isControlled(by: self) { injector.key(hid: hid, down: down) }
        case .button(let b, let down):
            if controller.isControlled(by: self) { injector.button(b, down: down) }
        case .wheel(let dx, let dy):
            if controller.isControlled(by: self) { injector.wheel(dx: dx, dy: dy) }
        case .consumer(let usage, let down):
            if controller.isControlled(by: self) { injector.consumer(usage: usage, down: down) }
        case .text(let text):
            if controller.isControlled(by: self) { injector.type(text) }
        case .pen(let p):
            if controller.isControlled(by: self) { injector.pen(p) }
        case .gesture(let g):
            if controller.isControlled(by: self) { injector.gesture(g) }
        case .entered:
            resumeAfterStall.withLock { $0 = nil }
            controller.takenControl(by: self)
        case .left:
            Log.info("\(id.prefix(8)) released control")
            controller.releaseControl(by: self)
        case .videoRequested(let params):
            Log.info("\(id.prefix(8)) asked to view this screen")
            DispatchQueue.main.async {
                self.screenHost.start(params)
                // Again: starting may have added or resized a display for the viewer.
                self.core.sendDisplayList(Displays.encode(Displays.current()))
            }
        case .videoStopped:
            DispatchQueue.main.async { self.screenHost.stop() }
        case .keyframeRequested:
            screenHost.requestKeyframe()
        case .videoBitrate(let kbps):
            screenHost.setBitrate(kbps)
        case .clipboard(let payload):
            DispatchQueue.main.async { self.clipboard.received(payload) }
        // Copied files are tracked on this thread: a paste waiting for them blocks main.
        case .fileReceived(let transfer, _, _, let count, true):
            clipboard.fileArrived(transfer: transfer, count: count)
        case .fileReceiveFailed(let transfer, let message, true):
            clipboard.fileFailed(transfer: transfer, message: message)
        case .fileReceiveProgress(_, _, _, _, true):
            break
        case .fileSendProgress, .fileSendDone, .fileReceiveProgress, .fileReceived, .fileReceiveFailed:
            DispatchQueue.main.async { self.files.handle(event) }
        case .videoFrame(let data, let keyframe):
            viewer.handle(frame: data, keyframe: keyframe)
        case .cursor(let position):
            viewer.handle(cursor: position)
        case .cursorImage(let image):
            viewer.handle(cursorImage: image)
        case .textFocus:
            break // this Mac's viewer has a hardware keyboard: it doesn't ask
        case .audio(let data):
            if Settings.viewerAudio { audio.handle(data) }
        case .microphone(let data):
            if controller.isControlled(by: self) { Microphone.sink.handle(data) }
        case .lockRequested:
            guard Settings.lockTogether else { break }
            controller.returnToLocal(notifyPeer: true) // nothing to control on a locked screen
            DispatchQueue.main.async {
                ScreenLock.lock()
                // Our own lock notice isn't sent for a requested lock: pass it on here.
                for link in self.controller.state.links where link !== self && link.state.connected {
                    link.core.sendLock()
                }
            }
        case .wakeAddress(let mac):
            DispatchQueue.main.async { self.update { $0.wakeAddress = mac } }
        case .takenBack:
            Log.info("\(id.prefix(8)) took their computer back")
            controller.returnToLocal(notifyPeer: false, only: id)
            DispatchQueue.main.async { self.stopViewing() }
        case .pointerAbs(let x, let y, let display):
            if controller.isControlled(by: self) { injector.warp(x: x, y: y, display: display) }
        case .confine(let display, let edges):
            if controller.isControlled(by: self) { injector.confine(display: display, edges: edges) }
        case .edgeExit(let edge, let along, let display):
            guard controller.isControlling(self) else { break }
            switch entry.withLock({ $0 }) {
            case .viewer:
                controller.returnToLocal(notifyPeer: true, only: id)
                DispatchQueue.main.async { self.viewer.placeCursorOutside(edge: edge, along: along) }
            case .edge:
                let back = arrangement()?.returnPoint(display: display, along: along)
                controller.returnToLocal(notifyPeer: true, only: id)
                if let back {
                    CGEventSource(stateID: .combinedSessionState)?.localEventsSuppressionInterval = 0
                    CGWarpMouseCursorPosition(back)
                }
            case .hotkey:
                break
            }
        case .displayList(let data):
            let list = Displays.decode(data)
            peerDisplays.withLock { $0 = list }
            DispatchQueue.main.async {
                self.viewer.setDisplays(list)
                if list.contains(where: { $0.bounds != nil }) {
                    self.state.peerDisplays = list
                    self.update { $0.peerDisplays = list }
                }
            }
        case .latency(let micros):
            let ms = Double(micros) / 1000
            let now = Date()
            let publishValue = latency.withLock { l -> Double? in
                l.ema = l.ema == 0 ? ms : l.ema * 0.9 + ms * 0.1
                guard now.timeIntervalSince(l.published) >= 1 else { return nil }
                l.published = now
                return l.ema
            }
            if let value = publishValue {
                DispatchQueue.main.async { self.state.latencyMs = value }
            }
        case .connected(let name, _):
            DispatchQueue.main.async {
                self.state.connected = true
                self.state.peerName = name
                self.state.stalled = false
                self.update { $0.name = name }
                self.clipboard.connected = true
                self.controller.linksChanged()
                self.updateHoverRect()
                self.controller.updateEdges()
                self.core.sendDisplayList(Displays.encode(Displays.current()))
                if let mac = Wake.macAddress() { self.core.sendWakeAddress(mac) }
                if self.state.viewingPeer {
                    self.viewer.setStatus("Waiting for the screen…")
                    self.core.requestVideo(self.videoParams())
                }
            }
        case .path(let direct, _):
            DispatchQueue.main.async { self.state.direct = direct }
        case .stalled:
            let how = controller.isControlling(self) ? entry.withLock { $0 } : nil
            controller.returnToLocal(notifyPeer: false, only: id)
            resumeAfterStall.withLock { $0 = how }
            controller.releaseControl(by: self)
            DispatchQueue.main.async { self.state.stalled = true }
        case .recovered:
            if let how = resumeAfterStall.withLock({ r in defer { r = nil }; return r }) {
                resumeControl(how)
            }
            DispatchQueue.main.async { self.state.stalled = false }
        case .disconnected:
            resumeAfterStall.withLock { $0 = nil }
            controller.returnToLocal(notifyPeer: false, only: id)
            controller.releaseControl(by: self)
            latency.withLock { $0.ema = 0 }
            peerDisplays.withLock { $0 = [] }
            DispatchQueue.main.async {
                self.state.connected = false
                self.state.direct = nil
                self.state.latencyMs = nil
                self.state.stalled = false
                self.clipboard.connected = false
                self.controller.linksChanged()
                self.controller.updateEdges()
                self.updateHoverRect()
                self.screenHost.stop()
                self.audio.stop()
                self.viewer.resetCursor() // the peer may come back without sending it
                if self.state.viewingPeer { self.viewer.setStatus("Disconnected, reconnecting…") }
            }
        }
    }

    /// Main thread: show who uses this Mac, if anyone.
    func updateIndicator() {
        indicator.update(name: name, controlling: controller.state.mode == .controlledBy(id),
                         viewing: state.sharingScreen)
    }
}

/// Freezes and hides the cursor while input goes to the peer.
enum Cursor {
    private static var hidden = false

    static func detach() {
        CGAssociateMouseAndMouseCursorPosition(0)
        DispatchQueue.main.async {
            guard !hidden else { return }
            hidden = true
            allowBackgroundCursorChanges()
            CGDisplayHideCursor(CGMainDisplayID())
        }
    }

    /// Detached and hidden again, if it is meant to be: macOS undoes both on some changes,
    /// such as switching desktops.
    static func reassert() {
        CGAssociateMouseAndMouseCursorPosition(0)
        DispatchQueue.main.async {
            guard hidden else { return }
            allowBackgroundCursorChanges()
            CGDisplayShowCursor(CGMainDisplayID())
            CGDisplayHideCursor(CGMainDisplayID())
        }
    }

    static func attach() {
        CGAssociateMouseAndMouseCursorPosition(1)
        DispatchQueue.main.async {
            guard hidden else { return }
            hidden = false
            CGDisplayShowCursor(CGMainDisplayID())
        }
    }

    /// Without this, a background (menu bar) app can't hide the cursor. Private API, used
    /// the same way by other input-sharing tools.
    private static func allowBackgroundCursorChanges() {
        _ = CGSSetConnectionProperty(_CGSDefaultConnection(), _CGSDefaultConnection(),
                                     "SetsCursorInBackground" as CFString, kCFBooleanTrue)
    }
}

@_silgen_name("_CGSDefaultConnection")
private func _CGSDefaultConnection() -> Int32

@_silgen_name("CGSSetConnectionProperty")
private func CGSSetConnectionProperty(_ cid: Int32, _ targetCID: Int32, _ key: CFString, _ value: CFTypeRef) -> Int32
