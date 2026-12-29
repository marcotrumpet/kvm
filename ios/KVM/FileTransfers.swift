import Combine
import PhotosUI
import UIKit
import UniformTypeIdentifiers

/// Files sent to the computer and received from it. What arrives is kept in the app's
/// Documents folder, which the Files app shows as "KVM". Main thread only.
final class FileTransfers: ObservableObject {
    struct Progress {
        var name: String
        var done: Int64 = 0
        var total: Int64 = 0
    }

    enum Notice {
        case sent(String)
        case received([URL])
        case failed(String)
    }

    @Published private(set) var sending: [UInt64: Progress] = [:]
    @Published private(set) var receiving: [UInt64: Progress] = [:]
    let notices = PassthroughSubject<Notice, Never>()

    static let folder = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]

    private let core: Core
    /// Copies made for sending, by transfer, removed when it ends.
    private var copies: [UInt64: URL] = [:]
    /// Per incoming transfer: entries received so far and the top-level items they belong to.
    private var arrived: [UInt64: (count: Int, items: [URL])] = [:]

    init(core: Core) {
        self.core = core
        Core.setDownloadDirectory(FileTransfers.folder)
        // Copies left by a run that was ended while sending.
        try? FileManager.default.removeItem(at: FileTransfers.outbox)
    }

    var active: Bool { !sending.isEmpty || !receiving.isEmpty }

    /// One line for the transfer in progress, if any.
    var summary: String? {
        let line = { (verb: String, p: Progress) in
            p.total > 0 ? "\(verb) \(p.name)… \(Int(p.done * 100 / p.total))%" : "\(verb) \(p.name)…"
        }
        let lines = sending.sorted { $0.key < $1.key }.map { line("Sending", $0.value) }
            + receiving.sorted { $0.key < $1.key }.map { line("Receiving", $0.value) }
        guard let first = lines.first else { return nil }
        return lines.count == 1 ? first : "\(first) (+\(lines.count - 1))"
    }

    /// What was received, the newest first.
    static var received: [URL] {
        let keys: Set<URLResourceKey> = [.addedToDirectoryDateKey, .creationDateKey]
        let items = (try? FileManager.default.contentsOfDirectory(
            at: folder, includingPropertiesForKeys: Array(keys), options: .skipsHiddenFiles)) ?? []
        let date = { (url: URL) -> Date in
            let values = try? url.resourceValues(forKeys: keys)
            return values?.addedToDirectoryDate ?? values?.creationDate ?? .distantPast
        }
        return items.map { ($0, date($0)) }.sorted { $0.1 > $1.1 }.map(\.0)
    }

    // MARK: Sending

    private static let outbox = FileManager.default.temporaryDirectory.appendingPathComponent("Outbox")

    /// An empty folder for the copies of one transfer.
    static func newOutbox() throws -> URL {
        let folder = outbox.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        return folder
    }

    /// Sends everything in `folder` (from `newOutbox`), then removes it.
    func send(contentsOf folder: URL) {
        let items = ((try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? [])
            .sorted { $0.lastPathComponent.localizedStandardCompare($1.lastPathComponent) == .orderedAscending }
        guard !items.isEmpty else {
            try? FileManager.default.removeItem(at: folder)
            notices.send(.failed("The files couldn't be read."))
            return
        }
        guard let transfer = core.sendFiles(items) else {
            try? FileManager.default.removeItem(at: folder)
            notices.send(.failed("Not connected: nothing was sent."))
            return
        }
        copies[transfer] = folder
        sending[transfer] = Progress(name: items.count == 1 ? items[0].lastPathComponent : "\(items.count) items")
    }

    // MARK: Events

    func handle(_ event: CoreEvent) {
        switch event {
        case .fileSendProgress(let transfer, let sent, let total):
            sending[transfer]?.done = sent
            sending[transfer]?.total = total
        case .fileSendDone(let transfer, let error):
            guard let name = finish(transfer) else { break }
            if let error {
                notices.send(.failed("\(name) wasn't sent: \(error). KVM on the computer may need an update (files need a version after 0.28)."))
            } else {
                notices.send(.sent(name))
            }
        case .fileReceiveProgress(let transfer, let name, let received, let total, false):
            let top = name.split(separator: "/").first.map(String.init) ?? name
            receiving[transfer, default: Progress(name: top)].done = received
            receiving[transfer]?.total = total
        case .fileReceived(let transfer, let path, _, let count, false):
            var state = arrived[transfer, default: (0, [])]
            state.count += 1
            let item = FileTransfers.topLevelItem(of: URL(fileURLWithPath: path))
            if !state.items.contains(item) { state.items.append(item) }
            arrived[transfer] = state
            if state.count == count {
                arrived[transfer] = nil
                receiving[transfer] = nil
                notices.send(.received(state.items))
            }
        case .fileReceiveFailed(let transfer, let message, false):
            receiving[transfer] = nil
            arrived[transfer] = nil
            notices.send(.failed("A file wasn't received: \(message)"))
        default:
            break
        }
    }

    /// The link is gone, and every transfer with it.
    func connectionLost() {
        let lost = active
        sending.keys.forEach { _ = finish($0) }
        receiving = [:]
        arrived = [:]
        if lost { notices.send(.failed("The connection was lost before the files were all across.")) }
    }

    /// Forgets a transfer of ours and its copies; its name, unless it was forgotten already.
    private func finish(_ transfer: UInt64) -> String? {
        if let folder = copies.removeValue(forKey: transfer) { try? FileManager.default.removeItem(at: folder) }
        return sending.removeValue(forKey: transfer)?.name
    }

    /// The sent item a received file belongs to: the file itself, or its top folder.
    private static func topLevelItem(of file: URL) -> URL {
        let root = folder.standardizedFileURL.pathComponents
        let parts = file.standardizedFileURL.pathComponents
        guard parts.count > root.count, Array(parts.prefix(root.count)) == root else { return file }
        return folder.appendingPathComponent(parts[root.count])
    }
}

/// Picks files or photos and hands over a folder with copies of them, ready to send.
final class SendPicker: NSObject, UIDocumentPickerDelegate, PHPickerViewControllerDelegate {
    /// Photos take a moment to be read (longer from iCloud): called when that starts.
    var onPreparing: () -> Void = {}
    /// Main thread; nil if nothing was picked.
    var onPicked: (URL?) -> Void = { _ in }

    func files() -> UIViewController {
        // Not folders: with them, Open with nothing selected takes the whole folder on show.
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.data, .package])
        picker.allowsMultipleSelection = true
        picker.delegate = self
        return picker
    }

    /// The photo picker runs outside the app, which gets only what is picked: no permission.
    func photos() -> UIViewController {
        var config = PHPickerConfiguration()
        config.selectionLimit = 0
        config.preferredAssetRepresentationMode = .current
        let picker = PHPickerViewController(configuration: config)
        picker.delegate = self
        return picker
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        onPreparing()
        // Copied: the originals are only readable for now, and may be in iCloud.
        DispatchQueue.global(qos: .userInitiated).async { [self] in
            let folder = try? FileTransfers.newOutbox()
            for url in urls {
                let scoped = url.startAccessingSecurityScopedResource()
                defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                guard let folder else { continue }
                NSFileCoordinator().coordinate(readingItemAt: url, options: .withoutChanges, error: nil) { readable in
                    try? FileManager.default.copyItem(at: readable, to: SendPicker.free(url.lastPathComponent, in: folder))
                }
            }
            DispatchQueue.main.async { self.onPicked(folder) }
        }
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) { onPicked(nil) }

    func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
        picker.dismiss(animated: true)
        guard !results.isEmpty, let folder = try? FileTransfers.newOutbox() else {
            onPicked(nil)
            return
        }
        onPreparing()
        let group = DispatchGroup()
        let names = NSLock()
        for provider in results.map(\.itemProvider) {
            // The original (HEIC, MOV, RAW), not a converted copy.
            guard let type = provider.registeredTypeIdentifiers.first(where: {
                UTType($0).map { $0.conforms(to: .image) || $0.conforms(to: .movie) } ?? false
            }) ?? provider.registeredTypeIdentifiers.first else { continue }
            group.enter()
            provider.loadFileRepresentation(forTypeIdentifier: type) { url, _ in
                defer { group.leave() }
                guard let url else { return }
                names.withLock {
                    try? FileManager.default.copyItem(at: url, to: SendPicker.free(url.lastPathComponent, in: folder))
                }
            }
        }
        group.notify(queue: .main) { self.onPicked(folder) }
    }

    /// `name` in `folder`, numbered if it is taken (two photos may both be IMG_0001).
    private static func free(_ name: String, in folder: URL) -> URL {
        var url = folder.appendingPathComponent(name)
        let base = (name as NSString).deletingPathExtension, ext = (name as NSString).pathExtension
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            url = folder.appendingPathComponent(ext.isEmpty ? "\(base) \(n)" : "\(base) \(n).\(ext)")
            n += 1
        }
        return url
    }
}
