import CoreGraphics

/// Makes the events a drawing tablet's pen makes on macOS, from a stylus on an iPad: mouse
/// events that also say how hard the pen presses and how it leans, and "proximity" events that
/// tell apps which end of it is near the tablet. Only builds events; `Injector` posts them.
struct TabletPen {
    enum Action { case hover, down, drag, up }

    /// Leaning this far counts as all the way (1): what tablets' own pens reach, so apps that
    /// tilt a brush by it behave as with those.
    static let maxTilt = 60.0
    /// What apps match a pen's points to its proximity event with. Any number does, as long as
    /// a real tablet isn't using it too.
    private static let device: Int64 = 0x4B
    /// IOLLEvent.h's NX_TABLET_CAPABILITY_*: device id, x, y, buttons, tilt x and y,
    /// pressure, rotation.
    private static let capabilities: Int64 = 0x0001 | 0x0002 | 0x0004 | 0x0040 | 0x0080 | 0x0100 | 0x0400 | 0x2000

    /// The pen came near the tablet, or went away.
    static func proximity(entering: Bool, eraser: Bool, at position: CGPoint, source: CGEventSource?) -> CGEvent? {
        guard let e = CGEvent(source: source) else { return nil }
        e.type = .tabletProximity
        e.location = position
        e.setIntegerValueField(.tabletProximityEventDeviceID, value: device)
        e.setIntegerValueField(.tabletProximityEventSystemTabletID, value: device)
        e.setIntegerValueField(.tabletProximityEventPointerID, value: eraser ? 2 : 1)
        e.setIntegerValueField(.tabletProximityEventCapabilityMask, value: capabilities)
        e.setIntegerValueField(.tabletProximityEventPointerType, value: eraser ? 3 : 1) // NSPointingDeviceType
        e.setIntegerValueField(.tabletProximityEventEnterProximity, value: entering ? 1 : 0)
        return e
    }

    /// The pen at `position`, which moved there by `delta`. `clicks` counts double clicks.
    static func point(_ action: Action, _ s: PenEvent.Sample, at position: CGPoint, delta: CGVector, clicks: Int64,
                      source: CGEventSource?) -> CGEvent? {
        let type: CGEventType = switch action {
        case .hover: .mouseMoved
        case .down: .leftMouseDown
        case .drag: .leftMouseDragged
        case .up: .leftMouseUp
        }
        guard let e = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: position, mouseButton: .left) else { return nil }
        let touching = action == .down || action == .drag
        let pressure = touching ? s.pressure : 0
        // First: it says what the tablet fields mean.
        e.setIntegerValueField(.mouseEventSubtype, value: Int64(CGEventMouseSubtype.tabletPoint.rawValue))
        e.setIntegerValueField(.mouseEventDeltaX, value: Int64(delta.dx.rounded()))
        e.setIntegerValueField(.mouseEventDeltaY, value: Int64(delta.dy.rounded()))
        if action != .hover { e.setIntegerValueField(.mouseEventClickState, value: clicks) }
        e.setDoubleValueField(.mouseEventPressure, value: pressure)
        e.setIntegerValueField(.tabletEventPointX, value: Int64(s.x * 65535))
        e.setIntegerValueField(.tabletEventPointY, value: Int64(s.y * 65535))
        e.setIntegerValueField(.tabletEventPointButtons, value: touching ? 1 : 0)
        e.setDoubleValueField(.tabletEventPointPressure, value: pressure)
        // macOS counts leaning towards the top of the tablet as positive.
        e.setDoubleValueField(.tabletEventTiltX, value: min(max(s.tiltX / maxTilt, -1), 1))
        e.setDoubleValueField(.tabletEventTiltY, value: min(max(-s.tiltY / maxTilt, -1), 1))
        e.setDoubleValueField(.tabletEventRotation, value: s.rotation)
        e.setIntegerValueField(.tabletEventDeviceID, value: device)
        return e
    }
}
