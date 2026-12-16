import UIKit

/// The keys above the on-screen keyboard that it doesn't have: esc, tab, the modifiers
/// (sticky, like iOS's shift) and the arrows. While ⌘ is on, common shortcuts too.
///
/// Laid out by width, not by device: where it is narrow (an iPhone, a small iPad window) the
/// arrows are one key to drag on, so everything fits without scrolling, and the shortcuts get
/// a row of their own unless they fit next to the keys.
final class KeyBar: UIInputView {
    /// Narrower than this counts as an iPhone.
    static let compactWidth: CGFloat = 600

    var onKey: ((UInt16) -> Void)?
    var onModifier: ((UInt16) -> Void)?
    /// An arrow from the drag key; `first`: the first one of this touch.
    var onArrow: ((_ usage: UInt16, _ first: Bool) -> Void)?
    var onHide: (() -> Void)?

    /// The modifiers that are on.
    var sticky: Set<UInt16> = [] {
        didSet { if sticky != oldValue { updateModifiers() } }
    }

    private static let rowHeight: CGFloat = 40
    private static let gap: CGFloat = 4
    fileprivate static let corner: CGFloat = 8
    fileprivate static let keyColor = UIColor(white: 0.24, alpha: 1)

    private var modifierButtons: [UInt16: UIButton] = [:]
    private var arrowButtons: [UIButton] = []
    private let arrowPad = ArrowPad()
    private let rows = UIStackView()
    private let keyRow = UIStackView()
    private let shortcuts = UIStackView()
    private var compact: Bool?
    private var inlineShortcuts: Bool?

    init() {
        super.init(frame: CGRect(x: 0, y: 0, width: 320, height: Self.rowHeight + 2 * Self.gap), inputViewStyle: .keyboard)
        // The keyboard follows the intrinsic height, which grows with the shortcuts' row.
        allowsSelfSizing = true
        autoresizingMask = .flexibleHeight
        // iOS 26 draws nothing behind the keys, and the picture would show between them.
        overrideUserInterfaceStyle = .dark
        backgroundColor = UIColor(white: 0.11, alpha: 1)

        let keys = UIStackView()
        for (title, usage, name) in [("esc", HID.escape, "Escape"), ("tab", HID.tab, "Tab")] {
            keys.addArrangedSubview(button(title, name) { [weak self] in self?.onKey?(usage) })
        }
        for (title, usage, name) in [("⌃", HID.control, "Control"), ("⌥", HID.option, "Option"),
                                     ("⌘", HID.command, "Command"), ("⇧", HID.shift, "Shift")] {
            let b = button(title, name) { [weak self] in self?.onModifier?(usage) }
            modifierButtons[usage] = b
            keys.addArrangedSubview(b)
        }
        for (title, usage, name) in [("←", HID.left, "Left"), ("↑", HID.up, "Up"), ("↓", HID.down, "Down"), ("→", HID.right, "Right")] {
            let b = button(title, name) { [weak self] in self?.onKey?(usage) }
            arrowButtons.append(b)
            keys.addArrangedSubview(b)
        }
        arrowPad.onArrow = { [weak self] in self?.onArrow?($0, $1) }
        keys.addArrangedSubview(arrowPad)

        // Pressed with ⌘, which is on while these show. HID usages of the letters.
        for (title, usage) in [("Copy", 0x06), ("Paste", 0x19), ("Undo", 0x1D), ("Find", 0x09), ("Apps", HID.tab)] as [(String, UInt16)] {
            shortcuts.addArrangedSubview(button(title, title == "Apps" ? "Switch apps" : title, size: 15) { [weak self] in
                self?.onKey?(usage)
            })
        }

        let hide = button("", "Hide keyboard") { [weak self] in self?.onHide?() }
        hide.configuration?.title = nil
        hide.configuration?.image = UIImage(systemName: "keyboard.chevron.compact.down")
        hide.configuration?.preferredSymbolConfigurationForImage = UIImage.SymbolConfiguration(pointSize: 15)
        hide.widthAnchor.constraint(equalToConstant: 44).isActive = true

        for s in [keys, shortcuts] {
            s.distribution = .fillEqually
            s.spacing = Self.gap
        }
        keyRow.spacing = Self.gap
        keyRow.addArrangedSubview(keys)
        keyRow.addArrangedSubview(hide)
        keyRow.heightAnchor.constraint(equalToConstant: Self.rowHeight).isActive = true
        rows.axis = .vertical
        rows.spacing = Self.gap
        rows.addArrangedSubview(keyRow)
        rows.translatesAutoresizingMaskIntoConstraints = false
        addSubview(rows)
        NSLayoutConstraint.activate([
            rows.leadingAnchor.constraint(equalTo: safeAreaLayoutGuide.leadingAnchor, constant: 6),
            rows.trailingAnchor.constraint(equalTo: safeAreaLayoutGuide.trailingAnchor, constant: -6),
            rows.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -Self.gap),
            shortcuts.heightAnchor.constraint(equalToConstant: Self.rowHeight),
        ])
        shortcuts.isHidden = true
        arrange()
    }

    required init?(coder: NSCoder) { fatalError() }

    override func layoutSubviews() {
        arrange()
        super.layoutSubviews()
    }

    private func button(_ title: String, _ name: String, size: CGFloat = 17, action: @escaping () -> Void) -> UIButton {
        var config = UIButton.Configuration.gray()
        config.title = title
        config.baseForegroundColor = .white
        config.titleLineBreakMode = .byClipping
        config.cornerStyle = .fixed
        config.background.cornerRadius = Self.corner
        config.background.backgroundColor = Self.keyColor
        config.contentInsets = NSDirectionalEdgeInsets(top: 4, leading: 3, bottom: 4, trailing: 3)
        config.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer {
            var a = $0
            a.font = .systemFont(ofSize: size)
            return a
        }
        let b = UIButton(configuration: config, primaryAction: UIAction { _ in action() })
        b.accessibilityLabel = name
        return b
    }

    private func arrange() {
        let width = safeAreaLayoutGuide.layoutFrame.width - 12
        let compact = bounds.width < Self.compactWidth
        if compact != self.compact {
            self.compact = compact
            arrowButtons.forEach { $0.isHidden = compact }
            arrowPad.isHidden = !compact
        }
        // Ten keys at a usable width, the hide key, and the shortcuts' own widths.
        let widest = shortcuts.arrangedSubviews.map(\.intrinsicContentSize.width).max() ?? 0
        let count = CGFloat(shortcuts.arrangedSubviews.count)
        let inline = !compact && width >= 10 * 38 + 44 + count * (widest + Self.gap) + 11 * Self.gap
        if inline != inlineShortcuts {
            inlineShortcuts = inline
            shortcuts.removeFromSuperview()
            if inline {
                keyRow.insertArrangedSubview(shortcuts, at: 1)
            } else {
                rows.insertArrangedSubview(shortcuts, at: 0)
            }
            invalidateIntrinsicContentSize()
        }
    }

    private func updateModifiers() {
        for (usage, button) in modifierButtons {
            let on = sticky.contains(usage)
            button.configuration?.background.backgroundColor = on ? .systemBlue : Self.keyColor
            button.isSelected = on
        }
        shortcuts.isHidden = !sticky.contains(HID.command)
        invalidateIntrinsicContentSize()
    }

    override var intrinsicContentSize: CGSize {
        let two = !shortcuts.isHidden && inlineShortcuts == false
        return CGSize(width: UIView.noIntrinsicMetric, height: (two ? 2 : 1) * (Self.rowHeight + Self.gap) + Self.gap)
    }
}

/// The four arrows in one key: touch it and drag towards one; hold to repeat.
private final class ArrowPad: UIControl {
    var onArrow: ((UInt16, Bool) -> Void)?

    private static let arrows: [(usage: UInt16, symbol: String, name: String, x: CGFloat, y: CGFloat)] = [
        (HID.left, "arrow.left", "Left", -1, 0), (HID.right, "arrow.right", "Right", 1, 0),
        (HID.up, "arrow.up", "Up", 0, -1), (HID.down, "arrow.down", "Down", 0, 1),
    ]

    private let icon = UIImageView(image: UIImage(systemName: "arrow.up.and.down.and.arrow.left.and.right"))
    private let guide = UIView()
    private var guideArrows: [UInt16: UIImageView] = [:]
    private var start = CGPoint.zero
    private var current: UInt16?
    private var fired = false
    private var timer: Timer?

    init() {
        super.init(frame: .zero)
        backgroundColor = KeyBar.keyColor
        layer.cornerRadius = KeyBar.corner
        icon.contentMode = .center
        icon.preferredSymbolConfiguration = UIImage.SymbolConfiguration(pointSize: 16)
        icon.tintColor = .white
        addSubview(icon)

        // Which way is which, above the finger while it is down.
        guide.bounds = CGRect(x: 0, y: 0, width: 92, height: 92)
        guide.backgroundColor = UIColor(white: 0.15, alpha: 0.95)
        guide.layer.cornerRadius = 20
        guide.isUserInteractionEnabled = false
        guide.isHidden = true
        for a in Self.arrows {
            let v = UIImageView(image: UIImage(systemName: a.symbol))
            v.tintColor = .white
            v.contentMode = .center
            v.layer.cornerRadius = 8
            v.frame = CGRect(x: 46 + a.x * 28 - 14, y: 46 + a.y * 28 - 14, width: 28, height: 28)
            guide.addSubview(v)
            guideArrows[a.usage] = v
        }
        addSubview(guide)

        isAccessibilityElement = true
        accessibilityTraits = .button
        accessibilityLabel = "Arrow keys"
        accessibilityHint = "Drag towards an arrow, or use the actions"
        accessibilityCustomActions = Self.arrows.map { a in
            UIAccessibilityCustomAction(name: a.name) { [weak self] _ in
                self?.onArrow?(a.usage, true)
                return true
            }
        }
    }

    required init?(coder: NSCoder) { fatalError() }

    override func layoutSubviews() {
        super.layoutSubviews()
        icon.frame = bounds
        guide.center = CGPoint(x: bounds.midX, y: -guide.bounds.height / 2 - 10)
    }

    override func willMove(toWindow newWindow: UIWindow?) {
        super.willMove(toWindow: newWindow)
        if newWindow == nil { finish() }
    }

    override func beginTracking(_ touch: UITouch, with event: UIEvent?) -> Bool {
        start = touch.location(in: self)
        fired = false
        guide.isHidden = false
        backgroundColor = UIColor(white: 0.4, alpha: 1)
        return true
    }

    override func continueTracking(_ touch: UITouch, with event: UIEvent?) -> Bool {
        let p = touch.location(in: self)
        let dx = p.x - start.x, dy = p.y - start.y
        if hypot(dx, dy) < 12 {
            point(to: nil) // back in the middle: stop repeating
        } else if abs(abs(dx) - abs(dy)) > 4 || current == nil { // not flickering on a diagonal
            point(to: abs(dx) > abs(dy) ? (dx < 0 ? HID.left : HID.right) : (dy < 0 ? HID.up : HID.down))
        }
        return true
    }

    override func endTracking(_ touch: UITouch?, with event: UIEvent?) { finish() }
    override func cancelTracking(with event: UIEvent?) { finish() }

    private func finish() {
        point(to: nil)
        guide.isHidden = true
        backgroundColor = KeyBar.keyColor
    }

    private func point(to usage: UInt16?) {
        guard usage != current else { return }
        current = usage
        timer?.invalidate()
        timer = nil
        for (u, v) in guideArrows { v.backgroundColor = u == usage ? .systemBlue : .clear }
        guard usage != nil else { return }
        fire()
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        timer = Timer.scheduledTimer(withTimeInterval: 0.4, repeats: false) { [weak self] _ in
            self?.timer = Timer.scheduledTimer(withTimeInterval: 1.0 / 14, repeats: true) { [weak self] _ in self?.fire() }
        }
    }

    private func fire() {
        guard let current else { return }
        onArrow?(current, !fired)
        fired = true
    }
}
