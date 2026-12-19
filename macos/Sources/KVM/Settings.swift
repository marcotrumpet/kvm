import AppKit
import ApplicationServices
import CryptoKit
import ServiceManagement

/// A paired computer and how this Mac switches to it. The first one keeps the settings of
/// the single-peer versions (migrated by `Settings.peers`).
struct PeerConfig: Codable, Equatable, Identifiable {
    var id: String
    /// Its name as it last said, for showing it while it isn't connected.
    var name: String?
    /// The shortcut that switches to it (nil: none; control it from its screen viewer).
    var hotkey: Hotkey?
    /// Switch by pushing the pointer past `edgePlacement`.
    var edgeEnabled = false
    var edgePlacement = Edge.right
    /// Where along that side its desktop starts (see `Settings.edgeOffset`; nil: centered).
    var edgeOffset: Double?
    /// Its displays as it last said (JSON display list).
    var displays: Data?
    /// Its MAC address as it last told us, for Wake-on-LAN.
    var wakeAddress: Data?
    /// For unlocking it after a restart over SSH (FileVault): its user name and address.
    var unlockUser: String?
    var unlockHost: String?

    /// The side to move the pointer across, if that's on.
    var edgeSide: Edge? { edgeEnabled ? edgePlacement : nil }

    var peerDisplays: [DisplayInfo] {
        get { displays.map(Displays.decode) ?? [] }
        set { displays = Displays.encode(newValue) }
    }
}

enum Settings {
    private static let defaults = UserDefaults.standard

    /// Paired computers, in the order they were paired. Main thread only.
    static var peers: [PeerConfig] {
        get {
            if let data = defaults.data(forKey: "peers"),
               let peers = try? JSONDecoder().decode([PeerConfig].self, from: data) {
                return peers
            }
            // Single-peer versions: carry their pairing and switching settings over.
            guard let id = peerID else { return [] }
            let migrated = [PeerConfig(id: id, hotkey: hotkey, edgeEnabled: edgeEnabled, edgePlacement: edgePlacement,
                                       edgeOffset: edgeOffset, displays: defaults.data(forKey: "peerDisplays"),
                                       wakeAddress: peerWakeAddress)]
            self.peers = migrated
            return migrated
        }
        set {
            defaults.set(try? JSONEncoder().encode(newValue), forKey: "peers")
            // Kept for a downgrade to a single-peer version: the first computer.
            peerID = newValue.first?.id
            LoginWindowAccess.writePeers(newValue.map(\.id))
        }
    }

    /// Changes the stored settings of one paired computer, if it is still paired.
    static func updatePeer(_ id: String, _ change: (inout PeerConfig) -> Void) {
        var all = peers
        guard let i = all.firstIndex(where: { $0.id == id }) else { return }
        let before = all[i]
        change(&all[i])
        if all[i] != before { peers = all }
    }

    static var peerID: String? {
        get { defaults.string(forKey: "peerID") }
        set { defaults.set(newValue, forKey: "peerID") }
    }

    /// Paired remote controls (iPhone, iPad): id -> name.
    static var remotes: [String: String] {
        get { defaults.dictionary(forKey: "remotes") as? [String: String] ?? [:] }
        set { defaults.set(newValue, forKey: "remotes") }
    }

    static var hotkey: Hotkey {
        get {
            guard defaults.object(forKey: "hotkeyKeyCode") != nil else { return .default }
            return Hotkey(
                keyCode: UInt16(defaults.integer(forKey: "hotkeyKeyCode")),
                modifiers: CGEventFlags(rawValue: UInt64(defaults.integer(forKey: "hotkeyModifiers"))),
                label: defaults.string(forKey: "hotkeyLabel") ?? "?"
            )
        }
        set {
            defaults.set(Int(newValue.keyCode), forKey: "hotkeyKeyCode")
            defaults.set(Int(newValue.modifiers.rawValue), forKey: "hotkeyModifiers")
            defaults.set(newValue.label, forKey: "hotkeyLabel")
        }
    }

    /// Switch by pushing the pointer past the side of this Mac the paired computer is on.
    /// On if a side was picked before there was a switch (0.19.0).
    static var edgeEnabled: Bool {
        get { defaults.object(forKey: "edgeEnabled") as? Bool ?? (defaults.object(forKey: "edgeSide") != nil) }
        set { defaults.set(newValue, forKey: "edgeEnabled") }
    }

    /// The side of this Mac the paired computer is on.
    static var edgePlacement: Edge {
        get { (defaults.object(forKey: "edgeSide") as? Int).flatMap(Edge.init) ?? .right }
        set { defaults.set(newValue.rawValue, forKey: "edgeSide") }
    }

    /// Where along that side its desktop starts, in points from where this Mac's starts
    /// (top or left of both desktops' bounding boxes; nil: centered).
    static var edgeOffset: Double? {
        get { defaults.object(forKey: "edgeOffset") as? Double }
        set { defaults.set(newValue, forKey: "edgeOffset") }
    }

    /// The side to move the pointer across, if that's on.
    static var edgeSide: Edge? { edgeEnabled ? edgePlacement : nil }

    /// The paired computer's displays as it last said (JSON display list), to show where
    /// it is while it isn't connected.
    static var peerDisplays: [DisplayInfo] {
        get { defaults.data(forKey: "peerDisplays").map(Displays.decode) ?? [] }
        set { defaults.set(Displays.encode(newValue), forKey: "peerDisplays") }
    }

    /// Keep AWDL (AirDrop's radio hopping) off while connected.
    static var pauseAwdl: Bool {
        get { defaults.bool(forKey: "pauseAwdl") }
        set { defaults.set(newValue, forKey: "pauseAwdl") }
    }

    /// The first-connection offer to pause AWDL was shown.
    static var awdlPrompted: Bool {
        get { defaults.bool(forKey: "awdlPrompted") }
        set { defaults.set(newValue, forKey: "awdlPrompted") }
    }

    /// Share what's copied with the paired computer. On by default.
    static var shareClipboard: Bool {
        get { defaults.object(forKey: "shareClipboard") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "shareClipboard") }
    }

    /// Files copied on the paired computer, cached until pasted here.
    static var clipboardCacheDirectory: URL {
        FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("com.marcogaletta.kvm/Clipboard", isDirectory: true)
    }

    /// Copied files up to this size are sent to the paired computer straight away, so they
    /// can be pasted there; bigger copies are left to Send Files. 0 turns it off.
    static var clipboardFileLimit: Int64 {
        get { (defaults.object(forKey: "clipboardFileLimit") as? NSNumber)?.int64Value ?? 500 * 1024 * 1024 }
        set { defaults.set(NSNumber(value: newValue), forKey: "clipboardFileLimit") }
    }

    static let clipboardFileLimitChoices: [(label: String, bytes: Int64)] = [
        ("Off", 0), ("100 MB", 100 << 20), ("500 MB", 500 << 20), ("1 GB", 1 << 30), ("5 GB", 5 << 30),
        ("No limit", Int64.max),
    ]

    /// Where files from the paired computer are saved.
    static var downloadDirectory: URL {
        get {
            defaults.string(forKey: "downloadDirectory").map { URL(fileURLWithPath: $0) }
                ?? FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask)[0]
        }
        set {
            defaults.set(newValue.path, forKey: "downloadDirectory")
            Core.setDownloadDirectory(newValue)
        }
    }

    /// Screen viewer quality preset.
    static var viewerQuality: VideoQuality {
        get { defaults.string(forKey: "viewerQuality").flatMap(VideoQuality.init) ?? .auto }
        set { defaults.set(newValue.rawValue, forKey: "viewerQuality") }
    }

    /// Stream the peer's screen at the viewer window's size rather than full size.
    static var viewerMatchesWindow: Bool {
        get { defaults.object(forKey: "viewerMatchesWindow") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "viewerMatchesWindow") }
    }

    /// Re-lay out the peer's main display at the viewer window's size and shape, instead of
    /// only scaling its picture.
    static var viewerResizesHost: Bool {
        get { defaults.bool(forKey: "viewerResizesHost") }
        set { defaults.set(newValue, forKey: "viewerResizesHost") }
    }

    /// How big the peer draws its main display while viewed.
    static var viewerTextSize: TextSize {
        get { TextSize(rawValue: UInt8(clamping: defaults.integer(forKey: "viewerTextSize"))) ?? .standard }
        set { defaults.set(Int(newValue.rawValue), forKey: "viewerTextSize") }
    }

    /// While this Mac's main display is viewed, draw it at 1x rather than HiDPI: a quarter
    /// of the pixels to draw, capture and encode, for a Mac whose graphics can't keep up.
    static var sharesAtStandardResolution: Bool {
        get { defaults.bool(forKey: "sharesAtStandardResolution") }
        set {
            defaults.set(newValue, forKey: "sharesAtStandardResolution")
            NotificationCenter.default.post(name: sharingResolutionChanged, object: nil)
        }
    }
    static let sharingResolutionChanged = Notification.Name("KVMSharingResolutionChanged")

    /// Play the peer's sound while viewing its screen.
    static var viewerAudio: Bool {
        get { defaults.object(forKey: "viewerAudio") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "viewerAudio") }
    }

    /// Lock the paired computer's screen when this one locks, and the other way round.
    /// The login-window helper is installed (see `LoginWindowAccess`).
    static var loginWindowAccess: Bool {
        get { defaults.bool(forKey: "loginWindowAccess") }
        set { defaults.set(newValue, forKey: "loginWindowAccess") }
    }

    static var lockTogether: Bool {
        get { defaults.object(forKey: "lockTogether") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "lockTogether") }
    }

    /// Wake the paired computer (Wake-on-LAN) when switching to it while it is unreachable.
    static var wakePeer: Bool {
        get { defaults.object(forKey: "wakePeer") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "wakePeer") }
    }

    /// The paired computer's MAC address, as it last told us.
    static var peerWakeAddress: Data? {
        get { defaults.data(forKey: "peerWakeAddress") }
        set { defaults.set(newValue, forKey: "peerWakeAddress") }
    }

    /// Show a panel while another device controls or views this Mac. Posts
    /// `controlIndicatorChanged`, so a panel on screen follows right away.
    static var showControlIndicator: Bool {
        get { defaults.object(forKey: "showControlIndicator") as? Bool ?? true }
        set {
            defaults.set(newValue, forKey: "showControlIndicator")
            NotificationCenter.default.post(name: controlIndicatorChanged, object: nil)
        }
    }
    static let controlIndicatorChanged = Notification.Name("KVMControlIndicatorChanged")

    /// Send this Mac's microphone to the peer while controlling it.
    static var sendMicrophone: Bool {
        get { defaults.bool(forKey: "sendMicrophone") }
        set { defaults.set(newValue, forKey: "sendMicrophone") }
    }

    /// The screen viewer's how-to-control tip was shown.
    static var viewerTipShown: Bool {
        get { defaults.bool(forKey: "viewerTipShown") }
        set { defaults.set(newValue, forKey: "viewerTipShown") }
    }

    /// Take control of the peer when the pointer enters its picture in the screen viewer.
    /// The screen viewer only shows the screen: no control from clicking or hovering.
    static var viewerViewOnly: Bool {
        get { defaults.bool(forKey: "viewerViewOnly") }
        set { defaults.set(newValue, forKey: "viewerViewOnly") }
    }

    static var viewerHoverControl: Bool {
        get { defaults.object(forKey: "viewerHoverControl") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "viewerHoverControl") }
    }

    static var launchAtLogin: Bool {
        get { SMAppService.mainApp.status == .enabled }
        set {
            do {
                if newValue { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            } catch {
                NSLog("KVM: launch at login: \(error)")
            }
        }
    }

    static var appSupportDir: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("KVM", isDirectory: true)
    }

    static var logFile: URL {
        let dir = FileManager.default.urls(for: .libraryDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Logs/KVM", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir.appendingPathComponent("kvm.log")
    }
}

enum Permissions {
    /// Needed to post (inject) events and for the event tap to modify input.
    static var accessibility: Bool { AXIsProcessTrusted() }
    /// Needed for the event tap to see keyboard input.
    static var inputMonitoring: Bool { CGPreflightListenEventAccess() }

    /// macOS ties permission grants to the code signature. A build signed differently
    /// (another certificate, or ad-hoc) keeps its old entries in System Settings, switched
    /// on but not applying, and turning them on again does nothing. So when a permission is
    /// missing and the signature changed since we last looked, remove our entries for the
    /// missing permissions, so the next request adds a fresh one. Granted ones stay as
    /// they are; at most once per signature.
    static func resetStaleGrants() {
        guard let bundleID = Bundle.main.bundleIdentifier, let signature = signingIdentity else { return }
        let defaults = UserDefaults.standard
        let key = "permissionsCheckedFor"
        guard defaults.string(forKey: key) != signature else { return }
        defaults.set(signature, forKey: key)
        let missing = [("Accessibility", accessibility), ("ListenEvent", inputMonitoring), ("ScreenCapture", screenRecording)]
            .filter { !$0.1 }.map(\.0)
        for service in missing {
            let tccutil = Process()
            tccutil.executableURL = URL(fileURLWithPath: "/usr/bin/tccutil")
            tccutil.arguments = ["reset", service, bundleID]
            do {
                try tccutil.run()
                tccutil.waitUntilExit()
                Log.info("signature changed: reset \(service) entry (status \(tccutil.terminationStatus))")
            } catch {
                Log.warn("tccutil reset \(service): \(error)")
            }
        }
    }

    /// What macOS matches grants against: the signing certificate, or for an ad-hoc
    /// signature (no certificate) the code itself.
    private static var signingIdentity: String? {
        var code: SecStaticCode?
        var info: CFDictionary?
        guard SecStaticCodeCreateWithPath(Bundle.main.bundleURL as CFURL, [], &code) == errSecSuccess, let code,
              SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
              let info = info as? [String: Any] else { return nil }
        if let leaf = (info[kSecCodeInfoCertificates as String] as? [SecCertificate])?.first {
            let der = SecCertificateCopyData(leaf) as Data
            return SHA256.hash(data: der).map { String(format: "%02x", $0) }.joined()
        }
        return (info[kSecCodeInfoUnique as String] as? Data)?.map { String(format: "%02x", $0) }.joined()
    }

    static func requestAccessibility() {
        let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        _ = AXIsProcessTrustedWithOptions([key: true] as CFDictionary)
        open("Privacy_Accessibility")
    }

    static var screenRecording: Bool { CGPreflightScreenCaptureAccess() }

    static func requestScreenRecording() {
        _ = CGRequestScreenCaptureAccess()
        open("Privacy_ScreenCapture")
    }

    static func requestInputMonitoring() {
        _ = CGRequestListenEventAccess()
        open("Privacy_ListenEvent")
    }

    private static func open(_ pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") {
            NSWorkspace.shared.open(url)
        }
    }
}

extension Edge: Codable {}

extension Hotkey: Codable {
    private enum CodingKeys: String, CodingKey { case keyCode, modifiers, label }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(keyCode: try c.decode(UInt16.self, forKey: .keyCode),
                  modifiers: CGEventFlags(rawValue: try c.decode(UInt64.self, forKey: .modifiers)),
                  label: try c.decode(String.self, forKey: .label))
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(keyCode, forKey: .keyCode)
        try c.encode(modifiers.rawValue, forKey: .modifiers)
        try c.encode(label, forKey: .label)
    }
}
