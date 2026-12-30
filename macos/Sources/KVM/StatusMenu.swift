import AppKit
import Combine

/// The menu bar icon and its menu.
final class StatusMenu: NSObject, NSMenuDelegate, NSWindowDelegate {
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    private let controller: Controller
    private let remotes: RemoteHost
    private let awdl: Awdl
    private let openSettings: () -> Void
    private var subscriptions = Set<AnyCancellable>()

    init(controller: Controller, remotes: RemoteHost, awdl: Awdl, openSettings: @escaping () -> Void) {
        self.controller = controller
        self.remotes = remotes
        self.awdl = awdl
        self.openSettings = openSettings
        super.init()
        let menu = NSMenu()
        menu.delegate = self
        item.menu = menu
        controller.state.objectWillChange
            .receive(on: RunLoop.main)
            .sink { [weak self] in self?.updateIcon() }
            .store(in: &subscriptions)
        // Files dropped onto the menu bar icon are sent to the peer (the one controlled,
        // else the first connected). The status item's
        // window forwards drag events to its delegate.
        item.button?.window?.registerForDraggedTypes([.fileURL])
        item.button?.window?.delegate = self
        updateIcon()
    }

    private func updateIcon() {
        let s = controller.state
        let active = s.mode != .local || s.links.contains { $0.state.sharingScreen }
        item.button?.image = active ? StatusMenu.activeIcon : StatusMenu.idleIcon
        item.button?.appearsDisabled = !s.links.contains { $0.state.connected && !$0.state.stalled }
    }

    private static let idleIcon = icon(active: false)
    private static let activeIcon = icon(active: true)

    /// The app icon's two screens as a menu bar template; `active` (controlling, controlled
    /// or sharing the screen) fills the front one.
    private static func icon(active: Bool) -> NSImage {
        let image = NSImage(size: NSSize(width: 18, height: 18), flipped: false) { _ in
            let line: CGFloat = 1.5
            let front = NSRect(x: 6, y: 5, width: 11, height: 7.5)
            let back = NSRect(x: 1, y: 8, width: 11, height: 8)
            let frontPath = NSBezierPath(roundedRect: front, xRadius: 1.5, yRadius: 1.5)
            // The back screen stops short of the front one, as in the app icon.
            NSGraphicsContext.saveGraphicsState()
            let clip = NSBezierPath(rect: NSRect(x: 0, y: 0, width: 18, height: 18))
            clip.append(NSBezierPath(roundedRect: front.insetBy(dx: -line, dy: -line), xRadius: 2.5, yRadius: 2.5))
            clip.windingRule = .evenOdd
            clip.addClip()
            let backPath = NSBezierPath(roundedRect: back, xRadius: 1.5, yRadius: 1.5)
            backPath.lineWidth = line
            NSColor.black.withAlphaComponent(0.6).setStroke()
            backPath.stroke()
            NSGraphicsContext.restoreGraphicsState()

            NSColor.black.set()
            frontPath.lineWidth = line
            frontPath.stroke()
            if active { frontPath.fill() }
            let stand = NSBezierPath()
            stand.lineWidth = line
            stand.lineCapStyle = .round
            stand.move(to: NSPoint(x: front.midX, y: front.minY))
            stand.line(to: NSPoint(x: front.midX, y: 2.5))
            stand.move(to: NSPoint(x: front.midX - 2.5, y: 2.5))
            stand.line(to: NSPoint(x: front.midX + 2.5, y: 2.5))
            stand.stroke()
            return true
        }
        image.isTemplate = true
        image.accessibilityDescription = "KVM"
        return image
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let s = controller.state

        if s.links.isEmpty {
            menu.addItem(withTitle: "Not paired", action: nil, keyEquivalent: "").isEnabled = false
        }
        if awdl.requested, Awdl.isUp == false {
            menu.addItem(withTitle: "AirDrop paused to reduce lag", action: nil, keyEquivalent: "").isEnabled = false
        }
        if let until = awdl.allowedUntil {
            let time = until.formatted(date: .omitted, time: .shortened)
            menu.addItem(withTitle: "AirDrop allowed until \(time)", action: nil, keyEquivalent: "").isEnabled = false
            let pause = NSMenuItem(title: "Pause AirDrop Now", action: #selector(pauseAirDrop), keyEquivalent: "")
            pause.target = self
            menu.addItem(pause)
        } else if Settings.pauseAwdl {
            // Also while nothing is connected: the pause then waits its turn.
            let allow = NSMenuItem(title: "Allow AirDrop for 10 Minutes", action: #selector(allowAirDrop), keyEquivalent: "")
            allow.target = self
            menu.addItem(allow)
        }
        if !Permissions.accessibility || !Permissions.inputMonitoring || !s.tapRunning {
            let missing = [
                Permissions.accessibility ? nil : "Accessibility",
                Permissions.inputMonitoring ? nil : "Input Monitoring",
            ].compactMap { $0 }
            let title = missing.isEmpty
                ? "⚠︎ Input capture not running: reopen KVM"
                : "⚠︎ Missing permission: \(missing.joined(separator: ", "))"
            let item = NSMenuItem(title: title, action: #selector(showSettings), keyEquivalent: "")
            item.target = self
            menu.addItem(item)
        }
        if case .controlling = s.mode {
            let back = NSMenuItem(title: "Return to this Mac", action: #selector(returnHere), keyEquivalent: "")
            back.target = self
            menu.addItem(back)
        }

        for link in s.links {
            menu.addItem(.separator())
            addItems(for: link, to: menu)
        }
        addRemoteItems(to: menu)
        menu.addItem(.separator())

        let updates = Updates.shared
        let update = NSMenuItem(title: updates.available.map { "Install Update (KVM \($0))…" } ?? "Check for Updates…",
                                action: updates.canCheck || updates.available != nil ? #selector(checkForUpdates) : nil,
                                keyEquivalent: "")
        update.target = self
        menu.addItem(update)
        let settings = NSMenuItem(title: "Settings…", action: #selector(showSettings), keyEquivalent: ",")
        settings.target = self
        menu.addItem(settings)
        menu.addItem(withTitle: "Quit KVM", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
    }

    /// One paired computer: its status and what can be done with it.
    private func addItems(for link: PeerLink, to menu: NSMenu) {
        let s = link.state
        let peer = link.name
        let mode = controller.state.mode

        let status: String
        if !s.connected {
            status = "\(peer): connecting…"
        } else if s.stalled {
            status = "\(peer): connection stalled"
        } else {
            var parts = ["Connected to \(peer)"]
            if let direct = s.direct { parts.append(direct ? "direct" : "relayed") }
            if let ms = s.latencyMs { parts.append(String(format: "%.0f ms", ms)) }
            status = parts.joined(separator: " · ")
        }
        menu.addItem(withTitle: status, action: nil, keyEquivalent: "").isEnabled = false

        let hotkey = link.state.config.hotkey.map { "   \($0.display)" } ?? ""
        let toggle: NSMenuItem
        switch mode {
        case .controlling(link.id):
            toggle = NSMenuItem(title: "Return to this Mac\(hotkey)", action: #selector(toggleControl(_:)), keyEquivalent: "")
            toggle.state = .on
        case .controlledBy(link.id):
            toggle = NSMenuItem(title: "Controlled by \(peer)", action: nil, keyEquivalent: "")
            toggle.isEnabled = false
        case .controlledBy:
            toggle = NSMenuItem(title: "Control \(peer)\(hotkey)", action: nil, keyEquivalent: "")
            toggle.isEnabled = false
        case .local, .controlling:
            toggle = NSMenuItem(title: "Control \(peer)\(hotkey)", action: #selector(toggleControl(_:)), keyEquivalent: "")
            toggle.isEnabled = s.connected && !s.stalled
        }
        toggle.target = self
        toggle.representedObject = link.id
        menu.addItem(toggle)

        let view = s.viewingPeer
            ? NSMenuItem(title: "Close \(peer)'s Screen", action: #selector(toggleViewing(_:)), keyEquivalent: "")
            : NSMenuItem(title: "View \(peer)'s Screen", action: #selector(toggleViewing(_:)), keyEquivalent: "")
        view.target = self
        view.representedObject = link.id
        view.isEnabled = s.connected || s.viewingPeer
        menu.addItem(view)
        menu.addItem(passwordItem(for: link, peer: peer, enabled: s.connected && !s.stalled && mode.canControl(link.id)))
        addSendFiles(link.files, to: peer, enabled: s.connected, in: menu)
        if !s.connected {
            let unlock = NSMenuItem(title: "Unlock \(peer) After Restart…", action: #selector(unlockAfterRestart(_:)), keyEquivalent: "")
            unlock.target = self
            unlock.representedObject = link.id
            menu.addItem(unlock)
        }
        addFileItems(link.files, of: peer, to: menu)
        if s.sharingScreen {
            let sharing = NSMenuItem(title: "Stop Sharing This Screen with \(peer)", action: #selector(stopSharing(_:)), keyEquivalent: "")
            sharing.target = self
            sharing.representedObject = link.id
            menu.addItem(sharing)
        }
    }

    /// The connected iPhone or iPad, and what files went or came.
    private func addRemoteItems(to menu: NSMenu) {
        let files = remotes.files
        let connected = remotes.state.connectedID != nil
        guard connected || !files.recent.isEmpty || files.problem != nil else { return }
        menu.addItem(.separator())
        let name = connected ? remotes.name : "iPhone or iPad"
        if connected {
            menu.addItem(withTitle: "Connected to \(name)", action: nil, keyEquivalent: "").isEnabled = false
            addSendFiles(files, to: name, enabled: true, in: menu)
        }
        addFileItems(files, of: name, to: menu)
    }

    /// What a "Send Files" item stands for.
    private final class FileTarget {
        let files: FileTransfers
        let name: String

        init(files: FileTransfers, name: String) {
            self.files = files
            self.name = name
        }
    }

    private func addSendFiles(_ files: FileTransfers, to name: String, enabled: Bool, in menu: NSMenu) {
        let item = NSMenuItem(title: "Send Files to \(name)…", action: #selector(chooseFiles(_:)), keyEquivalent: "")
        item.target = self
        item.representedObject = FileTarget(files: files, name: name)
        item.isEnabled = enabled
        menu.addItem(item)
    }

    /// Transfers in progress, the last problem and the last files received.
    private func addFileItems(_ files: FileTransfers, of peer: String, to menu: NSMenu) {
        for p in files.sending.values {
            menu.addItem(withTitle: "Sending \(p.name)… \(p.percent)%", action: nil, keyEquivalent: "").isEnabled = false
        }
        for p in files.receiving.values {
            menu.addItem(withTitle: "Receiving \(p.name)… \(p.percent)%", action: nil, keyEquivalent: "").isEnabled = false
        }
        if let problem = files.problem {
            let item = NSMenuItem(title: "⚠︎ \(problem)", action: #selector(clearFileProblem(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = files
            menu.addItem(item)
        }
        if !files.recent.isEmpty {
            let reveal = NSMenuItem(title: "Show Files from \(peer)", action: #selector(revealReceived(_:)), keyEquivalent: "")
            reveal.target = self
            reveal.representedObject = files
            menu.addItem(reveal)
        }
    }

    private func link(of item: NSMenuItem) -> PeerLink? {
        (item.representedObject as? String).flatMap(controller.link)
    }

    /// Where dropped files go: the computer being controlled, else the first connected one,
    /// else the connected iPhone or iPad.
    private var dropTarget: FileTransfers? {
        if case .controlling(let id) = controller.state.mode, let link = controller.link(id) { return link.files }
        if let link = controller.state.links.first(where: { $0.state.connected }) { return link.files }
        return remotes.state.connectedID != nil ? remotes.files : nil
    }

    @objc private func checkForUpdates() {
        Updates.shared.checkNow()
    }

    @objc private func chooseFiles(_ item: NSMenuItem) {
        guard let target = item.representedObject as? FileTarget else { return }
        target.files.chooseAndSend(to: target.name)
    }

    @objc private func revealReceived(_ item: NSMenuItem) {
        (item.representedObject as? FileTransfers)?.revealRecent()
    }

    @objc private func clearFileProblem(_ item: NSMenuItem) {
        (item.representedObject as? FileTransfers)?.clearProblem()
    }

    func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        dropTarget != nil ? .copy : []
    }

    func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        guard let urls = sender.draggingPasteboard.readObjects(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL], !urls.isEmpty else { return false }
        guard let target = dropTarget else { return false }
        target.send(urls)
        return true
    }

    /// Typing a password there: the saved one after Touch ID, or one from the password manager.
    private func passwordItem(for link: PeerLink, peer: String, enabled: Bool) -> NSMenuItem {
        let saved = PeerPassword.exists(for: link.id)
        let item = NSMenuItem(title: "Type Password on \(peer)", action: nil, keyEquivalent: "")
        let sub = NSMenu()
        func add(_ title: String, _ action: Selector, enabled: Bool = true) {
            let i = NSMenuItem(title: title, action: action, keyEquivalent: "")
            i.target = self
            i.representedObject = link.id
            i.isEnabled = enabled
            sub.addItem(i)
        }
        add(saved ? "Type Saved Password" : "Set Up Password…", #selector(typePassword(_:)), enabled: enabled)
        add("Type from Password Manager…", #selector(typeFromPasswordManager(_:)), enabled: enabled)
        if saved {
            sub.addItem(.separator())
            add("Change Password…", #selector(changePassword(_:)))
            add("Forget Password", #selector(forgetPassword(_:)))
        }
        item.submenu = sub
        return item
    }

    @objc private func typePassword(_ item: NSMenuItem) {
        guard let link = link(of: item) else { return }
        PeerPassword.type(on: link)
    }

    @objc private func typeFromPasswordManager(_ item: NSMenuItem) {
        guard let link = link(of: item) else { return }
        PeerPassword.typeFromPasswordManager(on: link)
    }

    @objc private func changePassword(_ item: NSMenuItem) {
        guard let link = link(of: item) else { return }
        PeerPassword.ask(for: link)
    }

    @objc private func forgetPassword(_ item: NSMenuItem) {
        guard let id = item.representedObject as? String else { return }
        PeerPassword.delete(for: id)
    }

    @objc private func unlockAfterRestart(_ sender: NSMenuItem) {
        guard let id = sender.representedObject as? String, let link = controller.link(id) else { return }
        RemoteUnlock.start(for: link)
    }

    @objc private func toggleViewing(_ item: NSMenuItem) {
        guard let link = link(of: item) else { return }
        if link.state.viewingPeer { link.stopViewing() } else { link.viewPeerScreen() }
    }

    @objc private func stopSharing(_ item: NSMenuItem) {
        link(of: item)?.screenHost.stop()
    }

    @objc private func toggleControl(_ item: NSMenuItem) {
        guard let id = item.representedObject as? String else { return }
        controller.toggle(peer: id)
    }

    @objc private func returnHere() {
        controller.returnToLocal(notifyPeer: true)
    }

    @objc private func allowAirDrop() {
        awdl.allow(for: 10 * 60)
    }

    @objc private func pauseAirDrop() {
        awdl.pauseAgain()
    }

    @objc private func showSettings() {
        openSettings()
    }
}
