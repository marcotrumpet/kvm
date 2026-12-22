import CoreGraphics
import Foundation
import ImageIO
import QuartzCore

/// Where the peer's pointer is, from `CoreEvent.cursor`: fractions (0...1, top-left origin) of
/// the display viewed. While controlling, `pending*` is the motion (the peer's points) sent
/// since the peer read the position.
struct RemoteCursorPosition {
    var x: Double
    var y: Double
    var visible: Bool
    var shape: UInt32
    var pendingDx: Double = 0
    var pendingDy: Double = 0
}

/// What the peer's pointer looks like (`CoreEvent.cursorImage`): PNG, hotspot in its pixels,
/// its size and the size of the display it is on in the peer's points.
struct RemoteCursorImage {
    var shape: UInt32
    var png: Data
    var hotSpot: CGPoint
    var size: CGSize
    var displaySize: CGSize
}

/// The peer's pointer as a viewer draws it over the picture, from the peer's positions and,
/// while controlling, this side's own motion as it is sent, so it moves without waiting for
/// the network; the peer's positions then correct it. Main thread.
struct RemoteCursor {
    private struct Shape {
        let info: RemoteCursorImage
        let image: CGImage
    }

    private var shapes: [UInt32: Shape] = [:]
    private var shape: UInt32 = 0
    /// Fractions of the display viewed, top-left origin.
    private(set) var position: CGPoint?
    private var visible = false
    /// Moved here by this side (`jump`): the peer's positions from before it got there are
    /// ignored until then.
    private var jumpTarget: (point: CGPoint, until: CFTimeInterval)?
    /// This side controls the peer: its motion moves the pointer right away.
    var controlling = false

    /// Whether the peer sends its pointer this way (else it is in the picture).
    var isActive: Bool { position != nil }

    mutating func reset() {
        shapes = [:]
        shape = 0
        position = nil
        visible = false
        jumpTarget = nil
    }

    mutating func setImage(_ info: RemoteCursorImage) {
        guard let source = CGImageSourceCreateWithData(info.png as CFData, nil),
              let image = CGImageSourceCreateImageAtIndex(source, 0, nil) else { return }
        // Keep a few, for a position that refers to the previous one.
        if shapes.count >= 8, let oldest = shapes.keys.min() { shapes[oldest] = nil }
        shapes[info.shape] = Shape(info: info, image: image)
    }

    /// The image the peer's pointer shows, or until it arrives (positions can overtake it)
    /// the newest one.
    private var current: Shape? {
        shapes[shape] ?? shapes.values.max { $0.info.shape < $1.info.shape }
    }

    /// The display's size in the peer's points, to turn motion into fractions of it.
    private var displaySize: CGSize? {
        let size = current?.info.displaySize
        guard let size, size.width > 0, size.height > 0 else { return nil }
        return size
    }

    private static func clamp(_ p: CGPoint) -> CGPoint {
        CGPoint(x: min(max(p.x, 0), 1), y: min(max(p.y, 0), 1))
    }

    /// A position from the peer.
    mutating func update(_ p: RemoteCursorPosition, now: CFTimeInterval = CACurrentMediaTime()) {
        shape = p.shape
        visible = p.visible
        var target = CGPoint(x: p.x, y: p.y)
        if let jump = jumpTarget {
            // The peer hasn't caught up with where this side put its pointer yet.
            if now < jump.until, hypot(target.x - jump.point.x, target.y - jump.point.y) > 0.01 { return }
            jumpTarget = nil
        }
        if controlling, let d = displaySize {
            target = Self.clamp(CGPoint(x: target.x + p.pendingDx / d.width, y: target.y + p.pendingDy / d.height))
        }
        guard controlling, let current = position, p.visible else {
            position = target
            return
        }
        // Small differences (timing, rounding) are eased out rather than shown as a jump.
        let error = hypot(target.x - current.x, target.y - current.y)
        position = error > 0.05 ? target
            : CGPoint(x: current.x + (target.x - current.x) * 0.5, y: current.y + (target.y - current.y) * 0.5)
    }

    /// This side just sent pointer motion (the peer's points).
    mutating func moved(dx: Double, dy: Double) {
        guard controlling, let p = position, let d = displaySize else { return }
        position = Self.clamp(CGPoint(x: p.x + dx / d.width, y: p.y + dy / d.height))
    }

    /// This side put the peer's pointer at `point` (fractions of the display viewed).
    mutating func jump(to point: CGPoint, now: CFTimeInterval = CACurrentMediaTime()) {
        guard position != nil else { return }
        position = Self.clamp(point)
        visible = true
        jumpTarget = (Self.clamp(point), now + 0.5)
    }

    /// The image to draw and where, inside `picture` (the displayed picture, in a view's
    /// coordinates; `flipped`: top-left origin, as on iOS), or nil to draw nothing.
    func placement(in picture: CGRect, flipped: Bool) -> (image: CGImage, frame: CGRect)? {
        guard visible, let position, let s = current, s.info.displaySize.width > 0, s.info.displaySize.height > 0,
              picture.width > 0, picture.height > 0 else { return nil }
        // The image's size on the peer's display, as a share of the picture.
        let w = s.info.size.width / s.info.displaySize.width * picture.width
        let h = s.info.size.height / s.info.displaySize.height * picture.height
        let hotX = s.info.hotSpot.x / CGFloat(max(s.image.width, 1)) * w
        let hotY = s.info.hotSpot.y / CGFloat(max(s.image.height, 1)) * h
        let x = picture.minX + position.x * picture.width - hotX
        let top = position.y * picture.height - hotY // from the picture's top
        let y = flipped ? picture.minY + top : picture.maxY - top - h
        return (s.image, CGRect(x: x, y: y, width: w, height: h))
    }
}

/// Draws a `RemoteCursor` as a layer over the picture.
final class RemoteCursorLayer: CALayer {
    override init() {
        super.init()
        contentsGravity = .resize
        magnificationFilter = .linear
        minificationFilter = .trilinear
        isHidden = true
        zPosition = 10
    }

    override init(layer: Any) { super.init(layer: layer) }

    required init?(coder: NSCoder) { fatalError() }

    /// Main thread.
    func show(_ cursor: RemoteCursor, in picture: CGRect, flipped: Bool) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let (image, frame) = cursor.placement(in: picture, flipped: flipped) {
            if contents.map({ $0 as AnyObject }) !== image { contents = image }
            self.frame = frame
            isHidden = false
        } else {
            isHidden = true
        }
        CATransaction.commit()
    }
}
