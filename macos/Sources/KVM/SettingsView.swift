import AppKit
import Combine
import SwiftUI

struct SettingsView: View {
    let myID: String
    let controller: Controller
    @ObservedObject var state: AppState
    @ObservedObject var pairing: Pairing
    @ObservedObject var remotes: RemoteState
    /// Returns false if the helper install was cancelled or failed.
    let setPauseAwdl: (Bool) -> Bool
    /// Returns an error message on failure.
    let uninstallAwdlHelper: () -> String?
    let setSendMicrophone: (Bool) -> Void

    @State private var peerID = ""
    @State private var peerError: String?
    @State private var localDisplays = Displays.current()
    @State private var launchAtLogin = Settings.launchAtLogin
    @State private var lockTogether = Settings.lockTogether
    @State private var wakePeer = Settings.wakePeer
    @State private var showControlIndicator = Settings.showControlIndicator
    @State private var autoUpdate = Updates.shared.automaticallyChecks
    @State private var sendMicrophone = Settings.sendMicrophone
    @State private var microphoneInstalled = Microphone.isInstalled
    @State private var microphoneCurrent = Microphone.isCurrent
    @State private var microphoneError: String?
    @State private var shareClipboard = Settings.shareClipboard
    @State private var standardResolution = Settings.sharesAtStandardResolution
    @State private var clipboardFileLimit = Settings.clipboardFileLimit
    @State private var downloadDirectory = Settings.downloadDirectory
    @State private var pauseAwdl = Settings.pauseAwdl
    @State private var awdlInstalled = Awdl.isInstalled
    @State private var awdlUp = Awdl.isUp
    @State private var awdlError: String?
    @State private var loginWindowAccess = Settings.loginWindowAccess && LoginWindowAccess.isInstalled
    @State private var loginWindowError: String?
    @State private var accessibility = Permissions.accessibility
    @State private var inputMonitoring = Permissions.inputMonitoring
    @State private var screenRecording = Permissions.screenRecording
    private let refresh = Timer.publish(every: 1, on: .main, in: .common).autoconnect()

    private func changeMicrophoneDriver(install: Bool) {
        do {
            try install ? Microphone.install() : Microphone.uninstall()
            microphoneError = nil
        } catch {
            microphoneError = "\(error)"
        }
        microphoneInstalled = Microphone.isInstalled
        microphoneCurrent = Microphone.isCurrent
    }

    var body: some View {
        Form {
            Section {
                if state.links.isEmpty {
                    Text("Not paired. Pick the other computer below.").foregroundStyle(.secondary)
                }
                ForEach(state.links, id: \.id) { link in
                    LabeledContent(link.name) {
                        HStack {
                            Text(connectionText(link.state)).foregroundStyle(.secondary)
                            Button("Unpair") { pairing.unpair(link.id) }
                        }
                    }
                }
                if let message = pairing.message {
                    Text(message).foregroundStyle(.secondary)
                }
            } header: {
                Text("Paired computers")
            } footer: {
                Text("Pair with as many computers as you like. Switch to each with its own shortcut, by moving the pointer to its side, or by clicking in its screen viewer.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section {
                if pairing.nearby.isEmpty {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Looking for computers running KVM on this network…")
                            .foregroundStyle(.secondary)
                    }
                }
                ForEach(pairing.nearby) { machine in
                    LabeledContent(machine.name) {
                        if pairing.isPaired(machine.id) {
                            Label("Paired", systemImage: "checkmark.circle.fill").foregroundStyle(.green)
                        } else if let outgoing = pairing.outgoing, outgoing.id == machine.id {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text(outgoing.code.map { "Accept on \(machine.name) · code \(Pairing.spaced($0))" } ?? "Asking \(machine.name)…")
                                    .foregroundStyle(.secondary)
                            }
                        } else {
                            Button("Pair") { pairing.requestPairing(with: machine) }
                                .disabled(pairing.outgoing != nil)
                        }
                    }
                }
            } header: {
                Text("On this network")
            } footer: {
                Text("While this window is open, nearby computers can see this Mac. Open KVM Settings on the other computer too; it asks you to confirm.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section {
                DisclosureGroup("Pair over the internet (by ID)") {
                    LabeledContent("This Mac's ID") {
                        HStack {
                            Text(myID)
                                .font(.system(.caption, design: .monospaced))
                                .textSelection(.enabled)
                                .lineLimit(2)
                            Button("Copy") {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(myID, forType: .string)
                            }
                        }
                    }
                    TextField("Other computer's ID", text: $peerID, prompt: Text("Paste the other computer's ID"))
                        .font(.system(.body, design: .monospaced))
                    HStack {
                        Text("Enter each computer's ID on the other one.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("Pair") {
                            let id = peerID.trimmingCharacters(in: .whitespacesAndNewlines)
                            if pairing.adopt(id) {
                                peerError = nil
                                peerID = ""
                            } else {
                                peerError = "That doesn't look like a valid ID."
                            }
                        }
                        .disabled(peerID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                  || pairing.isPaired(peerID.trimmingCharacters(in: .whitespacesAndNewlines)))
                    }
                    if let peerError {
                        Text(peerError).foregroundStyle(.red)
                    }
                }
            }

            Section {
                HStack(alignment: .top, spacing: 16) {
                    if let qr = QRCode.image(pairing.pairingLink(myID: myID)) {
                        Image(nsImage: qr)
                            .interpolation(.none)
                            .resizable()
                            .frame(width: 132, height: 132)
                            .accessibilityLabel("Pairing code for KVM on iPhone or iPad")
                    }
                    Text("Scan this with the Camera or the KVM app on your iPhone or iPad to control this Mac from it. It's added next to the computers paired above, not instead of them.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                ForEach(remotes.paired.sorted(by: { $0.value.localizedStandardCompare($1.value) == .orderedAscending }), id: \.key) { id, name in
                    LabeledContent(name) {
                        HStack {
                            if remotes.connectedID == id {
                                Text("Connected").foregroundStyle(.secondary)
                            }
                            Button("Remove") { pairing.remotes.remove(id: id) }
                        }
                    }
                }
            } header: {
                Text("iPhone and iPad")
            }

            ForEach(state.links, id: \.id) { link in
                PeerSwitchingSection(controller: controller, link: link, peer: link.state, localDisplays: localDisplays)
            }

            Section("Switching") {
                Toggle("Wake the other computer", isOn: $wakePeer)
                    .onChange(of: wakePeer) { Settings.wakePeer = $0 }
                Text("If it's asleep when you switch to it, send it a Wake-on-LAN packet (same network only; it needs \"Wake for network access\" turned on).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Toggle("Lock the screens together", isOn: $lockTogether)
                    .onChange(of: lockTogether) { Settings.lockTogether = $0 }
                Text("Locking any of the computers locks the others too. Unlock each with its own password.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section("After a Restart") {
                Toggle("Control this Mac at the login window", isOn: $loginWindowAccess)
                    .onChange(of: loginWindowAccess) { on in
                        guard on != (Settings.loginWindowAccess && LoginWindowAccess.isInstalled) else { return }
                        do {
                            if on { try LoginWindowAccess.install() } else { try LoginWindowAccess.uninstall() }
                            loginWindowError = nil
                        } catch {
                            loginWindowError = on ? "The helper wasn't installed." : "The helper wasn't removed."
                            loginWindowAccess = !on
                        }
                    }
                Text("After a restart or logging out, the paired computers can see this Mac's login window and type your password, before KVM itself opens. Installing the helper needs your admin password.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text("With FileVault on, a restart first asks for the password to unlock the disk, before any app runs. To unlock that from another computer, turn on Remote Login here; the other computer then uses Unlock After Restart in its KVM menu (same network, or a VPN).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button("Open Sharing Settings…") {
                    NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.Sharing-Settings.extension")!)
                }
                if let loginWindowError {
                    Text(loginWindowError).foregroundStyle(.red)
                }
            }

            if awdlUp != nil || awdlInstalled {
                Section("Wi-Fi") {
                    Toggle("Pause AirDrop while connected", isOn: $pauseAwdl)
                        .onChange(of: pauseAwdl) { on in
                            guard on != Settings.pauseAwdl else { return }
                            if setPauseAwdl(on) {
                                awdlError = nil
                            } else {
                                awdlError = "The helper wasn't installed."
                                pauseAwdl = false
                            }
                            awdlInstalled = Awdl.isInstalled
                        }
                    Text("AirDrop's Wi-Fi radio hopping (AWDL) causes lag spikes. While the computers are connected, KVM keeps it off\(awdlUp == false ? " (paused now)" : ""). AirDrop, Sidecar and Universal Control don't work during that time; to use them for a moment, choose Allow AirDrop for 10 Minutes in KVM's menu. Installing the helper needs your admin password once.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let awdlError {
                        Text(awdlError).foregroundStyle(.red)
                    }
                    if awdlInstalled {
                        Button("Remove Helper") {
                            awdlError = uninstallAwdlHelper()
                            awdlInstalled = Awdl.isInstalled
                            pauseAwdl = Settings.pauseAwdl
                        }
                    }
                }
            }

            Section("Sharing") {
                Toggle("Share clipboard", isOn: $shareClipboard)
                    .onChange(of: shareClipboard) { Settings.shareClipboard = $0 }
                Text("Copy on one computer, paste on the other: text, rich text and images. Passwords copied from password managers are never shared.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Picker("Copied files", selection: $clipboardFileLimit) {
                    ForEach(Settings.clipboardFileLimitChoices, id: \.bytes) { choice in
                        Text(choice.bytes == 0 || choice.bytes == .max ? choice.label : "Up to \(choice.label)")
                            .tag(choice.bytes)
                    }
                }
                .disabled(!shareClipboard)
                .onChange(of: clipboardFileLimit) { Settings.clipboardFileLimit = $0 }
                Text("Files you copy in Finder on this Mac are sent to the other computer right away, so they can be pasted there. Bigger copies are left to Send Files.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                LabeledContent("Save received files to") {
                    HStack {
                        Text(downloadDirectory.lastPathComponent)
                        Button("Change…") {
                            let panel = NSOpenPanel()
                            panel.canChooseFiles = false
                            panel.canChooseDirectories = true
                            panel.canCreateDirectories = true
                            panel.directoryURL = downloadDirectory
                            if panel.runModal() == .OK, let url = panel.url {
                                Settings.downloadDirectory = url
                                downloadDirectory = url
                            }
                        }
                    }
                }
                Text("To send files, drop them on the KVM menu bar icon or the screen viewer, or use Send Files in the menu.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section("This Mac's Screen") {
                Toggle("Draw at standard resolution while viewed", isOn: $standardResolution)
                    .onChange(of: standardResolution) { Settings.sharesAtStandardResolution = $0 }
                Text("For a Mac whose graphics can't keep up: while another computer, iPhone or iPad views this Mac, its main display is drawn at a quarter of the pixels instead of Retina sharpness. Everything stays the same size; the picture is smoother and less sharp.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section("Microphone") {
                Toggle("Send this Mac's microphone while controlling the other computer", isOn: $sendMicrophone)
                    .onChange(of: sendMicrophone) { setSendMicrophone($0) }
                LabeledContent("KVM Microphone on this Mac") {
                    if microphoneInstalled {
                        HStack {
                            Text(microphoneCurrent ? "Installed" : "Installed, update available").foregroundStyle(.secondary)
                            if !microphoneCurrent { Button("Update") { changeMicrophoneDriver(install: true) } }
                            Button("Remove") { changeMicrophoneDriver(install: false) }
                        }
                    } else {
                        Button("Install…") { changeMicrophoneDriver(install: true) }
                    }
                }
                Text("While a computer, iPhone or iPad controls this Mac and sends its microphone, call apps here can use it: choose \"KVM Microphone\" as their microphone. Installing needs your admin password, and sound stops for a moment while Core Audio restarts.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let microphoneError {
                    Text(microphoneError).foregroundStyle(.red)
                }
            }

            Section("General") {
                Toggle("Open at login", isOn: $launchAtLogin)
                    .onChange(of: launchAtLogin) { Settings.launchAtLogin = $0 }
                Toggle("Show when this Mac is in use from elsewhere", isOn: $showControlIndicator)
                    .onChange(of: showControlIndicator) { Settings.showControlIndicator = $0 }
                Text("A panel at the top right while another computer or a phone controls or views this Mac, with a button to take it back.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Toggle("Check for updates automatically", isOn: $autoUpdate)
                    .onChange(of: autoUpdate) { Updates.shared.automaticallyChecks = $0 }
                HStack {
                    Text("Version \(Updates.shared.version)").foregroundStyle(.secondary)
                    Spacer()
                    Button("Check Now") { Updates.shared.checkNow() }
                        .disabled(!Updates.shared.canCheck)
                }
            }

            Section("Permissions") {
                permissionRow("Accessibility", granted: accessibility, request: Permissions.requestAccessibility)
                permissionRow("Input Monitoring", granted: inputMonitoring, request: Permissions.requestInputMonitoring)
                permissionRow("Screen Recording (to share this screen)", granted: screenRecording, request: Permissions.requestScreenRecording)
                if !(accessibility && inputMonitoring) {
                    Text("KVM needs both to capture and replay the mouse and keyboard. If you just granted them and nothing changes, quit and reopen KVM.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .frame(minWidth: 460, idealWidth: 580, minHeight: 360, idealHeight: 720)
        .onReceive(refresh) { _ in
            accessibility = Permissions.accessibility
            inputMonitoring = Permissions.inputMonitoring
            screenRecording = Permissions.screenRecording
            awdlUp = Awdl.isUp
            let displays = Displays.current()
            if displays != localDisplays { localDisplays = displays }
        }
    }

    private func connectionText(_ state: PeerState) -> String {
        guard state.connected else { return "Connecting…" }
        var parts = ["Connected"]
        if let direct = state.direct { parts.append(direct ? "direct" : "relayed") }
        if let ms = state.latencyMs { parts.append(String(format: "%.0f ms", ms)) }
        return parts.joined(separator: " · ")
    }

    private func permissionRow(_ title: String, granted: Bool, request: @escaping () -> Void) -> some View {
        LabeledContent(title) {
            if granted {
                Label("Granted", systemImage: "checkmark.circle.fill").foregroundStyle(.green)
            } else {
                Button("Grant…", action: request)
            }
        }
    }
}

/// Settings > one paired computer: its shortcut and where it is next to this Mac.
private struct PeerSwitchingSection: View {
    let controller: Controller
    let link: PeerLink
    @ObservedObject var peer: PeerState
    let localDisplays: [DisplayInfo]

    @State private var recording = false
    @State private var monitor: Any?

    private var edgeEnabled: Binding<Bool> {
        Binding(get: { peer.config.edgeEnabled }, set: { on in link.update { $0.edgeEnabled = on } })
    }

    private var edgePlacement: Binding<Edge> {
        Binding(get: { peer.config.edgePlacement }, set: { side in link.update { $0.edgePlacement = side } })
    }

    private var edgeOffset: Binding<Double?> {
        Binding(get: { peer.config.edgeOffset }, set: { offset in link.update { $0.edgeOffset = offset } })
    }

    var body: some View {
        Section("Switching to \(link.name)") {
            LabeledContent("Shortcut") {
                HStack {
                    Button(recording ? "Press a shortcut…" : peer.config.hotkey?.display ?? "None") {
                        recording ? stopRecording() : startRecording()
                    }
                    if peer.config.hotkey != nil, !recording {
                        Button("Clear") { controller.setHotkey(nil, for: link.id) }
                    }
                }
            }
            Text(peer.config.hotkey == nil
                 ? "No shortcut: control \(link.name) by clicking in its screen viewer (View \(link.name)'s Screen in the menu), or give it one. Use at least one of ⌃ ⌥ ⌘."
                 : "Press it on this Mac to control \(link.name), and again to come back. Another computer's shortcut switches straight to that one. Use at least one of ⌃ ⌥ ⌘.")
                .font(.caption)
                .foregroundStyle(.secondary)
            Toggle("Switch by moving the pointer to its screen", isOn: edgeEnabled)
            ArrangementView(local: localDisplays, peer: peer.peerDisplays, peerName: link.name,
                            side: edgePlacement, offset: edgeOffset, enabled: peer.config.edgeEnabled)
            if peer.config.edgeEnabled, let other = controller.edgeOwner(of: peer.config.edgePlacement, except: link.id),
               other.state.config.edgeEnabled {
                Text("\(other.name) is on that side too: move one of them to another side.")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            Text(peer.peerDisplays.isEmpty
                 ? "Drag its screen to where it is next to this Mac. Its displays show here once it has connected with this version."
                 : "Drag its displays to where they are next to this Mac. Push the pointer past that edge to control it, and back to return. Hold ⌃, ⌥, ⇧ or ⌘ to stay at the edge. Arrange this Mac on \(link.name) too.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .onDisappear(perform: stopRecording)
    }

    private func startRecording() {
        recording = true
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            if event.keyCode == 0x35 { // escape
                stopRecording()
                return nil
            }
            let flags = CGEventFlags(rawValue: UInt64(event.modifierFlags.rawValue))
                .intersection(Hotkey.relevantFlags)
            guard !flags.intersection([.maskCommand, .maskControl, .maskAlternate]).isEmpty else {
                NSSound.beep()
                return nil
            }
            let label = event.charactersIgnoringModifiers?.uppercased() ?? "?"
            controller.setHotkey(Hotkey(keyCode: event.keyCode, modifiers: flags, label: label.isEmpty ? "?" : label),
                                 for: link.id)
            stopRecording()
            return nil
        }
    }

    private func stopRecording() {
        recording = false
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
    }
}
