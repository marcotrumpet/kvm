import UIKit
import UIKit.UIGestureRecognizerSubclass

/// Apple Pencil on the picture: all of its points (it reads them more often than the screen
/// draws), with how hard it presses and how it leans. As a gesture recognizer, so it can hold
/// off the fingers' gestures.
final class PencilRecognizer: UIGestureRecognizer {
    /// `phase` is down, move or up; the touches since the last call, oldest first.
    var onTouches: ((PenEvent.Phase, [UITouch]) -> Void)?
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
        onTouches?(.down, [touch])
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
        guard let pencil, touches.contains(pencil) else { return }
        state = .changed
        onTouches?(.move, event.coalescedTouches(for: pencil) ?? [pencil])
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) { finish(touches, .ended) }
    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) { finish(touches, .cancelled) }

    private func finish(_ touches: Set<UITouch>, _ end: UIGestureRecognizer.State) {
        guard let pencil, touches.contains(pencil) else { return }
        self.pencil = nil
        onTouches?(.up, [pencil])
        state = end
    }

    /// Turned off, or the view went away, with the pencil still down.
    override func reset() {
        super.reset()
        if let pencil {
            self.pencil = nil
            onTouches?(.up, [pencil])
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
