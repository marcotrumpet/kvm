import UIKit
import UIKit.UIGestureRecognizerSubclass

/// Apple Pencil on the picture: all of its points (it reads them more often than the screen
/// draws), with how hard it presses and how it leans. As a gesture recognizer, so it can hold
/// off the fingers' gestures.
final class PencilRecognizer: UIGestureRecognizer {
    /// `phase` is down, move or up; the touches since the last call, oldest first, and where
    /// iPadOS expects the next ones.
    var onTouches: ((PenEvent.Phase, [UITouch], [UITouch]) -> Void)?
    private var pencil: UITouch?

    override init(target: Any?, action: Selector?) {
        super.init(target: target, action: action)
        allowedTouchTypes = [NSNumber(value: UITouch.TouchType.pencil.rawValue)]
        cancelsTouchesInView = false
        delaysTouchesEnded = false
    }

    // Whatever the fingers are doing, and whatever this does.
    override func canBePrevented(by other: UIGestureRecognizer) -> Bool { false }
    override func canPrevent(_ other: UIGestureRecognizer) -> Bool { false }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
        guard pencil == nil, let touch = touches.first else { return }
        pencil = touch
        state = .began
        onTouches?(.down, [touch], [])
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
        guard let pencil, touches.contains(pencil) else { return }
        state = .changed
        onTouches?(.move, event.coalescedTouches(for: pencil) ?? [pencil], event.predictedTouches(for: pencil) ?? [])
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) { finish(touches, .ended) }
    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) { finish(touches, .cancelled) }

    private func finish(_ touches: Set<UITouch>, _ end: UIGestureRecognizer.State) {
        guard let pencil, touches.contains(pencil) else { return }
        self.pencil = nil
        onTouches?(.up, [pencil], [])
        state = end
    }

    /// Turned off, or the view went away, with the pencil still down.
    override func reset() {
        super.reset()
        if let pencil {
            self.pencil = nil
            onTouches?(.up, [pencil], [])
        }
    }
}

/// The line being drawn, shown at once: the computer's own arrives with its picture, a moment
/// later. Only the newest part, which fades as the picture catches up. Grey, to be seen on
/// light and dark paper: the ink the app draws with isn't known here.
final class PencilTrail: CALayer {
    /// How long a point shows, in steps that fade out.
    private static let steps = 4
    private static let step: CFTimeInterval = 0.05

    private var points: [(at: CGPoint, time: CFTimeInterval)] = []
    private var predicted: [CGPoint] = []
    private var parts: [CAShapeLayer] = []
    private var link: CADisplayLink?

    override init() {
        super.init()
        zPosition = 5 // under the pointer
        for i in 0..<Self.steps {
            let part = CAShapeLayer()
            part.fillColor = nil
            part.strokeColor = UIColor(white: 0.45, alpha: 1).cgColor
            part.opacity = 1 - Float(i) / Float(Self.steps)
            part.lineCap = .butt // round ones would show twice where two parts meet
            part.lineJoin = .round
            addSublayer(part)
            parts.append(part)
        }
    }

    override init(layer: Any) { super.init(layer: layer) }

    required init?(coder: NSCoder) { fatalError() }

    func begin(at p: CGPoint) {
        points = [(p, CACurrentMediaTime())]
        predicted = []
        if link == nil {
            let link = CADisplayLink(target: Ticker(self), selector: #selector(Ticker.tick))
            link.preferredFrameRateRange = CAFrameRateRange(minimum: 60, maximum: 120, preferred: 120)
            link.add(to: .main, forMode: .common)
            self.link = link
        }
    }

    /// `new` since the last call, oldest first; `width` in points.
    func extend(_ new: [CGPoint], predicted: [CGPoint], width: CGFloat) {
        guard link != nil else { return }
        let now = CACurrentMediaTime()
        points += new.map { ($0, now) }
        self.predicted = predicted
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for part in parts { part.lineWidth = width }
        CATransaction.commit()
        draw(now)
    }

    /// The pencil lifted: what is there fades out.
    func end() { predicted = [] }

    func clear() {
        points = []
        predicted = []
        draw(CACurrentMediaTime())
    }

    fileprivate func draw(_ now: CFTimeInterval) {
        let oldest = now - Self.step * Double(Self.steps)
        points.removeAll { $0.time < oldest }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for (i, part) in parts.enumerated() {
            let (newest, last) = (now - Self.step * Double(i), now - Self.step * Double(i + 1))
            let path = CGMutablePath()
            // Each part starts where the older one ends.
            if let end = points.lastIndex(where: { $0.time <= newest }), points[end].time > last {
                let start = points.lastIndex { $0.time <= last } ?? 0
                path.addLines(between: points[start...end].map(\.at) + (i == 0 ? predicted : []))
            }
            part.path = path
        }
        CATransaction.commit()
        if points.isEmpty {
            link?.invalidate()
            link = nil
        }
    }

    /// Display links keep their target: not the layer.
    private final class Ticker: NSObject {
        weak var trail: PencilTrail?
        init(_ trail: PencilTrail) { self.trail = trail }
        @objc func tick(_ link: CADisplayLink) {
            guard let trail else { return link.invalidate() }
            trail.draw(CACurrentMediaTime())
        }
    }
}

/// How hard to press for a full stroke: a pencil's own scale is wide, and most drawing stays
/// in its lower half.
enum PencilPressure: Int, CaseIterable {
    case light, medium, firm

    var title: String {
        switch self {
        case .light: "Light"
        case .medium: "Medium"
        case .firm: "Firm"
        }
    }

    /// `force` is a fraction (0...1) of the most the pencil can tell.
    func pressure(_ force: Double) -> Double {
        let exponent = switch self {
        case .light: 0.5
        case .medium: 0.7
        case .firm: 1.0
        }
        return pow(min(max(force, 0), 1), exponent)
    }
}

extension PenEvent.Sample {
    /// A pencil at `point` (fractions of the display). UIKit's `altitude` is from the surface
    /// (upright is a right angle) and `azimuth` where its top points, clockwise from the right.
    init(point: CGPoint, pressure: Double, altitude: Double, azimuth: Double, roll: Double) {
        let flat = tan(min(max(altitude, 0), .pi / 2))
        func lean(_ v: Double) -> Double { atan2(v, flat) * 180 / .pi }
        self.init(x: point.x, y: point.y, pressure: pressure, tiltX: lean(cos(azimuth)), tiltY: lean(sin(azimuth)),
                  rotation: roll * 180 / .pi)
    }
}
