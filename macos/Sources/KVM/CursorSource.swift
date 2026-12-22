import AppKit
import ImageIO
import UniformTypeIdentifiers

/// While this Mac's screen is viewed by a viewer that draws the pointer itself: follows the
/// pointer and sends where it is on the display shared (whenever it moves, and a few times a
/// second in case one was lost) and what it looks like (when that changes). The capture then
/// leaves the pointer out, so it moves as smoothly as the network carries these small
/// messages, whatever the video does. Main thread.
final class CursorSource {
    private let core: Core
    /// The display shared, asked on every poll since it can change.
    private let display: () -> CGDirectDisplayID
    private var timer: DispatchSourceTimer?
    /// Image changes are looked for every few polls: they are rarer and cost more.
    private var polls = 0
    private var shape: UInt32 = 0
    /// What the image sent showed: its pixels' hash and the display's size in points.
    private var sentLook: (hash: Int, display: CGSize)?
    private var sent: (x: Double, y: Double, visible: Bool, shape: UInt32)?
    private var sentAt: CFTimeInterval = 0
    private static let interval = 1.0 / 120
    private static let imageEvery = 4
    /// Send the position again after this long without a change.
    private static let refresh = 0.25

    init(core: Core, display: @escaping () -> CGDirectDisplayID) {
        self.core = core
        self.display = display
    }

    var isRunning: Bool { timer != nil }

    func start() {
        resend()
        guard timer == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now(), repeating: Self.interval, leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in self?.poll() }
        timer.resume()
        self.timer = timer
    }

    func stop() {
        timer?.cancel()
        timer = nil
    }

    /// Sends the image and position again (the viewer asked anew, and may have none).
    func resend() {
        sentLook = nil
        sent = nil
    }

    private func poll() {
        let id = display()
        let bounds = CGDisplayBounds(id)
        guard bounds.width > 0, bounds.height > 0 else { return }
        if polls % Self.imageEvery == 0 || sentLook == nil { checkImage(display: bounds.size) }
        polls += 1
        guard let location = CGEvent(source: nil)?.location else { return }
        let x = Double((location.x - bounds.minX) / bounds.width)
        let y = Double((location.y - bounds.minY) / bounds.height)
        let visible = bounds.contains(location)
        let now = CACurrentMediaTime()
        let position = (x: x, y: y, visible: visible, shape: shape)
        if let sent, sent == position, now - sentAt < Self.refresh { return }
        if core.sendCursor(x: x, y: y, visible: visible, shape: shape) {
            sent = position
            sentAt = now
        }
    }

    /// Sends the pointer's image if it changed, or the display's size did (it scales it).
    private func checkImage(display: CGSize) {
        let cursor = NSCursor.currentSystem ?? NSCursor.arrow
        let image = cursor.image
        let points = image.size
        guard points.width > 0, points.height > 0, let pixels = Self.render(image) else { return }
        let hash = pixels.data.hashValue ^ Int(cursor.hotSpot.x * 64) ^ Int(cursor.hotSpot.y * 4096)
        if let sentLook, sentLook.hash == hash, sentLook.display == display { return }
        guard let png = Self.png(pixels.image) else { return }
        shape &+= 1
        let scale = CGFloat(pixels.image.width) / points.width
        core.sendCursorImage(RemoteCursorImage(
            shape: shape, png: png,
            hotSpot: CGPoint(x: cursor.hotSpot.x * scale, y: cursor.hotSpot.y * scale),
            size: points, displaySize: display))
        sentLook = (hash, display)
        sent = nil // the position names the new shape
    }

    /// The image at twice its size in points (sharp on Retina viewers), at most 256 pixels.
    private static func render(_ image: NSImage) -> (image: CGImage, data: Data)? {
        let scale = min(2, 256 / max(image.size.width, image.size.height))
        let width = max(Int((image.size.width * scale).rounded()), 1)
        let height = max(Int((image.size.height * scale).rounded()), 1)
        guard let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4,
                                      space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return nil }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(cgContext: context, flipped: false)
        image.draw(in: NSRect(x: 0, y: 0, width: width, height: height))
        NSGraphicsContext.restoreGraphicsState()
        guard let cg = context.makeImage(), let bytes = context.data else { return nil }
        return (cg, Data(bytes: bytes, count: width * height * 4))
    }

    private static func png(_ image: CGImage) -> Data? {
        let data = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(destination, image, nil)
        return CGImageDestinationFinalize(destination) ? data as Data : nil
    }
}
