import AppKit
import ApplicationServices

/// Tells whether the keyboard focus is in a text field, in whichever app is in front, so a
/// remote control (iPhone, iPad) can bring up its on-screen keyboard when a field is
/// clicked and put it away when it isn't. Uses the Accessibility API, which KVM already
/// has permission for (its event tap needs it).
///
/// Apps report focus changes (`kAXFocusedUIElementChangedNotification`); a slow poll
/// catches the ones that don't. Main thread only.
final class FocusWatcher {
    struct Focus: Equatable {
        var editing = false
        var secure = false
    }

    /// Called with each settled change, and when the focus moves to another text field
    /// (so a keyboard put away in one field comes back for the next).
    var onChange: ((Focus) -> Void)?
    private(set) var current = Focus()
    /// The focused text field, to tell when another one takes the focus.
    private var field: AXUIElement?

    private(set) var running = false
    private var observer: AXObserver?
    private var app: AXUIElement?
    private var pid: pid_t = 0
    private var activation: NSObjectProtocol?
    private var poll: Timer?
    private var pending: DispatchWorkItem?

    /// How long focus must stay put before it counts, so tabbing through a form or a field
    /// that briefly takes focus doesn't make the keyboard jump.
    private static let settle: TimeInterval = 0.15
    /// Fallback check for apps that don't post focus notifications.
    private static let pollInterval: TimeInterval = 1
    /// A busy app must not stall the main thread for long.
    private static let timeout: Float = 0.25

    func start() {
        guard !running else { return }
        running = true
        activation = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main
        ) { [weak self] _ in self?.attachToFrontmost() }
        poll = Timer.scheduledTimer(withTimeInterval: Self.pollInterval, repeats: true) { [weak self] _ in
            self?.check()
        }
        attachToFrontmost()
    }

    func stop() {
        guard running else { return }
        running = false
        if let activation { NSWorkspace.shared.notificationCenter.removeObserver(activation) }
        activation = nil
        poll?.invalidate()
        poll = nil
        pending?.cancel()
        pending = nil
        detach()
        current = Focus()
        field = nil
    }

    // MARK: Observing

    private func attachToFrontmost() {
        guard running else { return }
        let front = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        if front != pid {
            detach()
            if front > 0 { attach(to: front) }
        }
        scheduleCheck()
    }

    private func attach(to pid: pid_t) {
        self.pid = pid
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, Self.timeout)
        // Electron and Chromium apps only build their accessibility tree when asked to.
        // Other apps refuse the attribute, which is fine.
        AXUIElementSetAttributeValue(app, "AXManualAccessibility" as CFString, kCFBooleanTrue)
        self.app = app

        var observer: AXObserver?
        let callback: AXObserverCallback = { _, _, _, refcon in
            guard let refcon else { return }
            Unmanaged<FocusWatcher>.fromOpaque(refcon).takeUnretainedValue().scheduleCheck()
        }
        guard AXObserverCreate(pid, callback, &observer) == .success, let observer else { return }
        let me = Unmanaged.passUnretained(self).toOpaque()
        for name in [kAXFocusedUIElementChangedNotification, kAXFocusedWindowChangedNotification] {
            AXObserverAddNotification(observer, app, name as CFString, me)
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .defaultMode)
        self.observer = observer
    }

    private func detach() {
        if let observer {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .defaultMode)
        }
        observer = nil
        app = nil
        pid = 0
    }

    // MARK: Checking

    private func scheduleCheck() {
        pending?.cancel()
        let work = DispatchWorkItem { [weak self] in self?.check() }
        pending = work
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.settle, execute: work)
    }

    private func check() {
        guard running else { return }
        // The front app may have changed without an activation notice (a panel, a menu).
        let front = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        if front != pid {
            detach()
            if front > 0 { attach(to: front) }
        }
        let element = app.flatMap { Self.element($0, kAXFocusedUIElementAttribute) }
        let focus = element.map(Self.classify) ?? Focus()
        let newField = focus.editing ? element : nil
        let otherField = newField.map { new in field.map { !CFEqual($0, new) } ?? true } ?? false
        field = newField
        guard focus != current || otherField else { return }
        current = focus
        onChange?(focus)
    }

    // MARK: Elements

    private static let textRoles: Set<String> = [
        kAXTextFieldRole, kAXTextAreaRole, kAXComboBoxRole, "AXSearchField",
    ]

    /// Whether `element` takes typing.
    static func classify(_ element: AXUIElement) -> Focus {
        let role = string(element, kAXRoleAttribute) ?? ""
        let subrole = string(element, kAXSubroleAttribute) ?? ""
        if subrole == kAXSecureTextFieldSubrole {
            return Focus(editing: true, secure: true)
        }
        if textRoles.contains(role) {
            // Text areas are also used for read-only text (logs, labels): those have a value
            // that can't be changed and no insertion point.
            let editing = role != kAXTextAreaRole
                || settable(element, kAXValueAttribute)
                || has(element, kAXInsertionPointLineNumberAttribute)
            return Focus(editing: editing, secure: false)
        }
        // Editable web content (contenteditable, rich text editors) shows up under other
        // roles; it can have its selection set.
        if settable(element, kAXValueAttribute) && settable(element, kAXSelectedTextRangeAttribute) {
            return Focus(editing: true, secure: false)
        }
        return Focus()
    }

    private static func element(_ el: AXUIElement, _ attribute: String) -> AXUIElement? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attribute as CFString, &value) == .success, let value,
              CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return (value as! AXUIElement)
    }

    private static func string(_ el: AXUIElement, _ attribute: String) -> String? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attribute as CFString, &value) == .success else { return nil }
        return value as? String
    }

    private static func has(_ el: AXUIElement, _ attribute: String) -> Bool {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(el, attribute as CFString, &value) == .success && value != nil
    }

    private static func settable(_ el: AXUIElement, _ attribute: String) -> Bool {
        var settable: DarwinBoolean = false
        return AXUIElementIsAttributeSettable(el, attribute as CFString, &settable) == .success && settable.boolValue
    }
}
