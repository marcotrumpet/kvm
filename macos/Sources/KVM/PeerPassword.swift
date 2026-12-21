import AppKit
import LocalAuthentication
import Security

/// Typing a paired computer's login password there, at its lock screen or login window,
/// after Touch ID (or Apple Watch, or this Mac's password) here; or a login picked from a
/// password manager, typed without going through the clipboard.
///
/// The password is in this Mac's login keychain, readable by this app only (others get
/// macOS's keychain prompt). Touch ID guards KVM handing it out, not the keychain item:
/// one that the keychain itself locks to Touch ID needs the data protection keychain, which
/// a Developer ID app only gets with a provisioning profile.
enum PeerPassword {
    private static let service = "com.marcogaletta.kvm.peer-password"

    private static func query(_ id: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: id]
    }

    static func exists(for id: String) -> Bool {
        SecItemCopyMatching(query(id) as CFDictionary, nil) == errSecSuccess
    }

    static func delete(for id: String) {
        SecItemDelete(query(id) as CFDictionary)
    }

    private static func save(_ password: String, for id: String) -> Bool {
        delete(for: id)
        var q = query(id)
        q[kSecValueData] = Data(password.utf8)
        q[kSecAttrLabel] = "KVM: password of a paired computer"
        let status = SecItemAdd(q as CFDictionary, nil)
        if status != errSecSuccess { Log.warn("saving a computer's password: \(status)") }
        return status == errSecSuccess
    }

    private static func read(for id: String) -> String? {
        var q = query(id)
        q[kSecReturnData] = true
        var item: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &item) == errSecSuccess, let data = item as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    // MARK: Menu actions (main thread)

    /// Types the saved password and Return there, after Touch ID; asks for it the first time.
    static func type(on link: PeerLink) {
        let name = link.name
        guard exists(for: link.id) else {
            if ask(for: link) { type(on: link) }
            return
        }
        let context = LAContext()
        context.localizedFallbackTitle = "Use Password…"
        context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: "type the password on \(name)") { ok, error in
            DispatchQueue.main.async {
                guard ok else {
                    if let error { Log.info("typing the password on \(link.id.prefix(8)): \(error.localizedDescription)") }
                    return
                }
                guard let password = read(for: link.id) else {
                    NSSound.beep()
                    return
                }
                send(password + "\n", to: link)
            }
        }
    }

    /// Asks for the password to keep. True once saved.
    @discardableResult
    static func ask(for link: PeerLink) -> Bool {
        let name = link.name
        let field = NSSecureTextField(string: "")
        field.contentType = .password
        field.placeholderString = "Password"
        field.widthAnchor.constraint(equalToConstant: 260).isActive = true
        field.frame.size = NSSize(width: 260, height: 24)
        let alert = NSAlert()
        alert.messageText = "Password of \(name)"
        alert.informativeText = """
            KVM keeps it in this Mac's keychain and types it on \(name), followed by Return, \
            after Touch ID: at its lock screen, or its login window after a restart. It is typed \
            where \(name)'s cursor is.
            """
        alert.accessoryView = field
        alert.addButton(withTitle: "Save")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = field
        NSApp.activate(ignoringOtherApps: true)
        guard alert.runModal() == .alertFirstButtonReturn, !field.stringValue.isEmpty else { return false }
        return save(field.stringValue, for: link.id)
    }

    /// A login from the password manager (AutoFill, or pasted in), typed there: the user
    /// name, Tab and the password, or just the password, then Return.
    static func typeFromPasswordManager(on link: PeerLink) {
        let name = link.name
        let user = NSTextField(string: "")
        user.contentType = .username
        user.placeholderString = "User name (optional)"
        let password = NSSecureTextField(string: "")
        password.contentType = .password
        password.placeholderString = "Password"
        for field in [user, password] { field.widthAnchor.constraint(equalToConstant: 260).isActive = true }
        user.nextKeyView = password
        let stack = NSStackView(views: [user, password])
        stack.orientation = .vertical
        stack.spacing = 8
        stack.frame.size = stack.fittingSize
        let alert = NSAlert()
        alert.messageText = "Type on \(name)"
        alert.informativeText = """
            Fill in a login from your password manager (its AutoFill, or paste it in): KVM types \
            it where \(name)'s cursor is, followed by Return. Nothing is kept, and it doesn't go \
            through the clipboard of \(name).
            """
        alert.accessoryView = stack
        alert.addButton(withTitle: "Type Password")
        alert.addButton(withTitle: "Type User Name and Password")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = user
        NSApp.activate(ignoringOtherApps: true)
        let answer = alert.runModal()
        let secret = password.stringValue
        guard answer != .alertThirdButtonReturn, !secret.isEmpty else { return }
        let withUser = answer == .alertSecondButtonReturn && !user.stringValue.isEmpty
        send((withUser ? user.stringValue + "\t" : "") + secret + "\n", to: link)
    }

    /// Takes control of it (typing needs that) and types `text`.
    private static func send(_ text: String, to link: PeerLink) {
        guard link.state.connected else {
            Log.warn("not typing on \(link.id.prefix(8)): not connected")
            NSSound.beep()
            return
        }
        link.controlPeer()
        guard link.isControlled else {
            NSSound.beep()
            return
        }
        link.core.sendText(text)
        Log.info("typed a password on \(link.id.prefix(8))")
    }
}
