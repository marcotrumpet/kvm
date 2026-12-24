import AppKit
import Network
import os
import SystemConfiguration

/// Control of this Mac at the login window (after a restart or logging out), before KVM
/// itself runs. A copy of this app, owned by root, is installed as a pre-login launchd
/// agent: macOS starts it while the login window shows and stops it once someone logs in.
/// It connects as this Mac (the same identity, read from the user's KVM folder) to the same
/// paired computers, so they can see the login window and type the password. The paired
/// computers need nothing new.
enum LoginWindowAccess {
    static let label = "com.marcogaletta.kvm.loginwindow"
    /// Root-owned: the app copy and the agent's own state (its copy of the identity).
    static let installDir = "/Library/Application Support/KVM/LoginWindow"
    static let plistPath = "/Library/LaunchAgents/\(label).plist"
    private static var appCopy: String { installDir + "/KVM.app" }
    private static var executable: String { appCopy + "/Contents/MacOS/KVM" }
    /// The command-line switch that runs the app as the agent.
    static let argument = "--login-window"
    /// In the user's KVM folder: the paired computers' ids, one per line, for the agent.
    static let peersFileName = "login-window-peers"

    static var isInstalled: Bool {
        FileManager.default.fileExists(atPath: plistPath) && FileManager.default.fileExists(atPath: executable)
    }

    /// Installed from this same build (an update changes the code).
    static var isCurrent: Bool {
        guard isInstalled, let own = Bundle.main.executablePath,
              let installed = Admin.codeHash(executable) else { return false }
        return Admin.codeHash(own) == installed
    }

    /// Keeps the agent's list of paired computers current. Any thread.
    static func writePeers(_ ids: [String]) {
        let dir = Settings.appSupportDir
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try? ids.map { $0 + "\n" }.joined().write(to: dir.appendingPathComponent(peersFileName),
                                                  atomically: true, encoding: .utf8)
    }

    /// What the installed copy must be signed as: this app, and with a Developer ID build,
    /// this app's team.
    private static var requirement: String {
        var requirement = "identifier \"com.marcogaletta.kvm\""
        if let team = Admin.ownTeam {
            requirement = "anchor apple generic and certificate leaf[subject.OU] = \"\(team)\" and " + requirement
        }
        return requirement
    }

    /// Installs (or updates) the agent: asks for the admin password, with `runAsRoot`. On the
    /// main thread unless `runAsRoot` can run elsewhere.
    static func install(runAsRoot: (String) throws -> Void = { try Admin.run($0) }) throws {
        let bundle = Bundle.main.bundlePath
        writePeers(Settings.peers.map(\.id))
        let plist: [String: Any] = [
            "Label": label,
            "LimitLoadToSessionType": "LoginWindow",
            "ProgramArguments": [executable, argument, Settings.appSupportDir.path],
            "RunAtLoad": true,
            // Restarted after a crash; not after quitting because someone logged in.
            "KeepAlive": ["SuccessfulExit": false],
            "ProcessType": "Interactive",
        ]
        let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        guard let xml = String(data: data, encoding: .utf8) else {
            throw CoreError(description: "couldn't write the helper's settings")
        }
        // As with the AWDL helper: what root runs is first copied where only root can
        // change it, then checked there.
        try runAsRoot([
            "/bin/mkdir -p \(Admin.quote(installDir))",
            "/usr/sbin/chown root:wheel \(Admin.quote(installDir))",
            // Readable by everyone: the app, as the user, checks the installed copy (isCurrent).
            // The agent's state in here, with the identity, has its own root-only folder.
            "/bin/chmod 755 \(Admin.quote(installDir))",
            "/bin/rm -rf \(Admin.quote(appCopy))",
            "/usr/bin/ditto \(Admin.quote(bundle)) \(Admin.quote(appCopy))",
            "/usr/sbin/chown -R root:wheel \(Admin.quote(appCopy))",
            "(/usr/bin/codesign --verify --deep --strict -R \(Admin.quote("=" + requirement)) \(Admin.quote(appCopy)) || "
                + "{ /bin/rm -rf \(Admin.quote(appCopy)); exit 1; })",
            "/bin/mkdir -p /Library/LaunchAgents",
            "/usr/bin/printf '%s' \(Admin.quote(xml)) > \(Admin.quote(plistPath))",
            "/usr/sbin/chown root:wheel \(Admin.quote(plistPath))",
            "/bin/chmod 644 \(Admin.quote(plistPath))",
        ].joined(separator: " && "))
        Settings.loginWindowAccess = true
        Log.info("login window helper installed")
    }

    static func uninstall() throws {
        cancelRefresh() // or answering its prompt later would install the agent again
        try Admin.run("/bin/rm -rf \(Admin.quote(plistPath)) \(Admin.quote(installDir))")
        Settings.loginWindowAccess = false
        Log.info("login window helper removed")
    }

    /// The password prompt of a refresh, while it is up. Main thread.
    private static var refreshPrompt: Admin.Prompt?

    /// At launch: an update brought new code, so the installed copy is refreshed (asks for
    /// the password again). Returns right away: the password may have to be typed from a
    /// paired computer, so KVM must be connected and working meanwhile. Main thread.
    static func refreshIfStale() {
        writePeers(Settings.peers.map(\.id))
        guard refreshPrompt == nil, Settings.loginWindowAccess, !isCurrent else { return }
        let prompt = Admin.Prompt("KVM was updated and needs to update its login window helper.")
        refreshPrompt = prompt
        Log.info("login window helper is out of date, asking for the admin password")
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                try install(runAsRoot: prompt.run)
            } catch {
                Log.warn("updating the login window helper: \(error)")
            }
            DispatchQueue.main.async {
                if refreshPrompt === prompt { refreshPrompt = nil }
            }
        }
    }

    /// Takes down the password prompt of a refresh, if it is up. Main thread.
    static func cancelRefresh() {
        refreshPrompt?.cancel()
        refreshPrompt = nil
    }
}

/// The agent itself: runs as root at the login window, instead of the app. Lets a paired
/// computer control this Mac and see its screen, and nothing else (no clipboard, files,
/// sound). Quits as soon as someone logs in, when KVM itself takes over.
final class LoginWindowHost {
    private let userDir: URL
    private let stateDir: URL
    /// Testing as a normal user (KVM_LOGIN_WINDOW_TEST_STATE=<dir>): state there, and no
    /// waiting for the login window.
    private let testing: Bool
    private var node: Core?
    private var links: [Link] = []
    private let injector = Injector()
    /// The peer controlling this Mac, if one is.
    private let controller = OSAllocatedUnfairLock<String?>(initialState: nil)
    private var timer: Timer?

    private final class Link {
        let id: String
        let core: Core
        let screen: ScreenHost
        init(id: String, core: Core) {
            self.id = id
            self.core = core
            screen = ScreenHost(core: core)
        }
    }

    init(userDir: URL) {
        self.userDir = userDir
        let test = ProcessInfo.processInfo.environment["KVM_LOGIN_WINDOW_TEST_STATE"]
        testing = test != nil
        stateDir = URL(fileURLWithPath: test ?? LoginWindowAccess.installDir + "/state", isDirectory: true)
    }

    /// Main thread. Waits while a KVM app runs (another user's session behind the login
    /// window holds the same identity), then connects.
    func run() {
        ScreenHost.grabsDisplay = true
        injector.onEdgeExit = { [unowned self] edge, along, display in
            guard let id = controller.withLock({ $0 }), let link = links.first(where: { $0.id == id }) else { return }
            link.core.edgeExit(edge: edge, along: along, display: display)
        }
        check()
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in self?.check() }
    }

    private func check() {
        if testing {
            if node == nil { start() }
            return
        }
        if LoginWindowHost.someoneLoggedIn || (node != nil && LoginWindowHost.appRunning) {
            NSLog("KVM login window: a user session started, quitting")
            for link in links { link.screen.stop() }
            injector.end()
            exit(0)
        }
        if node == nil, !LoginWindowHost.appRunning { start() }
    }

    private func start() {
        do {
            try prepareState()
        } catch {
            NSLog("KVM login window: \(error)")
            exit(1)
        }
        let peers = (try? String(contentsOf: userDir.appendingPathComponent(LoginWindowAccess.peersFileName),
                                 encoding: .utf8))?
            .split(whereSeparator: \.isNewline).map(String.init).filter(Controller.isValidID) ?? []
        guard !peers.isEmpty else {
            NSLog("KVM login window: no paired computers")
            exit(0)
        }
        let logs = testing ? stateDir : URL(fileURLWithPath: "/Library/Logs/KVM", isDirectory: true)
        try? FileManager.default.createDirectory(at: logs, withIntermediateDirectories: true)
        let name = (Host.current().localizedName ?? "Mac") + " (login window)"
        let node: Core
        do {
            node = try Core(stateDir: stateDir, logFile: logs.appendingPathComponent("login-window.log"), name: name)
        } catch {
            NSLog("KVM login window: starting: \(error)")
            exit(1)
        }
        Core.setDownloadDirectory(stateDir.appendingPathComponent("received"))
        self.node = node
        Log.info("login window: connecting to \(peers.count) paired computer(s) as \(node.id.prefix(8))")
        for id in peers where id != node.id {
            let link = Link(id: id, core: Core(secondaryOf: node))
            link.core.onEvent = { [unowned self, unowned link] in handle($0, from: link) }
            links.append(link)
            _ = link.core.setPeer(id)
        }
    }

    /// Our own copy of the user's identity, so the paired computers know us.
    private func prepareState() throws {
        let fm = FileManager.default
        try fm.createDirectory(at: stateDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let source = userDir.appendingPathComponent("identity.key")
        let target = stateDir.appendingPathComponent("identity.key")
        guard let attributes = try? fm.attributesOfItem(atPath: source.path),
              attributes[.type] as? FileAttributeType == .typeRegular,
              (attributes[.size] as? Int ?? 0) <= 4096,
              let key = try? Data(contentsOf: source) else {
            // Logged out with no readable identity: keep the last copy, if any.
            guard fm.fileExists(atPath: target.path) else { throw CoreError(description: "no identity in \(userDir.path)") }
            return
        }
        if (try? Data(contentsOf: target)) != key {
            fm.createFile(atPath: target.path, contents: key, attributes: [.posixPermissions: 0o600])
        }
    }

    private func handle(_ event: CoreEvent, from link: Link) {
        let controlled = controller.withLock { $0 } == link.id
        switch event {
        case .connected:
            Log.info("login window: \(link.id.prefix(8)) connected")
            DispatchQueue.main.async { link.core.sendDisplayList(Displays.encode(Displays.current())) }
        case .entered:
            let previous = controller.withLock { c -> String? in defer { c = link.id }; return c }
            if let previous, previous != link.id, let old = links.first(where: { $0.id == previous }) {
                _ = old.core.takeBack()
            }
            Log.info("login window: \(link.id.prefix(8)) took control")
            injector.begin()
            Wake.display()
        case .left, .stalled, .disconnected:
            let was = controller.withLock { c -> Bool in
                guard c == link.id else { return false }
                c = nil
                return true
            }
            if was { injector.end() }
            if case .disconnected = event { DispatchQueue.main.async { link.screen.stop() } }
        case .move(let dx, let dy): if controlled { injector.move(dx: dx, dy: dy) }
        case .scroll(let dx, let dy): if controlled { injector.scroll(dx: dx, dy: dy) }
        case .key(let hid, let down): if controlled { injector.key(hid: hid, down: down) }
        case .button(let b, let down): if controlled { injector.button(b, down: down) }
        case .wheel(let dx, let dy): if controlled { injector.wheel(dx: dx, dy: dy) }
        case .consumer(let usage, let down): if controlled { injector.consumer(usage: usage, down: down) }
        case .text(let text): if controlled { injector.type(text) }
        case .pen(let p): if controlled { injector.pen(p) }
        case .pointerAbs(let x, let y, let display): if controlled { injector.warp(x: x, y: y, display: display) }
        case .confine(let display, let edges): if controlled { injector.confine(display: display, edges: edges) }
        case .videoRequested(var params):
            Log.info("login window: \(link.id.prefix(8)) asked to view the screen")
            // Just the screen as it is: no virtual display, no sound.
            params.fitHost = .off
            params.textSize = .standard
            params.audio = false
            DispatchQueue.main.async {
                Wake.display()
                link.screen.start(params)
                link.core.sendDisplayList(Displays.encode(Displays.current()))
            }
        case .videoStopped:
            DispatchQueue.main.async { link.screen.stop() }
        case .keyframeRequested:
            link.screen.requestKeyframe()
        case .videoBitrate(let kbps):
            link.screen.setBitrate(kbps)
        default:
            break
        }
    }

    /// A user is logged in at the console (not just the login window showing).
    private static var someoneLoggedIn: Bool {
        guard let user = SCDynamicStoreCopyConsoleUser(nil, nil, nil) as String? else { return false }
        return !user.isEmpty && user != "loginwindow"
    }

    /// KVM runs in a user session (with this Mac's identity).
    private static var appRunning: Bool {
        let own = getpid()
        var pids = [pid_t](repeating: 0, count: 4096)
        let count = Int(proc_listallpids(&pids, Int32(pids.count * MemoryLayout<pid_t>.size)))
        var path = [CChar](repeating: 0, count: 4096)
        for pid in pids.prefix(max(count, 0)) where pid > 0 && pid != own {
            guard proc_pidpath(pid, &path, UInt32(path.count)) > 0 else { continue }
            let p = String(cString: path)
            if p.hasSuffix(".app/Contents/MacOS/KVM"), !p.hasPrefix(LoginWindowAccess.installDir) { return true }
        }
        return false
    }
}

/// Unlocking a paired Mac's FileVault disk after a restart, from here: macOS 26 and later
/// accept the password over SSH before anyone logs in (Remote Login on). KVM opens Terminal
/// with the command, so the password is typed into ssh, never into KVM. The Mac then starts
/// up to its login window, where its login window helper connects.
enum RemoteUnlock {
    /// Asks for (or confirms) its user name and address, checks it answers, then opens
    /// Terminal. Main thread.
    static func start(for link: PeerLink) {
        let config = link.state.config
        let name = displayName(link.name)
        let guess = guessHost(name)
        // Saved values go through `normalize` too: versions before 0.24.3 saved them as typed.
        let saved = normalize(user: config.unlockUser ?? NSUserName(), host: config.unlockHost ?? guess)
        let userField = NSTextField(string: saved.user)
        let hostField = NSTextField(string: saved.host)
        userField.placeholderString = "marco"
        hostField.placeholderString = "mac.local or 192.168.1.20"
        // A width constraint, not a frame: the grid lays its cells out with Auto Layout, and an
        // editable field has no width of its own there (it collapsed to nothing).
        for field in [userField, hostField] { field.widthAnchor.constraint(equalToConstant: 260).isActive = true }
        userField.nextKeyView = hostField
        var rows: [[NSView]] = [
            [NSTextField(labelWithString: "User name:"), userField],
            [NSTextField(labelWithString: "Address:"), hostField],
        ]
        // An IP address changes when the router hands out another; its name doesn't.
        let suggestion = Suggestion(host: guess, field: hostField)
        if !guess.isEmpty, saved.host.caseInsensitiveCompare(guess) != .orderedSame {
            let button = NSButton(title: "Use its name: \(guess)", target: suggestion, action: #selector(Suggestion.use(_:)))
            button.bezelStyle = .inline
            button.controlSize = .small
            rows.append([NSGridCell.emptyContentView, button])
        }
        let grid = NSGridView(views: rows)
        grid.rowSpacing = 8
        grid.column(at: 1).xPlacement = .leading
        grid.frame.size = grid.fittingSize

        let alert = NSAlert()
        alert.messageText = "Unlock \(name) after a restart"
        alert.informativeText = """
            KVM opens Terminal and connects to \(name) with SSH. Type its password there: \
            that unlocks its disk (FileVault), and it starts up to the login window, where \
            KVM connects so you can log in.

            \(name) needs Remote Login turned on (System Settings › General › Sharing). Only \
            on the same network or a VPN; over Wi-Fi it needs macOS 26.5 or later.
            """
        alert.accessoryView = grid
        alert.addButton(withTitle: "Unlock")
        alert.addButton(withTitle: "Cancel")
        // The user name is usually right once saved; the first time, start from the top.
        alert.window.initialFirstResponder = config.unlockUser == nil ? userField : hostField
        NSApp.activate(ignoringOtherApps: true)
        let answer = withExtendedLifetime(suggestion) { alert.runModal() }
        guard answer == .alertFirstButtonReturn else { return }

        let typed = normalize(user: userField.stringValue.trimmingCharacters(in: .whitespaces),
                              host: hostField.stringValue.trimmingCharacters(in: .whitespaces))
        let (user, host) = typed
        guard isSafe(user, extra: "._-"), isSafe(host, extra: ".:-_%"), !host.hasPrefix("-"), !user.hasPrefix("-"),
              !looksLikeAddress(user) else {
            let error = NSAlert()
            error.messageText = "That user name or address isn't valid"
            error.informativeText = "Use the short user name (as in /Users/name) and a name like mac.local or an IP address."
            error.runModal()
            return
        }
        link.update {
            $0.unlockUser = user
            $0.unlockHost = host
        }
        connect(link, name: name, user: user, host: host)
    }

    /// Opens Terminal if the Mac answers on the SSH port; says so if it doesn't, rather than
    /// leaving ssh to wait in silence for a password prompt that never comes. Main thread.
    private static func connect(_ link: PeerLink, name: String, user: String, host: String, note: String = "") {
        reachable(host) { yes in
            if yes {
                openTerminal(name: name, user: user, host: host)
                return
            }
            Log.info("unlock: \(host) doesn't answer on the SSH port")
            let mac = link.state.config.wakeAddress
            let alert = NSAlert()
            alert.messageText = "Can't reach \(name) at \(host)"
            alert.informativeText = note + """
                It doesn't answer on the network. It may be off or asleep, have another address \
                now, or have Remote Login turned off. A Mac waiting for its password after a \
                restart is on Wi-Fi only with macOS 26.5 or later: before that it needs Ethernet.
                """
            alert.addButton(withTitle: "Try Again")
            alert.addButton(withTitle: "Change Address…")
            if mac != nil { alert.addButton(withTitle: "Wake") }
            alert.addButton(withTitle: "Cancel")
            NSApp.activate(ignoringOtherApps: true)
            switch alert.runModal() {
            case .alertFirstButtonReturn:
                connect(link, name: name, user: user, host: host)
            case .alertSecondButtonReturn:
                start(for: link)
            case .alertThirdButtonReturn where mac != nil:
                let sent = mac.map(Core.wake(mac:)) ?? false
                connect(link, name: name, user: user, host: host,
                        note: sent ? "Asked it to wake, and it still doesn't answer. Give it a few seconds, then try again.\n\n"
                                   : "Couldn't send the wake signal.\n\n")
            default:
                break
            }
        }
    }

    /// Whether something accepts connections on the SSH port there, within a few seconds
    /// (longer after a wake signal isn't needed: Try Again is one click). Calls back on main.
    private static func reachable(_ host: String, _ done: @escaping (Bool) -> Void) {
        let queue = DispatchQueue(label: "kvm.unlock.probe")
        let connection = NWConnection(host: NWEndpoint.Host(host), port: 22, using: .tcp)
        var finished = false
        let finish: (Bool) -> Void = { yes in
            guard !finished else { return }
            finished = true
            connection.cancel()
            DispatchQueue.main.async { done(yes) }
        }
        connection.stateUpdateHandler = { state in
            switch state {
            case .ready: finish(true)
            case .failed: finish(false)
            default: break  // .waiting: it may still answer before the deadline
            }
        }
        connection.start(queue: queue)
        queue.asyncAfter(deadline: .now() + 4) { finish(false) }
    }

    private static func openTerminal(name: String, user: String, host: String) {
        let quotedName = Admin.quote(name)
        let script = """
            #!/bin/sh
            clear
            echo "Unlocking "\(quotedName)": type its password when asked."
            echo "Connecting to \(host)…"
            echo
            /usr/bin/ssh -o ConnectTimeout=10 \(user)@\(host)
            echo
            echo "If it unlocked, "\(quotedName)" is starting up. In a minute KVM connects at its login window."
            echo "If it never asked for the password, it couldn't be reached at \(host):"
            echo "check the address, and that Remote Login is on."
            """
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("KVM Unlock.command")
        do {
            try script.write(to: url, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: url.path)
        } catch {
            Log.warn("writing the unlock command: \(error)")
            NSSound.beep()
            return
        }
        let terminal = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Terminal")
        if let terminal {
            NSWorkspace.shared.open([url], withApplicationAt: terminal, configuration: NSWorkspace.OpenConfiguration())
        } else {
            NSWorkspace.shared.open(url)
        }
        Log.info("opened Terminal to unlock \(host) over SSH")
    }

    /// Puts what was typed where it belongs: "user@address" in one field is split, and an
    /// address in the user name field with a plain name as the address is swapped back.
    static func normalize(user: String, host: String) -> (user: String, host: String) {
        var user = user, host = host
        for field in [host, user] {
            guard let at = field.lastIndex(of: "@") else { continue }
            user = String(field[..<at])
            host = String(field[field.index(after: at)...])
            break
        }
        if looksLikeAddress(user), !host.isEmpty, !looksLikeAddress(host) { swap(&user, &host) }
        return (user, host)
    }

    /// An IP address or a Bonjour name: never a user name.
    private static func looksLikeAddress(_ s: String) -> Bool {
        var buffer = in6_addr()
        return inet_pton(AF_INET, s, &buffer) == 1 || inet_pton(AF_INET6, s, &buffer) == 1
            || s.lowercased().hasSuffix(".local")
    }

    /// The "Use its name" button under the address field.
    private final class Suggestion: NSObject {
        let host: String
        let field: NSTextField
        init(host: String, field: NSTextField) {
            self.host = host
            self.field = field
        }

        @objc func use(_ sender: NSButton) {
            field.stringValue = host
            sender.isHidden = true
        }
    }

    /// The name without the login window helper's note.
    private static func displayName(_ name: String) -> String {
        name.replacingOccurrences(of: " (login window)", with: "")
    }

    /// "Marco's MacBook Pro" -> "Marcos-MacBook-Pro.local", as macOS makes its local host name.
    private static func guessHost(_ name: String) -> String {
        let cleaned = name.replacingOccurrences(of: "’", with: "").replacingOccurrences(of: "'", with: "")
        let parts = cleaned.split(whereSeparator: { !($0.isASCII && ($0.isLetter || $0.isNumber)) })
        return parts.isEmpty ? "" : parts.joined(separator: "-") + ".local"
    }

    private static func isSafe(_ s: String, extra: String) -> Bool {
        !s.isEmpty && s.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || extra.contains($0)) }
    }
}
