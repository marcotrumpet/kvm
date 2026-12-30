import AppKit
import Combine
import os

/// Pauses AWDL (AirDrop's Wi-Fi channel hopping, the source of 80-100 ms lag spikes) while
/// the computers are connected, through a root helper daemon installed once with an admin
/// password. The app only asks by writing its PID to a request file; the helper restores
/// AWDL as soon as the file is gone or the app is no longer running.
final class Awdl {
    static let label = "com.marcogaletta.kvm.awdl-helper"
    private static let helperPath = "/Library/PrivilegedHelperTools/\(label)"
    private static let plistPath = "/Library/LaunchDaemons/\(label).plist"
    private static var requestFile: URL { Settings.appSupportDir.appendingPathComponent("awdl-request") }
    /// Brief disconnects shouldn't flap AWDL on and off.
    private static let restoreDelay: TimeInterval = 5

    private var subscription: AnyCancellable?
    private var pendingRestore: DispatchWorkItem?
    /// An update of the helper waiting for the admin password. Main thread.
    private var refreshPrompt: Admin.Prompt?
    private(set) var requested = false
    private var connected = false
    /// AirDrop is allowed until then although the computers are connected. Main thread.
    private(set) var allowedUntil: Date?
    private var pendingPause: DispatchWorkItem?

    /// Follows the connection state. Main thread only.
    func follow(_ state: AppState) {
        subscription = state.$connected.removeDuplicates().sink { [weak self] connected in
            self?.connectionChanged(connected)
        }
    }

    static var isInstalled: Bool {
        FileManager.default.fileExists(atPath: plistPath) && FileManager.default.fileExists(atPath: helperPath)
    }

    /// launchd has the helper's service: its files alone do nothing until the next restart.
    private static var isLoaded: Bool {
        let launchctl = Process()
        launchctl.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        launchctl.arguments = ["print", "system/\(label)"]
        launchctl.standardOutput = FileHandle.nullDevice
        launchctl.standardError = FileHandle.nullDevice
        guard (try? launchctl.run()) != nil else { return true } // can't tell
        launchctl.waitUntilExit()
        return launchctl.terminationStatus == 0
    }

    /// Installed and running the same code as the helper bundled with this build. Compares
    /// code hashes rather than bytes: re-signing changes the bytes but not the code.
    static var isCurrent: Bool {
        guard isInstalled, let bundled = bundledHelper,
              let installedHash = Admin.codeHash(helperPath) else { return false }
        return Admin.codeHash(bundled) == installedHash && isLoaded
    }


    /// nil when this Mac has no awdl0 interface.
    static var isUp: Bool? {
        var list: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&list) == 0 else { return nil }
        defer { freeifaddrs(list) }
        var found = false
        var entry = list
        while let e = entry {
            if String(cString: e.pointee.ifa_name) == "awdl0" {
                found = true
                if Int32(e.pointee.ifa_flags) & IFF_UP != 0 { return true }
            }
            entry = e.pointee.ifa_next
        }
        return found ? false : nil
    }

    /// Turns the setting on (installing or updating the helper) or off. Returns false if
    /// the install was cancelled or failed.
    func setEnabled(_ enabled: Bool, connected: Bool) -> Bool {
        if enabled, !Awdl.isCurrent {
            do {
                try Awdl.install()
            } catch {
                Log.warn("installing AWDL helper: \(error)")
                return false
            }
        }
        endAllowance()
        Settings.pauseAwdl = enabled
        setRequested(enabled && connected)
        return true
    }

    /// Lets AirDrop work for a while, then pauses it again if the computers are connected by
    /// then. Main thread.
    func allow(for duration: TimeInterval) {
        endAllowance()
        allowedUntil = Date().addingTimeInterval(duration)
        setRequested(false)
        Log.info("AirDrop allowed for \(Int(duration / 60)) minutes")
        let pause = DispatchWorkItem { [weak self] in self?.pauseAgain() }
        pendingPause = pause
        // Wall time: the minutes also pass while this Mac sleeps.
        DispatchQueue.main.asyncAfter(wallDeadline: .now() + duration, execute: pause)
    }

    /// Ends the time given by `allow`. Main thread.
    func pauseAgain() {
        endAllowance()
        if Settings.pauseAwdl, connected { setRequested(true) }
    }

    private func endAllowance() {
        pendingPause?.cancel()
        pendingPause = nil
        allowedUntil = nil
    }

    func uninstall() throws {
        endAllowance()
        setRequested(false)
        Settings.pauseAwdl = false
        try Admin.run("""
            (/bin/launchctl bootout system/\(Awdl.label) 2>/dev/null || true) && \
            /bin/rm -f \(Admin.quote(Awdl.helperPath)) \(Admin.quote(Awdl.plistPath))
            """)
    }

    /// Withdraws the request immediately, e.g. when quitting.
    func stop() {
        refreshPrompt?.cancel()
        refreshPrompt = nil
        endAllowance()
        setRequested(false)
    }

    private func connectionChanged(_ connected: Bool) {
        self.connected = connected
        pendingRestore?.cancel()
        pendingRestore = nil
        if connected {
            if Settings.pauseAwdl {
                // A newer build may bundle a newer helper; updating it asks for the password,
                // off the main thread: the prompt is on this Mac's screen, which whoever
                // connected may not see (an iPad waiting for the picture), and nothing else
                // may wait for it meanwhile. The installed helper serves until then.
                if !Awdl.isCurrent { refreshInBackground() }
                if allowedUntil == nil { setRequested(true) }
            } else if !Settings.awdlPrompted, Awdl.isUp == true {
                Settings.awdlPrompted = true
                offerToPause()
            }
        } else if requested {
            let restore = DispatchWorkItem { [weak self] in self?.setRequested(false) }
            pendingRestore = restore
            DispatchQueue.main.asyncAfter(deadline: .now() + Awdl.restoreDelay, execute: restore)
        }
    }

    /// Main thread.
    private func refreshInBackground() {
        guard refreshPrompt == nil else { return }
        let prompt = Admin.Prompt(Awdl.isInstalled ? "KVM was updated and needs to update its Wi-Fi helper."
                                                   : "KVM needs to install its Wi-Fi helper.")
        refreshPrompt = prompt
        Log.info("AWDL helper is out of date, asking for the admin password")
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            var failed = false
            do {
                try Awdl.install(runAsRoot: prompt.run)
            } catch {
                failed = true
                Log.warn("updating the AWDL helper: \(error)")
            }
            DispatchQueue.main.async {
                guard let self, self.refreshPrompt === prompt else { return }
                self.refreshPrompt = nil
                // No helper at all: nothing pauses AWDL, so the setting is off.
                if failed, !Awdl.isInstalled {
                    Settings.pauseAwdl = false
                    self.setRequested(false)
                }
            }
        }
    }

    private func offerToPause() {
        let alert = NSAlert()
        alert.messageText = "Reduce Wi-Fi lag?"
        alert.informativeText = """
            AirDrop's Wi-Fi radio hopping causes noticeable mouse lag. KVM can pause it while \
            the computers are connected and turn it back on when they disconnect.

            While paused, AirDrop, Sidecar and Universal Control don't work. You can change \
            this in Settings. KVM needs your admin password once to install a small helper.
            """
        alert.addButton(withTitle: "Pause While Connected")
        alert.addButton(withTitle: "Not Now")
        NSApp.activate(ignoringOtherApps: true)
        if alert.runModal() == .alertFirstButtonReturn {
            _ = setEnabled(true, connected: true)
        }
    }

    private func setRequested(_ on: Bool) {
        requested = on
        if on {
            try? FileManager.default.createDirectory(at: Settings.appSupportDir, withIntermediateDirectories: true)
            try? "\(ProcessInfo.processInfo.processIdentifier)\n".write(to: Awdl.requestFile, atomically: true, encoding: .utf8)
        } else {
            try? FileManager.default.removeItem(at: Awdl.requestFile)
        }
    }

    /// What the installed helper must be signed as: its identifier, and with a Developer ID
    /// build, this app's team. (Local and ad-hoc builds have no team to check against.)
    private static var helperRequirement: String {
        var requirement = "identifier \"\(label)\""
        if let team = Admin.ownTeam {
            requirement = "anchor apple generic and certificate leaf[subject.OU] = \"\(team)\" and " + requirement
        }
        return requirement
    }

    private static var bundledHelper: String? {
        Bundle.main.url(forResource: "kvm-awdl-helper", withExtension: nil)?.path
    }

    /// `bootout` returns before the old service is gone, and until then `bootstrap` fails with
    /// an "Input/output error": keep trying for a while (longer on a busy Mac).
    static func bootstrap(_ domain: String, _ plist: String) -> String {
        let command = "/bin/launchctl bootstrap \(domain) \(Admin.quote(plist))"
        return "{ n=0; until \(command) 2>/dev/null; do n=$((n+1)); [ $n -lt 20 ] || { \(command); exit; }; /bin/sleep 1; done; }"
    }

    /// `runAsRoot`: `Admin.run` (main thread, blocks it) or an `Admin.Prompt`'s (any other).
    private static func install(runAsRoot: (String) throws -> Void = { try Admin.run($0) }) throws {
        guard let bundled = bundledHelper else {
            throw CoreError(description: "helper missing from the app bundle")
        }
        let plist: [String: Any] = [
            "Label": label,
            "ProgramArguments": [helperPath, requestFile.path],
            "RunAtLoad": true,
            "KeepAlive": true,
            "StandardErrorPath": "/Library/Logs/\(label).log",
        ]
        let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        guard let xml = String(data: data, encoding: .utf8) else {
            throw CoreError(description: "couldn't write the helper's settings")
        }

        // Everything root runs or reads is first put where only root can change it, then
        // checked there: files in the app bundle or a temporary folder could be swapped
        // by anything running as this user while the password is typed. Copied first,
        // the helper must then carry its own identifier and this app's team.
        try runAsRoot([
            "/bin/mkdir -p /Library/PrivilegedHelperTools",
            "(/bin/launchctl bootout system/\(label) 2>/dev/null || true)",
            "/bin/rm -f \(Admin.quote(helperPath))",
            "/bin/cp \(Admin.quote(bundled)) \(Admin.quote(helperPath))",
            "/usr/sbin/chown root:wheel \(Admin.quote(helperPath))",
            "/bin/chmod 755 \(Admin.quote(helperPath))",
            "(/usr/bin/codesign --verify --strict -R \(Admin.quote("=" + helperRequirement)) \(Admin.quote(helperPath)) || "
                + "{ /bin/rm -f \(Admin.quote(helperPath)); exit 1; })",
            "/usr/bin/printf '%s' \(Admin.quote(xml)) > \(Admin.quote(plistPath))",
            "/usr/sbin/chown root:wheel \(Admin.quote(plistPath))",
            "/bin/chmod 644 \(Admin.quote(plistPath))",
            bootstrap("system", plistPath),
        ].joined(separator: " && "))
        Log.info("AWDL helper installed")
    }
}

/// Root operations behind the standard macOS admin password prompt, and code identity.
enum Admin {
    /// Runs a shell command as root after the standard macOS admin password prompt. Main
    /// thread (NSAppleScript), which it blocks while the prompt is up.
    static func run(_ command: String) throws {
        var error: NSDictionary?
        NSAppleScript(source: "do shell script \(literal(command)) with administrator privileges")?
            .executeAndReturnError(&error)
        if let error {
            throw CoreError(description: error[NSAppleScript.errorMessage] as? String ?? "\(error)")
        }
    }

    /// Like `run`, for any thread but the main one, and can be cancelled: the prompt belongs
    /// to a separate osascript process.
    final class Prompt {
        private let message: String
        private let process = Process()
        private let state = OSAllocatedUnfairLock(initialState: (started: false, cancelled: false))

        init(_ message: String) { self.message = message }

        /// Once only. Blocks until the command is done, or the prompt was dismissed.
        func run(_ command: String) throws {
            let errors = Pipe()
            process.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            process.arguments = ["-e", "do shell script \(literal(command)) with prompt \(literal(message)) "
                + "with administrator privileges"]
            process.standardInput = FileHandle.nullDevice
            process.standardOutput = FileHandle.nullDevice
            process.standardError = errors
            try state.withLockUnchecked {
                if $0.cancelled { throw CoreError(description: "cancelled") }
                try process.run()
                $0.started = true
            }
            let output = errors.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            guard process.terminationReason == .exit, process.terminationStatus == 0 else {
                let text = String(decoding: output, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                throw CoreError(description: text.isEmpty ? "cancelled" : text)
            }
        }

        /// Any thread.
        func cancel() {
            state.withLockUnchecked {
                $0.cancelled = true
                if $0.started, process.isRunning { process.terminate() }
            }
        }
    }

    /// An AppleScript string.
    private static func literal(_ s: String) -> String {
        "\"" + s.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"") + "\""
    }

    static func quote(_ s: String) -> String {
        "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// The team that signed this app (Developer ID), nil for local and ad-hoc builds.
    static var ownTeam: String? {
        var code: SecCode?
        guard SecCodeCopySelf([], &code) == errSecSuccess, let code else { return nil }
        var staticCode: SecStaticCode?
        guard SecCodeCopyStaticCode(code, [], &staticCode) == errSecSuccess, let staticCode else { return nil }
        var info: CFDictionary?
        guard SecCodeCopySigningInformation(staticCode, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
              let dict = info as? [String: Any] else { return nil }
        return dict[kSecCodeInfoTeamIdentifier as String] as? String
    }

    /// A code signature's unique hash: the same code re-signed keeps it.
    static func codeHash(_ path: String) -> Data? {
        var code: SecStaticCode?
        guard SecStaticCodeCreateWithPath(URL(fileURLWithPath: path) as CFURL, [], &code) == errSecSuccess,
              let code else { return nil }
        var info: CFDictionary?
        guard SecCodeCopySigningInformation(code, [], &info) == errSecSuccess,
              let dict = info as? [String: Any] else { return nil }
        return dict[kSecCodeInfoUnique as String] as? Data
    }
}
