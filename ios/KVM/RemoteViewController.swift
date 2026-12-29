import AVFoundation
import Combine
import GameController
import UIKit

/// Full-screen control of a computer: its screen (optional), touches as a trackpad or as
/// direct touch on the picture, the on-screen or a hardware keyboard, and a mouse or
/// trackpad attached to an iPad (pointer locked, raw deltas).
///
/// Trackpad gestures: drag moves the pointer, tap clicks, two-finger tap right-clicks,
/// two-finger drag scrolls (with momentum), touch and hold then drag drags.
/// Touch gestures: tap clicks where you tap, drag drags from there, touch and hold
/// right-clicks, two-finger drag scrolls.
/// Both, with the screen shown: pinch zooms the picture, and two-finger drag pans it while
/// zoomed. Without the screen, and on an iPad trackpad, pinch zooms and two fingers turning
/// rotate (real trackpad gestures on the computer). On the screen, three fingers swiping up
/// show Mission Control, down App Exposé, left and right switch Spaces.
/// An iPad trackpad or mouse moves the computer's pointer by raw deltas while iPadOS locks
/// the pointer to the app; otherwise the iPad's pointer points at the picture directly.
///
/// With several displays, the pointer stays on the one shown; pushing it past the left or
/// right edge switches to the display next to it.
final class RemoteViewController: UIViewController {
    enum TouchMode: String {
        case trackpad, touch
    }

    private let model: AppModel
    private var core: Core? { model.core }
    private let videoView = VideoView()
    private let status = UILabel()
    private let info = UILabel()
    private let keyboard = KeyboardInputView()
    private let bar = UIStackView()
    /// Scrolls the bar's buttons sideways when they don't fit (an iPhone); the collapse
    /// button stays put next to it.
    private let barScroller = ButtonScroller()
    private let barBackground = UIVisualEffectView(effect: UIBlurEffect(style: .systemThinMaterialDark))
    private var barButtons: [UIView] = []
    private let displayButton = UIButton(type: .system)
    private let resolutionButton = UIButton(type: .system)
    private var cancellables: Set<AnyCancellable> = []
    private var frames = VideoFrames()
    private var requestedSize: CGSize?
    /// The computer's pointer, drawn over the picture when it sends it apart from it, and
    /// moved by this device's own motion right away.
    private var cursor = RemoteCursor()

    private var screenOn = Prefs.screenOn
    /// How the computer's display follows this screen: not at all, its main display taking
    /// this screen's shape, or an extra display for this screen.
    private var fitHost = Prefs.hostFit
    private let fitButton = UIButton(type: .system)
    private var passwordButton: UIButton?
    private let sendPicker = SendPicker()
    /// The transfer in progress, at the bottom.
    private let transfer = UILabel()
    /// Since when a picture is awaited (asked for, or the link came back), until the first
    /// frame: a stream may take a while to start, or not start at all.
    private var waitingSince: Date?
    private var lastLink = AppModel.LinkState.idle
    private var sound = Prefs.sound
    private var mode = Prefs.touchMode
    private var barCollapsed = false
    /// Where the bar was dragged to: its chevron end and its top, as fractions of the room
    /// it has. Nil is the top right corner. In the left half its buttons open rightwards.
    private var barPosition = Prefs.barPosition
    private var barOnLeft = false
    private var draggingBar = false
    private var barDragStart = CGPoint.zero
    private lazy var barDrag = UIPanGestureRecognizer(target: self, action: #selector(dragBar(_:)))
    private var collapseButton: UIButton?
    private var barTop: NSLayoutConstraint?
    /// The bar's chevron end, from the view's left edge: one for each side it opens from.
    private var barRightEdge: NSLayoutConstraint?
    private var barLeftEdge: NSLayoutConstraint?
    private var barRight: [NSLayoutConstraint] = []
    private var barLeft: [NSLayoutConstraint] = []
    private static let barHeight: CGFloat = 44
    /// Tips waiting to be shown, one after another, and the one on screen.
    private var tipQueue: [Tip] = []
    private weak var tipBubble: UIView?

    // Gestures
    private var last: (point: CGPoint, time: CFTimeInterval)?
    private var motionRemainder = CGPoint.zero
    private var scrollRemainder = CGPoint.zero
    private var dragging = false
    private var momentum: CADisplayLink?
    private var momentumVelocity = CGPoint.zero
    /// Pinch and rotation, sent once past a threshold so scrolling doesn't zoom.
    private var magnifying = false
    private var rotating = false
    private var lastScale: CGFloat = 1
    private var lastRotation: CGFloat = 0
    /// A pinch or rotation happened during this two-finger touch: no scroll momentum after.
    private var transformed = false
    private var together: [UIGestureRecognizer] = []
    /// The fingers' gestures, held off while Apple Pencil draws (the palm rests on the screen).
    private var fingers: [UIGestureRecognizer] = []
    /// Apple Pencil, while near: whether it draws as a pen or, on computers that don't take
    /// one, clicks like a finger in touch mode.
    private var pencil: (asPen: Bool, down: Bool)?
    /// Double-tapping Apple Pencil switched it to the eraser.
    private var erasing = false
    private var pencilAway: DispatchWorkItem?
    private var palmLifted: DispatchWorkItem?
    /// The picture zoomed in on this device: scale and offset (view points) from centered.
    private var zoom: CGFloat = 1
    private var zoomOffset = CGPoint.zero
    /// A finger pinch is zooming the picture rather than the computer.
    private var zooming = false
    private var lastCentroid = CGPoint.zero
    private var pinchTouches = 0
    /// How much of the view the on-screen keyboard covers, from the bottom.
    private var keyboardHeight: CGFloat = 0
    private var laidOutSize = CGSize.zero
    /// Typing on a small screen: the bar is away and the picture is zoomed in on the
    /// computer's pointer. The zoom to go back to afterwards.
    private var typing = false
    private var zoomBeforeTyping: (scale: CGFloat, offset: CGPoint) = (1, .zero)
    private var statusCenter: NSLayoutConstraint!
    /// The zoom the current stream's resolution was asked for.
    private var streamZoom: CGFloat = 1

    // Hardware keyboard and mouse
    private var heldKeys: Set<UInt16> = []
    /// Sticky modifiers held for a hardware key that is down, by its usage.
    private var keyModifiers: [UInt16: [UInt16]] = [:]
    /// Sticky modifiers held for the drag in progress.
    private var dragModifiers: [UInt16] = []
    private var repeatTimer: Timer?
    private var mouseRemainder = CGPoint.zero
    private var lastMouseMove: CFTimeInterval = 0
    private var mouseObservers: [NSObjectProtocol] = []
    /// Briefly not asking for the pointer lock, so iPadOS grants it afresh (`relockPointer`).
    private var relocking = false
    /// A file or photo picker, or the share sheet, is open: a mouse is for it meanwhile.
    private var picking = false
    /// Counts reconnections, so only the latest one's checks run.
    private var relockGeneration = 0

    init(model: AppModel) {
        self.model = model
        super.init(nibName: nil, bundle: nil)
        modalPresentationStyle = .fullScreen
    }

    required init?(coder: NSCoder) { fatalError() }

    override var prefersStatusBarHidden: Bool { true }
    override var prefersHomeIndicatorAutoHidden: Bool { true }
    override var preferredScreenEdgesDeferringSystemGestures: UIRectEdge { .all }
    override var prefersPointerLocked: Bool { !relocking && !picking }
    override var canBecomeFirstResponder: Bool { true }
    override var editingInteractionConfiguration: UIEditingInteractionConfiguration { .none }

    // MARK: Lifecycle

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        view.addSubview(videoView)

        status.textColor = UIColor(white: 0.7, alpha: 1)
        status.font = .preferredFont(forTextStyle: .headline)
        status.textAlignment = .center
        status.numberOfLines = 0
        status.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(status)

        keyboard.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
        keyboard.onText = { [weak self] text in self?.core?.sendText(text) }
        keyboard.onKey = { [weak self] usage, modifiers in self?.press(usage, modifiers: modifiers) }
        keyboard.onHardwareKey = { [weak self] press, down in self?.hardwareKey(press, down: down) ?? false }
        // Back to this controller, which takes hardware keys while the keyboard is away.
        keyboard.onResign = { [weak self] in DispatchQueue.main.async { self?.becomeFirstResponder() } }
        view.addSubview(keyboard)

        setUpBar()
        setUpGestures()
        setUpFiles()
        statusCenter = status.centerYAnchor.constraint(equalTo: view.centerYAnchor)
        NSLayoutConstraint.activate([
            status.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            statusCenter,
            status.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, constant: -48),
        ])

        model.$link.combineLatest(model.$active).receive(on: RunLoop.main).sink { [weak self] link, active in
            guard let self else { return }
            // Back after a reconnection: the computer starts a new stream.
            if link == .connected, lastLink != .connected, lastLink != .stalled, screenOn, requestedSize != nil {
                awaitPicture()
            }
            lastLink = link
            if active == nil {
                dismiss(animated: true)
            } else {
                updateStatus()
            }
            if link != .connected { resetCursor() } // it is sent again on reconnecting
        }.store(in: &cancellables)
        model.$latencyMs.combineLatest(model.$direct).receive(on: RunLoop.main).sink { [weak self] ms, direct in
            var parts: [String] = []
            if let ms { parts.append(String(format: "%.0f ms", ms)) }
            if let direct, !direct { parts.append("relayed") }
            self?.info.text = parts.joined(separator: " · ")
        }.store(in: &cancellables)
        model.textFocus.sink { [weak self] in self?.textFocusChanged($0) }.store(in: &cancellables)
        model.$displays.receive(on: RunLoop.main).sink { [weak self] _ in
            self?.updateDisplayMenu()
            self?.updateResolutionMenu()
        }
            .store(in: &cancellables)
        NotificationCenter.default.publisher(for: UIResponder.keyboardWillChangeFrameNotification)
            .merge(with: NotificationCenter.default.publisher(for: UIResponder.keyboardWillHideNotification))
            .sink { [weak self] note in self?.keyboardMoved(note) }
            .store(in: &cancellables)
    }

    /// The picture moves up out of the keyboard's way, along with it.
    private func keyboardMoved(_ note: Notification) {
        guard let end = note.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect,
              let screen = view.window?.screen else { return }
        let frame = view.convert(end, from: screen.coordinateSpace)
        // Hidden, or floating on an iPad (not across the bottom): nothing to avoid.
        let docked = note.name != UIResponder.keyboardWillHideNotification && frame.maxY >= view.bounds.maxY - 1
        let height = docked ? max(view.bounds.maxY - frame.minY, 0) : 0
        guard height != keyboardHeight else { return }
        keyboardHeight = height
        statusCenter.constant = -height / 2
        if height > 0, keyboard.isFirstResponder { showTip(.keyboard) }
        let duration = note.userInfo?[UIResponder.keyboardAnimationDurationUserInfoKey] as? Double ?? 0.25
        view.setNeedsLayout()
        UIView.animate(withDuration: duration) { self.view.layoutIfNeeded() }
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        UIApplication.shared.isIdleTimerDisabled = true
        becomeFirstResponder()
        setNeedsUpdateOfPrefersPointerLocked()
        startMice()
        if screenOn { startVideo() }
        updateStatus()
        showTip(mode == .touch ? .touch : .trackpad)
        showTip(.bar)
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        UIApplication.shared.isIdleTimerDisabled = false
        stopMice()
        releaseKeys()
        stopMomentum()
        stopVideo()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        // Laid out by bounds and center, which a zoom transform leaves alone; above the
        // on-screen keyboard, so it doesn't cover the picture.
        let wasTyping = typing
        typing = typingFits
        // Zoomed in while typing, the picture's top can come down clear of the camera.
        let top = typing ? view.safeAreaInsets.top : 0
        let area = CGRect(x: 0, y: top, width: view.bounds.width, height: max(view.bounds.height - keyboardHeight - top, 1))
        if typing != wasTyping {
            barBackground.alpha = typing ? 0 : 1 // animates along with the keyboard
            if typing { zoomBeforeTyping = (zoom, zoomOffset) }
        }
        videoView.center = CGPoint(x: area.midX, y: area.midY)
        if videoView.bounds.size != area.size || typing != wasTyping {
            let turned = view.bounds.size != laidOutSize
            videoView.bounds = CGRect(origin: .zero, size: area.size)
            laidOutSize = view.bounds.size
            if turned {
                zoomBeforeTyping = (1, .zero)
                resetZoom()
            }
            if typing, turned || !wasTyping {
                zoomForTyping()
            } else if wasTyping, !typing {
                setZoom(zoomBeforeTyping.scale, offset: zoomBeforeTyping.offset)
                updateStreamZoom()
            } else {
                setZoom(zoom, offset: zoomOffset)
                if typing { followPointer() }
            }
        }
        if !draggingBar { placeBar() }
        // Ask for a stream matching the new shape after a rotation, not for every pixel.
        guard screenOn, let last = requestedSize else { return }
        let now = pixelSize
        if abs(now.width - last.width) / last.width > 0.1 || abs(now.height - last.height) / last.height > 0.1 {
            startVideo()
        }
    }

    private var pixelSize: CGSize {
        let scale = view.window?.screen.scale ?? UIScreen.main.scale
        return CGSize(width: view.bounds.width * scale, height: view.bounds.height * scale)
    }

    private func updateStatus() {
        let name = model.active?.name ?? "the computer"
        let text: String? = switch model.link {
        case .idle, .connecting: "Connecting to \(name)…"
        case .stalled: "Connection to \(name) lost, waiting…"
        case .connected: screenOn ? waitingText(name) : "Use this screen as a trackpad for \(name)"
        }
        status.text = text
        status.isHidden = text == nil
    }

    /// While no picture has come: what to say, more after a while.
    private func waitingText(_ name: String) -> String? {
        guard videoView.videoSize == .zero || waitingSince != nil else { return nil }
        guard let since = waitingSince, Date().timeIntervalSince(since) >= Self.slowPicture else {
            return "Waiting for the screen…"
        }
        return """
            Waiting for the screen…

            \(name) hasn't started sending it. Look on \(name) for a macOS message about \
            recording the screen; it keeps trying meanwhile.
            """
    }

    private static let slowPicture: TimeInterval = 8

    private func awaitPicture() {
        if waitingSince == nil { waitingSince = Date() }
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.slowPicture + 0.1) { [weak self] in
            self?.updateStatus()
        }
    }

    // MARK: Screen

    private func startVideo() {
        // A new stream only when the picture isn't there yet: a change of size or
        // quality keeps the current one going.
        if videoView.videoSize == .zero { awaitPicture() }
        requestedSize = pixelSize
        // Zoomed in, more pixels than the screen has keep the picture sharp (the computer
        // sends at most its display's own resolution). A fitted computer takes only this
        // screen's shape, so zooming still finds more pixels there; an extra display is
        // exactly this screen's size, so zooming doesn't resize it.
        let zoom = fitHost == .extend ? 1 : streamZoom
        let size = CGSize(width: pixelSize.width * zoom, height: pixelSize.height * zoom)
        var params = Prefs.videoQuality.params(maxSize: size)
        params.fitHost = fitHost
        params.textSize = Prefs.textSize
        params.hevc = VideoFrames.decodesHEVC
        params.audio = sound
        params.textFocus = Prefs.autoKeyboard
        model.view(params) { [weak self] data in
            DispatchQueue.main.async { self?.enqueue(data) }
        } cursor: { [weak self] change in
            DispatchQueue.main.async { self?.cursorChanged(change) }
        }
    }

    /// Whether this device's motion moves the computer's pointer.
    private var controlling: Bool { model.link == .connected && !Prefs.viewOnly }

    private func cursorChanged(_ change: RemoteCursorChange) {
        guard screenOn, requestedSize != nil else { return }
        cursor.controlling = controlling
        switch change {
        case .position(let p):
            cursor.update(p)
            if cursor.controlling, p.visible, let position = cursor.position { model.pointerReported(at: position) }
        case .image(let image):
            cursor.setImage(image)
        }
        videoView.cursor = cursor
    }

    private func resetCursor() {
        cursor.reset()
        videoView.cursor = cursor
    }

    private func stopVideo() {
        requestedSize = nil
        waitingSince = nil
        model.stopViewing()
        frames.reset()
        resetCursor()
        videoView.renderer.flush(removingDisplayedImage: true, completionHandler: nil)
        videoView.videoSize = .zero
        resetZoom()
    }

    /// Zoom the picture to `scale`, shifted by `offset`, keeping the screen covered.
    private func setZoom(_ scale: CGFloat, offset: CGPoint) {
        let z = min(max(scale, 1), 5)
        let r = videoView.pictureRect
        let maxX = max(0, (r.width * z - videoView.bounds.width) / 2)
        let maxY = max(0, (r.height * z - videoView.bounds.height) / 2)
        zoom = z
        zoomOffset = CGPoint(x: min(max(offset.x, -maxX), maxX), y: min(max(offset.y, -maxY), maxY))
        videoView.transform = CGAffineTransform(translationX: zoomOffset.x, y: zoomOffset.y).scaledBy(x: z, y: z)
    }

    /// Back to the whole picture; the next stream request is for the screen's size again.
    private func resetZoom() {
        zooming = false
        streamZoom = 1
        setZoom(1, offset: .zero)
    }

    /// Whether to make room for typing: the on-screen keyboard is up (not just the key bar,
    /// with a hardware keyboard) in a window the size of an iPhone, either way up.
    private var typingFits: Bool {
        keyboardHeight > 150 && keyboard.isFirstResponder
            && (view.bounds.width < KeyBar.compactWidth || view.bounds.height < 500)
    }

    /// Zooms in on the computer's pointer: enough to cover the space above the keyboard, and
    /// for text to be readable (a point of the computer's at least 0.65 of one here).
    private func zoomForTyping() {
        let r = videoView.pictureRect
        guard screenOn, r.width > 0, r.height > 0, let p = model.pointer else { return }
        let cover = max(videoView.bounds.width / r.width, videoView.bounds.height / r.height)
        let readable = (model.shownDisplay?.bounds?.width ?? 0) * 0.65 / r.width
        let scale = min(max(zoom, cover, readable), 5)
        setZoom(scale, offset: CGPoint(x: (0.5 - p.x) * r.width * scale, y: (0.5 - p.y) * r.height * scale))
        updateStreamZoom()
    }

    /// While typing, pans the picture just enough to keep the computer's pointer away from
    /// its edges.
    private func followPointer() {
        guard typing, zoom > 1, let p = model.pointer else { return }
        let r = videoView.pictureRect
        let x = (p.x - 0.5) * r.width * zoom + zoomOffset.x, y = (p.y - 0.5) * r.height * zoom + zoomOffset.y
        let maxX = videoView.bounds.width * 0.3, maxY = videoView.bounds.height * 0.3
        let dx = x - min(max(x, -maxX), maxX), dy = y - min(max(y, -maxY), maxY)
        if dx != 0 || dy != 0 { setZoom(zoom, offset: CGPoint(x: zoomOffset.x - dx, y: zoomOffset.y - dy)) }
    }

    /// Relative motion, from a finger or a mouse.
    private func movePointer(_ dx: CGFloat, _ dy: CGFloat) {
        guard dx != 0 || dy != 0 else { return }
        model.movePointer(dx: Int64(dx), dy: Int64(dy))
        if cursor.isActive {
            cursor.controlling = controlling
            cursor.moved(dx: Double(Int64(dx)), dy: Double(Int64(dy)))
            videoView.cursor = cursor
        }
        followPointer()
    }

    /// After a pinch: ask for a stream to match the zoom, when it changed enough to matter.
    private func updateStreamZoom() {
        guard fitHost != .extend else { return }
        guard abs(zoom / streamZoom - 1) > 0.15 || (zoom == 1 && streamZoom != 1) else { return }
        streamZoom = zoom
        if screenOn, requestedSize != nil { startVideo() }
    }

    private func enqueue(_ frame: Data) {
        guard screenOn else { return }
        let renderer = videoView.renderer
        if renderer.status == .failed {
            renderer.flush()
            frames.reset()
            model.restartVideo()
            return
        }
        guard let (sample, newFormat) = frames.sample(from: frame), let format = frames.format else { return }
        if newFormat {
            let dims = CMVideoFormatDescriptionGetDimensions(format)
            let size = CGSize(width: CGFloat(dims.width), height: CGFloat(dims.height))
            // Another display or shape, not just a sharper stream: start from the whole picture.
            let old = videoView.videoSize
            var reshaped = false
            if old.height == 0 { showTip(.screen) }
            if old.height == 0 || abs(size.width / size.height - old.width / old.height) > 0.01 {
                let wasZoomed = streamZoom != 1
                resetZoom()
                if wasZoomed { startVideo() }
                reshaped = true
            }
            videoView.videoSize = size
            if reshaped, typing {
                zoomBeforeTyping = (1, .zero)
                zoomForTyping()
            }
            updateStatus()
        }
        renderer.enqueue(sample)
        if waitingSince != nil {
            waitingSince = nil
            updateStatus()
        }
    }

    /// `p` (view coordinates) as a fraction of the picture, or nil without one.
    private func fraction(at p: CGPoint) -> CGPoint? {
        let r = videoView.pictureRect
        guard screenOn, r.width > 0, r.height > 0 else { return nil }
        return CGPoint(x: min(max((p.x - r.minX) / r.width, 0), 1), y: min(max((p.y - r.minY) / r.height, 0), 1))
    }

    private var touchMode: Bool { mode == .touch && videoView.videoSize != .zero && screenOn }

    // MARK: Bar

    private func setUpBar() {
        func button(_ symbol: String, _ label: String, action: @escaping () -> Void) -> UIButton {
            var config = UIButton.Configuration.plain()
            config.image = UIImage(systemName: symbol)
            config.baseForegroundColor = .white
            config.contentInsets = NSDirectionalEdgeInsets(top: 8, leading: 8, bottom: 8, trailing: 8)
            let b = UIButton(configuration: config, primaryAction: UIAction { _ in action() })
            b.accessibilityLabel = label
            return b
        }
        let close = button("xmark", "Disconnect") { [weak self] in self?.model.disconnect() }
        let keys = button("keyboard", "Keyboard") { [weak self] in self?.toggleKeyboard() }
        let modeButton = button(mode == .touch ? "hand.point.up.left" : "rectangle.and.hand.point.up.left", "Touch mode") {}
        modeButton.addAction(UIAction { [weak self, weak modeButton] _ in
            guard let self else { return }
            mode = mode == .touch ? .trackpad : .touch
            Prefs.touchMode = mode
            modeButton?.configuration?.image = UIImage(systemName: mode == .touch ? "hand.point.up.left" : "rectangle.and.hand.point.up.left")
            if !showTip(mode == .touch ? .touch : .trackpad) {
                showHint(mode == .touch ? "Touch: tap where you want to click" : "Trackpad: drag to move the pointer")
            }
        }, for: .primaryActionTriggered)
        let screen = button(screenOn ? "display" : "rectangle.dashed", "Show screen") {}
        screen.addAction(UIAction { [weak self, weak screen] _ in
            guard let self else { return }
            screenOn.toggle()
            Prefs.screenOn = screenOn
            screen?.configuration?.image = UIImage(systemName: screenOn ? "display" : "rectangle.dashed")
            if screenOn { startVideo() } else { stopVideo() }
            updateDisplayMenu()
            updateResolutionMenu()
            updateStatus()
        }, for: .primaryActionTriggered)
        var fitConfig = UIButton.Configuration.plain()
        fitConfig.baseForegroundColor = .white
        fitConfig.contentInsets = NSDirectionalEdgeInsets(top: 8, leading: 8, bottom: 8, trailing: 8)
        fitButton.configuration = fitConfig
        fitButton.showsMenuAsPrimaryAction = true
        fitButton.accessibilityLabel = "Computer's screen"
        updateFitMenu()
        let soundButton = button(sound ? "speaker.wave.2" : "speaker.slash", "Sound") {}
        soundButton.addAction(UIAction { [weak self, weak soundButton] _ in
            guard let self else { return }
            sound.toggle()
            Prefs.sound = sound
            soundButton?.configuration?.image = UIImage(systemName: sound ? "speaker.wave.2" : "speaker.slash")
            showHint(sound ? "Playing the computer's sound" : "Sound off")
            if !sound { model.stopAudio() }
            if screenOn { startVideo() }
        }, for: .primaryActionTriggered)
        let viewOnlyButton = button(Prefs.viewOnly ? "eye.fill" : "eye", "View only") {}
        viewOnlyButton.addAction(UIAction { [weak self, weak viewOnlyButton] _ in
            guard let self else { return }
            let on = !Prefs.viewOnly
            model.setViewOnly(on)
            viewOnlyButton?.configuration?.image = UIImage(systemName: on ? "eye.fill" : "eye")
            if on { keyboard.resignFirstResponder() }
            showHint(on ? "View only: touches and keys don't reach the computer" : "Controlling the computer again")
        }, for: .primaryActionTriggered)
        let micButton = button(Prefs.sendMicrophone ? "mic" : "mic.slash", "Microphone") {}
        micButton.addAction(UIAction { [weak self, weak micButton] _ in
            guard let self else { return }
            let on = !Prefs.sendMicrophone
            model.setMicrophone(on)
            micButton?.configuration?.image = UIImage(systemName: on ? "mic" : "mic.slash")
            showHint(on ? "Your microphone goes to the computer as \"KVM Microphone\"" : "Microphone off")
        }, for: .primaryActionTriggered)
        let clipboard = button("doc.on.clipboard", "Send clipboard") { [weak self] in
            self?.model.sendClipboard()
            self?.showHint("Clipboard sent: paste it on the computer")
        }
        let password = button("key", "Type password") { [weak self] in self?.typePassword() }
        passwordButton = password
        updatePasswordMenu()
        let filesButton = button("folder", "Files") {}
        // Made afresh each time it opens, for the files received.
        filesButton.menu = UIMenu(children: [UIDeferredMenuElement.uncached { [weak self] done in done(self?.fileItems() ?? []) }])
        filesButton.showsMenuAsPrimaryAction = true
        var displayConfig = UIButton.Configuration.plain()
        displayConfig.image = UIImage(systemName: "rectangle.on.rectangle")
        displayConfig.baseForegroundColor = .white
        displayConfig.contentInsets = NSDirectionalEdgeInsets(top: 8, leading: 8, bottom: 8, trailing: 8)
        displayButton.configuration = displayConfig
        displayButton.showsMenuAsPrimaryAction = true
        displayButton.accessibilityLabel = "Display"
        displayButton.isHidden = true
        var resolutionConfig = displayConfig
        resolutionConfig.image = UIImage(systemName: "textformat.size")
        resolutionButton.configuration = resolutionConfig
        resolutionButton.showsMenuAsPrimaryAction = true
        resolutionButton.accessibilityLabel = "Resolution"
        updateResolutionMenu()
        info.font = .monospacedDigitSystemFont(ofSize: 12, weight: .regular)
        info.textColor = .lightGray
        let collapse = button("chevron.right", "Hide controls") {}
        collapse.addAction(UIAction { [weak self, weak collapse] _ in
            guard let self else { return }
            barCollapsed.toggle()
            barScroller.setContentOffset(.zero, animated: false)
            UIView.animate(withDuration: 0.2) {
                self.barButtons.forEach { $0.isHidden = self.barCollapsed }
                if !self.barCollapsed {
                    self.updateDisplayMenu()
                    self.updateResolutionMenu()
                }
            }
            collapse?.configuration?.image = UIImage(systemName: chevronName)
        }, for: .primaryActionTriggered)
        collapseButton = collapse

        // Mac actions that need three trackpad fingers, which iPadOS keeps for itself.
        let actions: [(title: String, symbol: String, run: () -> Void)] = [
            ("Previous Space", "arrow.left.square", { [weak self] in self?.switchSpace(left: true) }),
            ("Mission Control", "rectangle.3.group", { [weak self] in self?.missionControl() }),
            ("App Exposé", "rectangle.stack", { [weak self] in self?.appExpose() }),
            ("Next Space", "arrow.right.square", { [weak self] in self?.switchSpace(left: false) }),
        ]
        func tipSection(_ title: String, _ tips: [Tip]) -> UIMenu {
            UIMenu(title: title, options: .displayInline, children: tips.map { tip in
                UIAction(title: tip.title, image: UIImage(systemName: tip.symbol)) { [weak self] _ in self?.showTip(tip, again: true) }
            })
        }
        let tips = UIMenu(title: "Tips", children: [tipSection("How to use it", Tip.basics), tipSection("What the buttons do", Tip.buttons)])
        let help = button("lightbulb", "Tips") {}
        help.menu = tips
        help.preferredMenuElementOrder = .fixed // the basics first, wherever the bar is
        help.showsMenuAsPrimaryAction = true
        let macButtons = actions.map { button($0.symbol, $0.title, action: $0.run) } + [help]

        barButtons = [close, keys, modeButton, screen, viewOnlyButton, fitButton, resolutionButton, soundButton, micButton, displayButton, clipboard, filesButton, password] + macButtons + [info]
        bar.addArrangedSubviews(barButtons)
        bar.axis = .horizontal
        bar.alignment = .center
        bar.spacing = 2
        bar.isLayoutMarginsRelativeArrangement = true
        bar.directionalLayoutMargins = NSDirectionalEdgeInsets(top: 0, leading: 6, bottom: 0, trailing: 2)
        bar.translatesAutoresizingMaskIntoConstraints = false
        barScroller.showsHorizontalScrollIndicator = false
        barScroller.alwaysBounceHorizontal = false
        barScroller.translatesAutoresizingMaskIntoConstraints = false
        barScroller.addSubview(bar)
        collapse.translatesAutoresizingMaskIntoConstraints = false
        barBackground.translatesAutoresizingMaskIntoConstraints = false
        barBackground.layer.cornerRadius = 22
        barBackground.clipsToBounds = true
        barBackground.contentView.addSubview(barScroller)
        barBackground.contentView.addSubview(collapse)
        view.addSubview(barBackground)
        // As wide as the buttons, until that would run past the screen's leading edge. Below
        // the buttons' compression resistance, so on a narrow screen they keep their size and
        // scroll rather than being squeezed into the space.
        let fitContent = barScroller.widthAnchor.constraint(equalTo: bar.widthAnchor)
        fitContent.priority = .defaultHigh - 1
        NSLayoutConstraint.activate([
            bar.leadingAnchor.constraint(equalTo: barScroller.contentLayoutGuide.leadingAnchor),
            bar.trailingAnchor.constraint(equalTo: barScroller.contentLayoutGuide.trailingAnchor),
            bar.topAnchor.constraint(equalTo: barScroller.contentLayoutGuide.topAnchor),
            bar.bottomAnchor.constraint(equalTo: barScroller.contentLayoutGuide.bottomAnchor),
            bar.heightAnchor.constraint(equalTo: barScroller.frameLayoutGuide.heightAnchor),
            fitContent,
            barScroller.topAnchor.constraint(equalTo: barBackground.contentView.topAnchor),
            barScroller.bottomAnchor.constraint(equalTo: barBackground.contentView.bottomAnchor),
            barScroller.heightAnchor.constraint(equalToConstant: Self.barHeight),
            collapse.centerYAnchor.constraint(equalTo: barBackground.contentView.centerYAnchor),
        ])
        // The chevron at the end the bar is held by, the buttons growing away from it.
        let content = barBackground.contentView
        let safe = view.safeAreaLayoutGuide
        let top = barBackground.topAnchor.constraint(equalTo: view.topAnchor)
        let rightEdge = barBackground.rightAnchor.constraint(equalTo: view.leftAnchor)
        let leftEdge = barBackground.leftAnchor.constraint(equalTo: view.leftAnchor)
        barRight = [
            rightEdge,
            barBackground.leftAnchor.constraint(greaterThanOrEqualTo: safe.leftAnchor, constant: 8),
            barScroller.leftAnchor.constraint(equalTo: content.leftAnchor),
            collapse.leftAnchor.constraint(equalTo: barScroller.rightAnchor),
            collapse.rightAnchor.constraint(equalTo: content.rightAnchor, constant: -2),
        ]
        barLeft = [
            leftEdge,
            barBackground.rightAnchor.constraint(lessThanOrEqualTo: safe.rightAnchor, constant: -8),
            collapse.leftAnchor.constraint(equalTo: content.leftAnchor, constant: 2),
            barScroller.leftAnchor.constraint(equalTo: collapse.rightAnchor),
            barScroller.rightAnchor.constraint(equalTo: content.rightAnchor),
        ]
        (barTop, barRightEdge, barLeftEdge) = (top, rightEdge, leftEdge)
        top.isActive = true
        NSLayoutConstraint.activate(barRight)
        barDrag.delegate = self
        barBackground.addGestureRecognizer(barDrag)
        // A sideways swipe over buttons that don't fit scrolls them; anything else moves the bar.
        barScroller.panGestureRecognizer.require(toFail: barDrag)
    }

    // MARK: Password

    /// Types the computer's saved password and Return, after Face ID; the first time, asks
    /// for the password to save. It is typed wherever the computer's cursor is, so this is
    /// for when its screen shows the password field.
    private func typePassword() {
        guard let computer = model.active else { return }
        guard !Prefs.viewOnly else {
            showHint("View only: turn it off to type the password")
            return
        }
        guard SavedPassword.exists(for: computer.id) else {
            askPassword(for: computer)
            return
        }
        SavedPassword.read(for: computer.id, reason: "Type the password on \(computer.name)") { [weak self] result in
            guard let self, model.active?.id == computer.id else { return }
            switch result {
            case .success(let password):
                guard model.link == .connected, !Prefs.viewOnly else {
                    showHint("Not connected: the password wasn't typed")
                    return
                }
                core?.sendText(password + "\n")
                showHint("Password typed")
            case .failure(.cancelled):
                break
            case .failure:
                // Gone with a change of the enrolled faces or fingers: ask for it again.
                SavedPassword.delete(for: computer.id)
                updatePasswordMenu()
                showHint("The saved password is no longer available: tap again to save it")
            }
        }
    }

    private func askPassword(for computer: Computer) {
        guard SavedPassword.available else {
            let alert = UIAlertController(
                title: "Face ID or Touch ID is needed",
                message: "Set it up in Settings, and allow it for KVM, to keep a computer's password on this device.",
                preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: "OK", style: .cancel))
            present(alert, animated: true)
            return
        }
        let alert = UIAlertController(
            title: "Password of \(computer.name)",
            message: """
                KVM keeps it on this device, behind Face ID or Touch ID, and types it on \(computer.name) \
                followed by Return when you tap the key button. Tap it only when \(computer.name) shows \
                its password field: it is typed wherever the cursor is.
                """,
            preferredStyle: .alert)
        alert.addTextField {
            $0.isSecureTextEntry = true
            $0.placeholder = "Password"
            $0.textContentType = .password
        }
        alert.addAction(UIAlertAction(title: "Cancel", style: .cancel))
        alert.addAction(UIAlertAction(title: "Save", style: .default) { [weak self, weak alert] _ in
            guard let self, let password = alert?.textFields?.first?.text, !password.isEmpty else { return }
            do {
                try SavedPassword.save(password, for: computer.id)
                updatePasswordMenu()
                showHint("Saved: tap the key to type it")
            } catch {
                showHint("The password couldn't be saved")
            }
        })
        present(alert, animated: true)
    }

    /// Touch and hold the key button: type a password from the password manager, change or
    /// forget the saved one.
    private func updatePasswordMenu() {
        guard let button = passwordButton, let computer = model.active else { return }
        let saved = SavedPassword.exists(for: computer.id)
        button.configuration?.image = UIImage(systemName: saved ? "key.fill" : "key")
        var items: [UIMenuElement] = [
            UIAction(title: "Type from Password Manager…", image: UIImage(systemName: "person.badge.key")) { [weak self] _ in
                self?.typeFromPasswordManager()
            },
        ]
        if saved {
            items += [
                UIAction(title: "Change Password…", image: UIImage(systemName: "pencil")) { [weak self] _ in
                    self?.askPassword(for: computer)
                },
                UIAction(title: "Forget Password", image: UIImage(systemName: "trash"), attributes: .destructive) { [weak self] _ in
                    SavedPassword.delete(for: computer.id)
                    self?.updatePasswordMenu()
                    self?.showHint("Password forgotten")
                },
            ]
        }
        button.menu = UIMenu(children: items)
    }

    /// Fills a user name and password from iOS AutoFill (iCloud Keychain, Bitwarden, any
    /// password manager set up for it) and types them on the computer. Nothing is kept here
    /// and nothing goes through the clipboard: the fields go with the alert.
    private func typeFromPasswordManager() {
        guard let computer = model.active else { return }
        guard !Prefs.viewOnly else {
            showHint("View only: turn it off to type a password")
            return
        }
        let alert = UIAlertController(
            title: "Type on \(computer.name)",
            message: """
                Tap a field, then pick the login above the keyboard (Passwords… to search). \
                It is typed where \(computer.name)'s cursor is, followed by Return.
                """,
            preferredStyle: .alert)
        alert.addTextField {
            $0.placeholder = "User name (optional)"
            $0.textContentType = .username
            $0.autocapitalizationType = .none
            $0.autocorrectionType = .no
        }
        alert.addTextField {
            $0.placeholder = "Password"
            $0.isSecureTextEntry = true
            $0.textContentType = .password
        }
        alert.addAction(UIAlertAction(title: "Cancel", style: .cancel))
        let send = { [weak self, weak alert] (withUser: Bool) in
            guard let self, let fields = alert?.textFields, fields.count == 2 else { return }
            let user = fields[0].text ?? "", password = fields[1].text ?? ""
            guard !password.isEmpty else { return }
            guard model.active?.id == computer.id, model.link == .connected, !Prefs.viewOnly else {
                showHint("Not connected: nothing was typed")
                return
            }
            // Tab from the user name field to the password field, as on any login form.
            core?.sendText((withUser && !user.isEmpty ? user + "\t" : "") + password + "\n")
            showHint(withUser && !user.isEmpty ? "User name and password typed" : "Password typed")
        }
        alert.addAction(UIAlertAction(title: "Type Password", style: .default) { _ in send(false) })
        alert.addAction(UIAlertAction(title: "Type User Name and Password", style: .default) { _ in send(true) })
        present(alert, animated: true)
    }

    // MARK: Files

    private func setUpFiles() {
        transfer.textColor = .white
        transfer.font = .monospacedDigitSystemFont(ofSize: 13, weight: .medium)
        transfer.textAlignment = .center
        transfer.lineBreakMode = .byTruncatingMiddle
        transfer.backgroundColor = UIColor(white: 0.15, alpha: 0.9)
        transfer.layer.cornerRadius = 10
        transfer.clipsToBounds = true
        transfer.isHidden = true
        transfer.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(transfer)
        NSLayoutConstraint.activate([
            transfer.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 12),
            transfer.bottomAnchor.constraint(equalTo: view.keyboardLayoutGuide.topAnchor, constant: -8),
            transfer.heightAnchor.constraint(equalToConstant: 28),
            transfer.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, multiplier: 0.8),
        ])
        guard let files = model.files else { return }
        files.objectWillChange.receive(on: RunLoop.main).sink { [weak self] in self?.showTransfer(files.summary) }
            .store(in: &cancellables)
        files.notices.receive(on: RunLoop.main).sink { [weak self] notice in
            guard let self else { return }
            switch notice {
            case .sent(let name): showHint("\(name) sent")
            case .received(let items):
                showHint("Received \(items.count == 1 ? items[0].lastPathComponent : "\(items.count) items"): in the folder button")
            case .failed(let message): tellFileProblem(message)
            }
        }.store(in: &cancellables)
        sendPicker.onPreparing = { [weak self] in self?.showTransfer("Reading the files…") }
        sendPicker.onPicked = { [weak self] folder in
            guard let self else { return }
            showTransfer(files.summary)
            if let folder { files.send(contentsOf: folder) }
        }
    }

    private func showTransfer(_ text: String?) {
        transfer.isHidden = text == nil
        transfer.text = text.map { "   \($0)   " }
    }

    private func tellFileProblem(_ message: String) {
        guard view.window != nil, presentedViewController == nil else {
            showHint(message)
            return
        }
        let alert = UIAlertController(title: "Files", message: message, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "OK", style: .cancel))
        present(alert, animated: true)
    }

    private func fileItems() -> [UIMenuElement] {
        let name = model.active?.name ?? "the computer"
        let connected = model.link == .connected
        let attributes: UIMenuElement.Attributes = connected ? [] : .disabled
        let send = UIMenu(title: "Send to \(name)", options: .displayInline, children: [
            UIAction(title: "Photos and Videos…", image: UIImage(systemName: "photo.on.rectangle"), attributes: attributes) { [weak self] _ in
                guard let self else { return }
                pick(sendPicker.photos())
            },
            UIAction(title: "Files…", image: UIImage(systemName: "doc"), attributes: attributes) { [weak self] _ in
                guard let self else { return }
                pick(sendPicker.files())
            },
        ])
        let received = FileTransfers.received
        let items: [UIMenuElement] = received.isEmpty
            ? [UIAction(title: "Nothing yet", attributes: .disabled) { _ in }]
            : received.prefix(8).map { url in
                UIAction(title: url.lastPathComponent, image: UIImage(systemName: url.hasDirectoryPath ? "folder" : "doc")) { [weak self] _ in
                    self?.share(url)
                }
            }
        return [send, UIMenu(title: "Received (Files app > KVM)", options: .displayInline, children: items)]
    }

    private func pick(_ picker: UIViewController) {
        keyboard.resignFirstResponder()
        picking = true
        setNeedsUpdateOfPrefersPointerLocked()
        present(picker, animated: true) { [weak self] in self?.lockPointerOnceClosed() }
    }

    /// The system's sheets don't all say when they close.
    private func lockPointerOnceClosed() {
        guard presentedViewController == nil else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in self?.lockPointerOnceClosed() }
            return
        }
        picking = false
        setNeedsUpdateOfPrefersPointerLocked()
    }

    /// Opens a received file in another app, saves it to Photos, and so on.
    private func share(_ url: URL) {
        let sheet = UIActivityViewController(activityItems: [url], applicationActivities: nil)
        sheet.popoverPresentationController?.sourceView = view
        sheet.popoverPresentationController?.sourceRect = barBackground.frame
        pick(sheet)
    }

    // MARK: Moving the bar

    /// Points at the buttons' hiding place: the end the bar is held by.
    private var chevronName: String { barCollapsed != barOnLeft ? "chevron.left" : "chevron.right" }

    /// Where the bar may be: inside the safe area and, to stay in reach, above the keyboard.
    private func barArea(aboveKeyboard: Bool) -> CGRect {
        var area = view.safeAreaLayoutGuide.layoutFrame.insetBy(dx: 8, dy: 8)
        if aboveKeyboard, keyboardHeight > 0 {
            area.size.height = min(area.maxY, view.bounds.height - keyboardHeight - 8) - area.minY
        }
        area.size.width = max(area.width, 1)
        area.size.height = max(area.height, Self.barHeight)
        return area
    }

    /// Puts the bar where it was last dragged to, for the view's size now.
    private func placeBar() {
        let area = barArea(aboveKeyboard: false)
        let position = barPosition ?? CGPoint(x: 1, y: 0)
        setBar(edge: area.minX + position.x * area.width,
               top: area.minY + position.y * (area.height - Self.barHeight),
               onLeft: position.x < 0.5)
    }

    /// The bar with its chevron end at `edge` and its top at `top`, kept on screen.
    private func setBar(edge: CGFloat, top: CGFloat, onLeft: Bool) {
        if onLeft != barOnLeft {
            NSLayoutConstraint.deactivate(barOnLeft ? barLeft : barRight)
            barOnLeft = onLeft
            NSLayoutConstraint.activate(onLeft ? barLeft : barRight)
            bar.directionalLayoutMargins = NSDirectionalEdgeInsets(top: 0, leading: onLeft ? 2 : 6, bottom: 0, trailing: onLeft ? 6 : 2)
            collapseButton?.configuration?.image = UIImage(systemName: chevronName)
        }
        let area = barArea(aboveKeyboard: true)
        let room = Self.barHeight // for the chevron, at least
        let x = onLeft ? min(max(edge, area.minX), max(area.maxX - room, area.minX))
                       : max(min(edge, area.maxX), min(area.minX + room, area.maxX))
        let y = min(max(top, area.minY), max(area.maxY - Self.barHeight, area.minY))
        let edgeConstraint = onLeft ? barLeftEdge : barRightEdge
        if edgeConstraint?.constant != x { edgeConstraint?.constant = x }
        if barTop?.constant != y { barTop?.constant = y }
    }

    @objc private func dragBar(_ g: UIPanGestureRecognizer) {
        switch g.state {
        case .began:
            draggingBar = true
            let frame = barBackground.frame
            barDragStart = CGPoint(x: barOnLeft ? frame.minX : frame.maxX, y: frame.minY)
        case .changed:
            let moved = g.translation(in: view)
            setBar(edge: barDragStart.x + moved.x, top: barDragStart.y + moved.y, onLeft: barOnLeft)
        case .ended, .cancelled, .failed:
            guard draggingBar else { return }
            draggingBar = false
            // The chevron stays where it was let go; the buttons open towards the far side.
            let area = barArea(aboveKeyboard: false)
            let frame = barBackground.frame
            let half = Self.barHeight / 2
            let chevron = barOnLeft ? frame.minX + half : frame.maxX - half
            let edge = chevron < area.midX ? min(chevron - half, area.midX - 1) : max(chevron + half, area.midX)
            let position = CGPoint(x: min(max((edge - area.minX) / area.width, 0), 1),
                                   y: min(max((frame.minY - area.minY) / max(area.height - Self.barHeight, 1), 0), 1))
            barPosition = position
            Prefs.barPosition = position
            UIView.animate(withDuration: 0.2) {
                self.placeBar()
                self.view.layoutIfNeeded()
            }
        default:
            break
        }
    }

    private func updateFitMenu() {
        let choices: [(HostFit, String, String)] = [
            (.off, "Keep its resolution", "aspectratio"),
            (.shape, "Fit it to this screen", "aspectratio.fill"),
            (.extend, "Use this as an extra screen", "rectangle.on.rectangle.angled"),
        ]
        fitButton.configuration?.image = UIImage(systemName: choices.first { $0.0 == fitHost }?.2 ?? "aspectratio")
        fitButton.menu = UIMenu(title: "Computer's screen", children: choices.map { choice in
            UIAction(title: choice.1, image: UIImage(systemName: choice.2), state: choice.0 == fitHost ? .on : .off) { [weak self] _ in
                guard let self, fitHost != choice.0 else { return }
                fitHost = choice.0
                Prefs.hostFit = fitHost
                updateFitMenu()
                switch fitHost {
                case .off: showHint("The computer keeps its own resolution")
                case .extend: showHint("A new screen for the computer: drag windows onto it")
                default: showHint("The computer's screen takes this screen's shape")
                }
                if screenOn {
                    resetZoom()
                    startVideo()
                }
            }
        })
    }

    /// The resolutions the computer's main display can have while shown here, as it says
    /// they are now. Hidden for computers that can't change it (Windows, Linux: no frames).
    private func updateResolutionMenu() {
        let main = model.displays.first(where: \.main)
        resolutionButton.isHidden = barCollapsed || !screenOn || (main != nil && main?.bounds == nil)
        let current = Prefs.textSize
        if let base = TextSize.defaultResolution(of: main, current: current) {
            Prefs.lastDefaultResolution = (base, model.active?.name ?? "")
        }
        resolutionButton.menu = UIMenu(title: "Resolution", children: TextSize.ordered.map { size in
            UIAction(title: size.label(for: main, current: current),
                     subtitle: size == .standard ? nil : size.scale > 1 ? "Bigger" : "More space",
                     state: size == current ? .on : .off) { [weak self] _ in
                guard let self, Prefs.textSize != size else { return }
                Prefs.textSize = size
                showHint(size == .standard ? "The computer is at its usual resolution"
                         : size.scale > 1 ? "Everything on the computer is bigger" : "More space on the computer")
                // The labels follow the computer's next display list.
                if screenOn { startVideo() } else { updateResolutionMenu() }
            }
        })
    }

    private func updateDisplayMenu() {
        let list = model.displays
        displayButton.isHidden = barCollapsed || !screenOn || list.count < 2
        if screenOn, list.count > 1 { showTip(.displays) }
        displayButton.menu = UIMenu(title: "Display", children: list.map { d in
            let selected = model.selectedDisplay == 0 ? d.main : d.id == model.selectedDisplay
            return UIAction(title: d.name + (d.main ? " (main)" : ""), state: selected ? .on : .off) { [weak self] _ in
                self?.model.selectedDisplay = d.main ? 0 : d.id
                self?.updateDisplayMenu()
            }
        })
    }

    private func showHint(_ text: String) {
        let hint = UILabel()
        hint.text = "  \(text)  "
        hint.textColor = .white
        hint.font = .preferredFont(forTextStyle: .subheadline)
        hint.backgroundColor = UIColor(white: 0.15, alpha: 0.9)
        hint.layer.cornerRadius = 12
        hint.clipsToBounds = true
        hint.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(hint)
        NSLayoutConstraint.activate([
            hint.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            hint.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -max(keyboardHeight, view.safeAreaInsets.bottom) - 24),
            hint.heightAnchor.constraint(equalToConstant: 34),
        ])
        UIView.animate(withDuration: 0.3, delay: 1.8, options: []) { hint.alpha = 0 } completion: { _ in hint.removeFromSuperview() }
    }

    // MARK: Tips

    /// Shows `tip` the first time it applies (`again`: when asked for from the Tips menu),
    /// after any tip already showing. Returns whether it will show.
    @discardableResult
    private func showTip(_ tip: Tip, again: Bool = false) -> Bool {
        guard again || !Prefs.tipsShown.contains(tip.rawValue), !tipQueue.contains(tip) else { return false }
        Prefs.tipsShown.insert(tip.rawValue)
        tipQueue.append(tip)
        if tipBubble == nil { showNextTip() }
        return true
    }

    /// A bubble with the next tip, above the keyboard; tapping it or a few seconds put it away.
    private func showNextTip() {
        guard !tipQueue.isEmpty else { return }
        let tip = tipQueue.removeFirst()
        var config = UIButton.Configuration.filled()
        config.title = tip.title
        config.subtitle = tip.text
        config.titleAlignment = .leading
        config.baseBackgroundColor = UIColor(white: 0.15, alpha: 0.95)
        config.baseForegroundColor = .white
        config.cornerStyle = .large
        config.contentInsets = NSDirectionalEdgeInsets(top: 12, leading: 14, bottom: 12, trailing: 14)
        config.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer {
            var a = $0
            a.font = .preferredFont(forTextStyle: .headline)
            return a
        }
        config.subtitleTextAttributesTransformer = UIConfigurationTextAttributesTransformer {
            var a = $0
            a.font = .preferredFont(forTextStyle: .subheadline)
            return a
        }
        let bubble = UIButton(configuration: config)
        bubble.accessibilityHint = "Dismisses the tip"
        bubble.alpha = 0
        bubble.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(bubble)
        let bottom = max(keyboardHeight, view.safeAreaInsets.bottom) + 16
        NSLayoutConstraint.activate([
            bubble.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            bubble.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -bottom),
            bubble.widthAnchor.constraint(lessThanOrEqualToConstant: 460),
            bubble.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, constant: -32),
        ])
        tipBubble = bubble
        var dismissed = false
        let dismiss = { [weak self, weak bubble] in
            guard !dismissed, let bubble else { return }
            dismissed = true
            UIView.animate(withDuration: 0.25) { bubble.alpha = 0 } completion: { _ in
                bubble.removeFromSuperview()
                self?.showNextTip()
            }
        }
        bubble.addAction(UIAction { _ in dismiss() }, for: .primaryActionTriggered)
        UIView.animate(withDuration: 0.25) { bubble.alpha = 1 }
        // Long enough to read: about three words a second, at least five seconds.
        let words = (tip.title + " " + tip.text).split(separator: " ").count
        DispatchQueue.main.asyncAfter(deadline: .now() + max(5, Double(words) / 3), execute: dismiss)
    }

    private func toggleKeyboard() {
        if Prefs.viewOnly, !keyboard.isFirstResponder {
            showHint("View only is on: tap the eye to control the computer")
            return
        }
        keyboardForField = false // the user's choice: a text field doesn't put it away
        if keyboard.isFirstResponder {
            _ = keyboard.resignFirstResponder()
        } else {
            keyboard.becomeFirstResponder()
        }
    }

    /// The on-screen keyboard came up because a text field on the computer took the focus,
    /// so it goes away again when the focus leaves text fields.
    private var keyboardForField = false

    /// The computer's keyboard focus went into a text field or out of one
    /// (`Prefs.autoKeyboard`). Not with a hardware keyboard, which types already.
    private func textFocusChanged(_ focus: AppModel.TextFocus) {
        guard Prefs.autoKeyboard, controlling, view.window != nil, presentedViewController == nil else { return }
        if focus.editing {
            guard !keyboard.isFirstResponder, GCKeyboard.coalesced == nil else { return }
            keyboardForField = keyboard.becomeFirstResponder()
        } else if keyboardForField {
            keyboardForField = false
            if keyboard.isFirstResponder { _ = keyboard.resignFirstResponder() }
        }
    }

    // MARK: Gestures

    private func setUpGestures() {
        let direct = [NSNumber(value: UITouch.TouchType.direct.rawValue)] // a mouse goes through GCMouse
        let move = UIPanGestureRecognizer(target: self, action: #selector(pan(_:)))
        move.maximumNumberOfTouches = 1
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(scroll(_:)))
        scroll.minimumNumberOfTouches = 2
        scroll.maximumNumberOfTouches = 2
        let tap = UITapGestureRecognizer(target: self, action: #selector(tap(_:)))
        let twoFingerTap = UITapGestureRecognizer(target: self, action: #selector(twoFingerTap(_:)))
        twoFingerTap.numberOfTouchesRequired = 2
        let hold = UILongPressGestureRecognizer(target: self, action: #selector(hold(_:)))
        hold.minimumPressDuration = 0.4
        for g in [move, scroll, tap, twoFingerTap, hold] as [UIGestureRecognizer] {
            g.allowedTouchTypes = direct
            videoView.addGestureRecognizer(g)
        }

        // The iPad's own pointer, when it isn't locked to the app.
        let pointer = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        let hover = UIHoverGestureRecognizer(target: self, action: #selector(pointerHover(_:)))
        hover.allowedTouchTypes = pointer // Apple Pencil's is apart
        let pointerDrag = UIPanGestureRecognizer(target: self, action: #selector(pointerDrag(_:)))
        pointerDrag.maximumNumberOfTouches = 1
        let pointerClick = UITapGestureRecognizer(target: self, action: #selector(pointerClick(_:)))
        let pointerRightClick = UITapGestureRecognizer(target: self, action: #selector(pointerRightClick(_:)))
        pointerRightClick.buttonMaskRequired = .secondary
        for g in [pointerDrag, pointerClick, pointerRightClick] as [UIGestureRecognizer] {
            g.allowedTouchTypes = pointer
        }
        // Two-finger scrolling on a trackpad, or a mouse wheel: scroll events, no touches.
        let pointerScroll = UIPanGestureRecognizer(target: self, action: #selector(scroll(_:)))
        pointerScroll.allowedScrollTypesMask = .all
        pointerScroll.allowedTouchTypes = []
        for g in [hover, pointerDrag, pointerClick, pointerRightClick, pointerScroll] as [UIGestureRecognizer] {
            videoView.addGestureRecognizer(g)
        }

        // Fingers or trackpad: pinch and rotation, alongside two-finger scrolling.
        let pinch = UIPinchGestureRecognizer(target: self, action: #selector(pinch(_:)))
        let rotation = UIRotationGestureRecognizer(target: self, action: #selector(rotation(_:)))
        let swipe = UIPanGestureRecognizer(target: self, action: #selector(threeFingerSwipe(_:)))
        swipe.minimumNumberOfTouches = 3
        swipe.maximumNumberOfTouches = 3
        swipe.allowedTouchTypes = direct
        together = [scroll, pointerScroll, pinch, rotation]
        for g in together { g.delegate = self }
        // Not Apple Pencil's touch together with a finger's.
        let indirect = [NSNumber(value: UITouch.TouchType.indirect.rawValue)]
        pinch.allowedTouchTypes = direct + pointer + indirect
        rotation.allowedTouchTypes = direct + pointer + indirect
        for g in [pinch, rotation, swipe] as [UIGestureRecognizer] {
            videoView.addGestureRecognizer(g)
        }
        fingers = [move, scroll, tap, twoFingerTap, hold, pinch, rotation, swipe]

        let pencil = PencilRecognizer(target: nil, action: nil)
        pencil.onTouches = { [weak self] in self?.pencilTouched($0, $1, next: $2) }
        videoView.addGestureRecognizer(pencil)
        let pencilHover = UIHoverGestureRecognizer(target: self, action: #selector(pencilHover(_:)))
        pencilHover.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.pencil.rawValue)]
        videoView.addGestureRecognizer(pencilHover)
        let taps = UIPencilInteraction()
        taps.delegate = self
        videoView.addInteraction(taps)
        videoView.addInteraction(UIPointerInteraction(delegate: self))
    }

    // MARK: Apple Pencil

    /// Always right where it touches, in trackpad mode too.
    private func pencilTouched(_ phase: PenEvent.Phase, _ touches: [UITouch], next: [UITouch]) {
        if phase == .down {
            guard screenOn, videoView.videoSize != .zero else { return } // nothing to point at
            stopMomentum()
            holdOffFingers()
            showTip(.pencil)
            pencilAway?.cancel()
            pencil = (model.takesPen, true)
            dragModifiers = keyboard.takeStickyModifiers() // the key bar's ⇧ for a straight line
            for m in dragModifiers { core?.sendKey(hid: m, down: true) }
        }
        guard let pencil, pencil.down else { return }
        if phase == .up { self.pencil?.down = false }
        if pencil.asPen {
            let samples = touches.compactMap { t -> PenEvent.Sample? in
                guard let p = fraction(at: t.preciseLocation(in: videoView)) else { return nil }
                let roll = if #available(iOS 17.5, *) { t.rollAngle } else { CGFloat(0) }
                return PenEvent.Sample(point: p, pressure: Prefs.pencilPressure.pressure(t.force / max(t.maximumPossibleForce, 1)),
                                       altitude: t.altitudeAngle, azimuth: t.azimuthAngle(in: videoView), roll: roll)
            }
            sendPen(phase, samples)
            if Prefs.pencilTrail, !erasing {
                let trail = videoView.trail
                let points = touches.map { $0.preciseLocation(in: videoView) }
                switch phase {
                case .down: points.first.map(trail.begin)
                case .move: trail.extend(points, predicted: next.map { $0.preciseLocation(in: videoView) },
                                         width: 1 + 2 * (samples.last?.pressure ?? 0))
                default: trail.end()
                }
            }
        } else {
            if let t = touches.last { point(at: t.preciseLocation(in: videoView)) }
            if phase != .move { core?.sendButton(0, down: phase == .down) }
        }
        if phase == .up {
            releaseDragModifiers()
            letFingersBack()
            leavePencil(after: 1)
        }
    }

    /// iPads that see Apple Pencil before it touches: the pointer shows where it will.
    @objc private func pencilHover(_ g: UIHoverGestureRecognizer) {
        guard pencil?.down != true else { return }
        switch g.state {
        case .began, .changed:
            pencilAway?.cancel()
            let at = g.location(in: videoView)
            guard model.takesPen else {
                point(at: at)
                return
            }
            guard let p = fraction(at: at) else { return }
            pencil = (true, false)
            let roll = if #available(iOS 17.5, *) { g.rollAngle } else { CGFloat(0) }
            sendPen(.hover, [PenEvent.Sample(point: p, pressure: 0, altitude: g.altitudeAngle, azimuth: g.azimuthAngle(in: videoView), roll: roll)])
        default:
            leavePencil(after: 0.1) // it also ends when the pencil touches
        }
    }

    private func sendPen(_ phase: PenEvent.Phase, _ samples: [PenEvent.Sample]) {
        model.pen(phase, eraser: erasing, samples)
        guard let last = samples.last else { return }
        cursor.controlling = controlling
        cursor.jump(to: CGPoint(x: last.x, y: last.y))
        videoView.cursor = cursor
    }

    /// The pen leaves the computer's tablet, unless it comes back within `delay`: other
    /// iPads can't tell it is near, only that it hasn't touched for a while.
    private func leavePencil(after delay: TimeInterval) {
        pencilAway?.cancel()
        let away = DispatchWorkItem { [weak self] in
            guard let self, let pencil, !pencil.down else { return }
            self.pencil = nil
            if pencil.asPen { model.pen(.away, eraser: erasing, []) }
        }
        pencilAway = away
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: away)
    }

    /// The palm resting on the screen while drawing isn't a gesture; one under way ends.
    private func holdOffFingers() {
        palmLifted?.cancel()
        for g in fingers { g.isEnabled = false }
    }

    /// A moment after the pencil lifts, so the palm doesn't click between two lines.
    private func letFingersBack() {
        palmLifted?.cancel()
        let back = DispatchWorkItem { [weak self] in self?.fingers.forEach { $0.isEnabled = true } }
        palmLifted = back
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4, execute: back)
    }

    /// iPadOS locked the pointer to the app: a mouse or trackpad goes through GCMouse.
    private var pointerLocked: Bool { view.window?.windowScene?.pointerLockState?.isLocked ?? false }

    @objc private func pointerHover(_ g: UIHoverGestureRecognizer) {
        guard !pointerLocked, g.state == .began || g.state == .changed else { return }
        point(at: g.location(in: videoView))
    }

    @objc private func pointerDrag(_ g: UIPanGestureRecognizer) {
        guard !pointerLocked else { return }
        point(at: g.location(in: videoView))
        switch g.state {
        case .began: dragDown()
        case .changed: break
        default: dragUp()
        }
    }

    @objc private func pointerClick(_ g: UITapGestureRecognizer) {
        guard !pointerLocked else { return }
        point(at: g.location(in: videoView))
        click(0)
    }

    @objc private func pointerRightClick(_ g: UITapGestureRecognizer) {
        guard !pointerLocked else { return }
        point(at: g.location(in: videoView))
        click(1)
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        stopMomentum()
        super.touchesBegan(touches, with: event)
    }

    @objc private func pan(_ g: UIPanGestureRecognizer) {
        let p = g.location(in: videoView)
        let now = CACurrentMediaTime()
        switch g.state {
        case .began:
            last = (p, now)
            if touchMode {
                point(at: p)
                dragDown()
                dragging = true
            }
        case .changed:
            guard let previous = last else { return }
            last = (p, now)
            if dragging {
                point(at: p)
            } else {
                move(by: CGPoint(x: p.x - previous.point.x, y: p.y - previous.point.y), over: now - previous.time)
            }
        default:
            last = nil
            if dragging {
                dragUp()
                dragging = false
            }
        }
    }

    /// Relative pointer motion with acceleration: precise when slow, far when fast.
    private func move(by d: CGPoint, over dt: CFTimeInterval, accelerate: Bool = true) {
        let speed = hypot(d.x, d.y) / max(dt, 1.0 / 240)
        let gain = Prefs.pointerSpeed * (accelerate ? 1 + min(speed / 500, 3) : 1.5)
        let x = d.x * gain + motionRemainder.x, y = d.y * gain + motionRemainder.y
        let (ix, iy) = (x.rounded(.towardZero), y.rounded(.towardZero))
        motionRemainder = CGPoint(x: x - ix, y: y - iy)
        movePointer(ix, iy)
    }

    @objc private func scroll(_ g: UIPanGestureRecognizer) {
        if g.state == .began { transformed = false }
        let fingers = !g.allowedTouchTypes.isEmpty
        // Zoomed in, two fingers pan the picture instead of scrolling the computer. Not while
        // typing with the trackpad: the picture follows the pointer then.
        if fingers, zooming || (zoom > 1 && !(typing && !touchMode)) {
            transformed = true
            if !zooming {
                let t = g.translation(in: view)
                setZoom(zoom, offset: CGPoint(x: zoomOffset.x + t.x, y: zoomOffset.y + t.y))
            }
            g.setTranslation(.zero, in: view)
            return
        }
        switch g.state {
        case .began, .changed:
            if !magnifying, !rotating { scroll(by: g.translation(in: videoView)) }
            g.setTranslation(.zero, in: videoView)
        case .ended:
            // Trackpads and wheels bring their own momentum.
            if fingers, !transformed { startMomentum(g.velocity(in: videoView)) }
        default:
            break
        }
    }

    /// Content follows the fingers, like on a trackpad.
    private func scroll(by d: CGPoint) {
        let x = d.x * 2 + scrollRemainder.x, y = d.y * 2 + scrollRemainder.y
        let (ix, iy) = (x.rounded(.towardZero), y.rounded(.towardZero))
        scrollRemainder = CGPoint(x: x - ix, y: y - iy)
        if ix != 0 || iy != 0 { core?.sendMotion(dx: 0, dy: 0, scrollX: Int64(ix), scrollY: Int64(iy)) }
    }

    private func startMomentum(_ velocity: CGPoint) {
        stopMomentum()
        guard hypot(velocity.x, velocity.y) > 200 else { return }
        momentumVelocity = velocity
        let link = CADisplayLink(target: self, selector: #selector(momentumTick(_:)))
        link.add(to: .main, forMode: .common)
        momentum = link
    }

    @objc private func momentumTick(_ link: CADisplayLink) {
        let dt = link.targetTimestamp - link.timestamp
        scroll(by: CGPoint(x: momentumVelocity.x * dt, y: momentumVelocity.y * dt))
        let decay = pow(0.05, dt) // keeps 5% of the speed per second
        momentumVelocity = CGPoint(x: momentumVelocity.x * decay, y: momentumVelocity.y * decay)
        if hypot(momentumVelocity.x, momentumVelocity.y) < 30 { stopMomentum() }
    }

    private func stopMomentum() {
        momentum?.invalidate()
        momentum = nil
    }

    @objc private func pinch(_ g: UIPinchGestureRecognizer) {
        // Fingers on the picture zoom it here; a trackpad pinch (no touches) goes to the computer.
        if g.state == .began, screenOn, videoView.videoSize != .zero, g.numberOfTouches >= 2 {
            zooming = true
            transformed = true
            stopMomentum()
            lastScale = g.scale
            lastCentroid = g.location(in: view)
            pinchTouches = g.numberOfTouches
            return
        }
        if zooming {
            zoomPicture(g)
            return
        }
        switch g.state {
        case .began:
            lastScale = g.scale
        case .changed:
            if !magnifying {
                guard abs(g.scale / lastScale - 1) > 0.08 else { return }
                magnifying = true
                transformed = true
                stopMomentum()
                lastScale = g.scale
                core?.sendGesture(Gesture(kind: .magnify, phase: .began, value: 0))
                return
            }
            // macOS apps scale by 1 + magnification per event.
            core?.sendGesture(Gesture(kind: .magnify, phase: .changed, value: g.scale / lastScale - 1))
            lastScale = g.scale
        default:
            if magnifying { core?.sendGesture(Gesture(kind: .magnify, phase: .ended, value: 0)) }
            magnifying = false
        }
    }

    /// Zoom about the fingers, which also pan the picture as they move.
    private func zoomPicture(_ g: UIPinchGestureRecognizer) {
        guard g.state == .changed else {
            zooming = false
            if zoom < 1.05 { UIView.animate(withDuration: 0.2) { self.setZoom(1, offset: .zero) } }
            updateStreamZoom()
            return
        }
        let c = g.location(in: view)
        // A finger lifted or came back: the centroid jumps, so start over from here.
        guard g.numberOfTouches == pinchTouches else {
            pinchTouches = g.numberOfTouches
            lastScale = g.scale
            lastCentroid = c
            return
        }
        let k = min(max(zoom * g.scale / lastScale, 1), 5) / zoom
        // Keep the point under the fingers in place, then follow them.
        let d = CGPoint(x: lastCentroid.x - videoView.center.x, y: lastCentroid.y - videoView.center.y)
        let offset = CGPoint(x: d.x - (d.x - zoomOffset.x) * k + c.x - lastCentroid.x,
                             y: d.y - (d.y - zoomOffset.y) * k + c.y - lastCentroid.y)
        setZoom(zoom * k, offset: offset)
        lastScale = g.scale
        lastCentroid = c
    }

    @objc private func rotation(_ g: UIRotationGestureRecognizer) {
        if zooming, !rotating { return }
        switch g.state {
        case .began:
            lastRotation = g.rotation
        case .changed:
            if !rotating {
                guard abs(g.rotation - lastRotation) > .pi / 15 else { return } // 12°
                rotating = true
                transformed = true
                stopMomentum()
                lastRotation = g.rotation
                core?.sendGesture(Gesture(kind: .rotate, phase: .began, value: 0))
                return
            }
            // UIKit turns clockwise, macOS counterclockwise.
            core?.sendGesture(Gesture(kind: .rotate, phase: .changed, value: -(g.rotation - lastRotation) * 180 / .pi))
            lastRotation = g.rotation
        default:
            if rotating { core?.sendGesture(Gesture(kind: .rotate, phase: .ended, value: 0)) }
            rotating = false
        }
    }

    /// Three fingers: up Mission Control, down App Exposé, left and right the next Space
    /// (the content follows the fingers, like on a Mac trackpad).
    @objc private func threeFingerSwipe(_ g: UIPanGestureRecognizer) {
        guard g.state == .ended else { return }
        let t = g.translation(in: videoView)
        guard max(abs(t.x), abs(t.y)) > 50 else { return }
        if abs(t.y) > abs(t.x) {
            if t.y < 0 { missionControl() } else { appExpose() }
        } else {
            switchSpace(left: t.x > 0)
        }
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
    }

    private func missionControl() {
        core?.sendConsumer(usage: 0x29F, down: true) // AC Desktop Show All Windows
        core?.sendConsumer(usage: 0x29F, down: false)
    }

    private func appExpose() {
        press(HID.down, modifiers: [HID.control])
    }

    /// The Space to the left or right (⌃← / ⌃→, the Mac's default shortcuts).
    private func switchSpace(left: Bool) {
        press(left ? HID.left : HID.right, modifiers: [HID.control])
    }

    @objc private func tap(_ g: UITapGestureRecognizer) {
        if touchMode { point(at: g.location(in: videoView)) }
        click(0)
    }

    @objc private func twoFingerTap(_ g: UITapGestureRecognizer) {
        if touchMode { point(at: g.location(in: videoView)) }
        click(1)
    }

    @objc private func hold(_ g: UILongPressGestureRecognizer) {
        let p = g.location(in: videoView)
        if touchMode {
            if g.state == .began {
                point(at: p)
                click(1)
            }
            return
        }
        switch g.state {
        case .began:
            last = (p, CACurrentMediaTime())
            dragDown()
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
        case .changed:
            guard let previous = last else { return }
            last = (p, CACurrentMediaTime())
            move(by: CGPoint(x: p.x - previous.point.x, y: p.y - previous.point.y), over: 0, accelerate: false)
        default:
            last = nil
            dragUp()
        }
    }

    /// A click, with the key bar's sticky modifiers held around it (⌘-click a link).
    private func click(_ button: Int) {
        let modifiers = keyboard.takeStickyModifiers()
        for m in modifiers { core?.sendKey(hid: m, down: true) }
        core?.sendButton(button, down: true)
        core?.sendButton(button, down: false)
        for m in modifiers.reversed() { core?.sendKey(hid: m, down: false) }
    }

    /// The start of a drag: the sticky modifiers stay held until `dragUp` (⌥-drag copies).
    private func dragDown() {
        dragModifiers = keyboard.takeStickyModifiers()
        for m in dragModifiers { core?.sendKey(hid: m, down: true) }
        core?.sendButton(0, down: true)
    }

    private func dragUp() {
        core?.sendButton(0, down: false)
        releaseDragModifiers()
    }

    private func releaseDragModifiers() {
        for m in dragModifiers.reversed() { core?.sendKey(hid: m, down: false) }
        dragModifiers = []
    }

    private func point(at p: CGPoint) {
        guard let f = fraction(at: p) else { return }
        model.point(at: f)
        cursor.controlling = controlling
        cursor.jump(to: f)
        videoView.cursor = cursor
    }

    // MARK: Keys

    private func press(_ usage: UInt16, modifiers: [UInt16]) {
        for m in modifiers { core?.sendKey(hid: m, down: true) }
        core?.sendKey(hid: usage, down: true)
        core?.sendKey(hid: usage, down: false)
        for m in modifiers.reversed() { core?.sendKey(hid: m, down: false) }
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let unhandled = presses.filter { !hardwareKey($0, down: true) }
        if !unhandled.isEmpty { super.pressesBegan(unhandled, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let unhandled = presses.filter { !hardwareKey($0, down: false) }
        if !unhandled.isEmpty { super.pressesEnded(unhandled, with: event) }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let unhandled = presses.filter { !hardwareKey($0, down: false) }
        if !unhandled.isEmpty { super.pressesCancelled(unhandled, with: event) }
    }

    /// A hardware keyboard key: UIKit already reports HID usages. UIKit doesn't repeat held
    /// keys, so repeat them here (the computer marks repeated downs as autorepeat).
    private func hardwareKey(_ press: UIPress, down: Bool) -> Bool {
        guard let key = press.key else { return false }
        let usage = UInt16(clamping: key.keyCode.rawValue)
        guard usage > 3 else { return false }
        if down {
            // The key bar's sticky modifiers go with a key from a hardware keyboard too
            // (⌘ on the bar, then Q on the keyboard), held until that key goes up.
            if !HID.isModifier(usage), !heldKeys.contains(usage) {
                let modifiers = keyboard.takeStickyModifiers().filter { !heldKeys.contains($0) }
                if !modifiers.isEmpty {
                    for m in modifiers { core?.sendKey(hid: m, down: true) }
                    keyModifiers[usage] = modifiers
                }
            }
            heldKeys.insert(usage)
            core?.sendKey(hid: usage, down: true)
            repeatTimer?.invalidate()
            repeatTimer = nil
            if !HID.isModifier(usage) {
                repeatTimer = Timer.scheduledTimer(withTimeInterval: 0.45, repeats: false) { [weak self] _ in
                    self?.repeatTimer = Timer.scheduledTimer(withTimeInterval: 1.0 / 30, repeats: true) { [weak self] _ in
                        guard let self, heldKeys.contains(usage) else { return }
                        core?.sendKey(hid: usage, down: true)
                    }
                }
            }
        } else {
            heldKeys.remove(usage)
            core?.sendKey(hid: usage, down: false)
            for m in keyModifiers.removeValue(forKey: usage)?.reversed() ?? [] { core?.sendKey(hid: m, down: false) }
            if !HID.isModifier(usage) {
                repeatTimer?.invalidate()
                repeatTimer = nil
            }
        }
        return true
    }

    private func releaseKeys() {
        repeatTimer?.invalidate()
        repeatTimer = nil
        for usage in heldKeys { core?.sendKey(hid: usage, down: false) }
        heldKeys.removeAll()
        for m in keyModifiers.values.joined() { core?.sendKey(hid: m, down: false) }
        keyModifiers = [:]
        releaseDragModifiers()
    }

    // MARK: Mouse (iPad)

    private func startMice() {
        GCMouse.mice().forEach(attach)
        // Detaching a Magic Keyboard and attaching it again (or any trackpad or mouse coming
        // back) left the pointer unlocked, or locked with nothing arriving, until the screen
        // was left: ask for the lock again and re-attach every mouse once it has settled.
        mouseObservers = [Notification.Name.GCMouseDidConnect, .GCKeyboardDidConnect].map { name in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                self?.mouseReconnected()
            }
        }
    }

    private func mouseReconnected() {
        GCMouse.mice().forEach(attach)
        relockPointer()
        // The keyboard and its trackpad connect separately, and iPadOS doesn't lock the
        // pointer without a pointing device yet: check for a few seconds and ask again until
        // it is locked. The new mouse's input can also show up a moment after it connects.
        relockGeneration += 1
        let generation = relockGeneration
        for delay in [0.5, 1, 2, 3.5] {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
                guard let self, generation == relockGeneration, view.window != nil else { return }
                GCMouse.mice().forEach(attach)
                if !pointerLocked, !GCMouse.mice().isEmpty { relockPointer() }
            }
        }
    }

    /// iPadOS asks again only when the answer changes, so let go of the lock and take it back.
    private func relockPointer() {
        guard !relocking else { return }
        relocking = true
        setNeedsUpdateOfPrefersPointerLocked()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak self] in
            guard let self else { return }
            relocking = false
            setNeedsUpdateOfPrefersPointerLocked()
        }
    }

    private func stopMice() {
        mouseObservers.forEach(NotificationCenter.default.removeObserver)
        mouseObservers = []
        for mouse in GCMouse.mice() {
            guard let input = mouse.mouseInput else { continue }
            input.mouseMovedHandler = nil
            input.leftButton.pressedChangedHandler = nil
            input.rightButton?.pressedChangedHandler = nil
            input.middleButton?.pressedChangedHandler = nil
            input.scroll.valueChangedHandler = nil
        }
    }

    /// Raw mouse counts get no acceleration from iPadOS while the pointer is locked, nor
    /// from the computer (it moves by what it is sent): about 1:1 when slow, up to 3.5x when
    /// fast, scaled by the pointer speed setting (1 at its default).
    private func mouseGain(for d: CGPoint) -> CGFloat {
        let now = CACurrentMediaTime()
        // The first move after a pause counts as one frame's worth, not as very slow.
        let dt = min(max(now - lastMouseMove, 1.0 / 1000), 1.0 / 60)
        lastMouseMove = now
        let speed = hypot(d.x, d.y) / dt
        return Prefs.pointerSpeed / 1.2 * (1 + min(speed / 1000, 2.5))
    }

    private func attach(_ mouse: GCMouse) {
        guard let input = mouse.mouseInput else { return }
        input.mouseMovedHandler = { [weak self] _, dx, dy in
            guard let self, pointerLocked else { return }
            // Game controller deltas point up; screen coordinates point down.
            let d = CGPoint(x: CGFloat(dx), y: -CGFloat(dy))
            let gain = mouseGain(for: d)
            let x = d.x * gain + mouseRemainder.x, y = d.y * gain + mouseRemainder.y
            let (ix, iy) = (x.rounded(.towardZero), y.rounded(.towardZero))
            mouseRemainder = CGPoint(x: x - ix, y: y - iy)
            movePointer(ix, iy)
        }
        let button = { [weak self] (b: Int, pressed: Bool) in
            // A release always goes through, so nothing stays held if the lock ends mid-click.
            guard let self, pointerLocked || !pressed else { return }
            core?.sendButton(b, down: pressed)
        }
        input.leftButton.pressedChangedHandler = { _, _, pressed in button(0, pressed) }
        input.rightButton?.pressedChangedHandler = { _, _, pressed in button(1, pressed) }
        input.middleButton?.pressedChangedHandler = { _, _, pressed in button(2, pressed) }
        input.scroll.valueChangedHandler = { [weak self] _, x, y in
            guard let self, pointerLocked else { return }
            core?.sendMotion(dx: 0, dy: 0, scrollX: Int64((x * 4).rounded()), scrollY: Int64((y * 4).rounded()))
        }
    }
}

extension RemoteViewController: UIGestureRecognizerDelegate {
    func gestureRecognizerShouldBegin(_ g: UIGestureRecognizer) -> Bool {
        guard g === barDrag else { return true }
        // Sideways over buttons that don't fit: that scrolls them.
        let velocity = barDrag.velocity(in: view)
        let scrolls = barScroller.contentSize.width > barScroller.bounds.width + 1
        return !(scrolls && abs(velocity.x) > abs(velocity.y) && barScroller.bounds.contains(g.location(in: barScroller)))
    }

    func gestureRecognizer(_ g: UIGestureRecognizer, shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer) -> Bool {
        together.contains(g) && together.contains(other)
    }
}

extension RemoteViewController: UIPencilInteractionDelegate {
    /// Double tap: pen or eraser, unless double taps are off in the iPad's Settings.
    func pencilInteractionDidTap(_ interaction: UIPencilInteraction) {
        guard UIPencilInteraction.preferredTapAction != .ignore, model.takesPen, pencil?.down != true else { return }
        erasing.toggle()
        showHint(erasing ? "Apple Pencil: eraser" : "Apple Pencil: pen")
    }
}

extension RemoteViewController: UIPointerInteractionDelegate {
    /// Over the picture, the computer's own cursor (in the stream) is the pointer.
    func pointerInteraction(_ interaction: UIPointerInteraction, styleFor region: UIPointerRegion) -> UIPointerStyle? {
        videoView.pictureRect.contains(region.rect.origin) ? .hidden() : nil
    }
}

/// The computer's screen, decoded on the GPU.
private final class VideoView: UIView {
    override class var layerClass: AnyClass { AVSampleBufferDisplayLayer.self }
    var displayLayer: AVSampleBufferDisplayLayer { layer as! AVSampleBufferDisplayLayer }
    var renderer: AVSampleBufferVideoRenderer { displayLayer.sampleBufferRenderer }
    /// The stream's size, to locate the aspect-fit picture.
    var videoSize = CGSize.zero { didSet { setNeedsLayout() } }
    /// The computer's pointer, drawn over the picture (zoomed with it).
    private let cursorLayer = RemoteCursorLayer()
    let trail = PencilTrail()
    var cursor = RemoteCursor() { didSet { cursorLayer.show(cursor, in: pictureRect, flipped: true) } }

    override init(frame: CGRect) {
        super.init(frame: frame)
        displayLayer.videoGravity = .resizeAspect
        backgroundColor = .black
        cursorLayer.contentsScale = UIScreen.main.scale
        layer.addSublayer(trail)
        layer.addSublayer(cursorLayer)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        cursorLayer.show(cursor, in: pictureRect, flipped: true)
    }

    required init?(coder: NSCoder) { fatalError() }

    var pictureRect: CGRect {
        guard videoSize.width > 0, videoSize.height > 0 else { return .zero }
        return AVMakeRect(aspectRatio: videoSize, insideRect: bounds)
    }
}

/// Scrolls even when a drag starts on one of its buttons (a plain scroll view leaves those
/// touches to the button), and still lets a tap press it.
private final class ButtonScroller: UIScrollView {
    override func touchesShouldCancel(in view: UIView) -> Bool { true }
}

private extension UIStackView {
    func addArrangedSubviews(_ views: [UIView]) {
        views.forEach(addArrangedSubview)
    }
}

/// What a first-time user needs to know: how to use the computer from here, shown once each
/// as it becomes relevant, and what each button of the bar does. All of them from the Tips
/// menu any time.
enum Tip: String, CaseIterable {
    case trackpad, touch, screen, keyboard, pencil, bar
    case typing, mode, showScreen, viewOnly, fit, resolution, sound, microphone, displays, clipboard, files, password, spaces

    /// The Tips menu's two parts; the buttons in the bar's order.
    static let basics: [Tip] = [.trackpad, .touch, .screen, .keyboard]
        + (UIDevice.current.userInterfaceIdiom == .pad ? [.pencil] : []) + [.bar]
    static let buttons = allCases.filter { $0 != .pencil && !basics.contains($0) }

    var title: String {
        switch self {
        case .trackpad: "Trackpad mode"
        case .touch: "Touch mode"
        case .screen: "Zoom and gestures"
        case .keyboard: "Shortcuts"
        case .pencil: "Apple Pencil"
        case .bar: "This bar"
        case .typing: "Keyboard"
        case .mode: "Trackpad or touch"
        case .showScreen: "Show the screen"
        case .viewOnly: "View only"
        case .fit: "Fit or extra screen"
        case .resolution: "Bigger or smaller"
        case .sound: "Sound"
        case .microphone: "Microphone"
        case .displays: "Several displays"
        case .clipboard: "Copy and paste"
        case .files: "Files and photos"
        case .password: "Password"
        case .spaces: "Mission Control and Spaces"
        }
    }

    /// As on the button the tip is about.
    var symbol: String {
        switch self {
        case .trackpad: "rectangle.and.hand.point.up.left"
        case .touch, .mode: "hand.point.up.left"
        case .screen: "arrow.up.left.and.arrow.down.right"
        case .keyboard: "command"
        case .pencil: "applepencil"
        case .bar: "ellipsis.rectangle"
        case .typing: "keyboard"
        case .showScreen: "display"
        case .viewOnly: "eye"
        case .fit: "aspectratio"
        case .resolution: "textformat.size"
        case .sound: "speaker.wave.2"
        case .microphone: "mic"
        case .displays: "rectangle.on.rectangle"
        case .clipboard: "doc.on.clipboard"
        case .files: "folder"
        case .password: "key"
        case .spaces: "rectangle.3.group"
        }
    }

    var text: String {
        switch self {
        case .trackpad:
            "Drag to move the pointer and tap to click. Tap with two fingers to right-click, drag with two to scroll. To drag something, touch and hold, then move."
        case .touch:
            "Tap where you want to click and drag to drag. Touch and hold to right-click, drag with two fingers to scroll."
        case .screen where UIDevice.current.userInterfaceIdiom == .pad: // iPadOS keeps three fingers
            "Pinch to zoom in on the picture; zoomed in, drag with two fingers to look around. Mission Control, App Exposé and Spaces are buttons in the bar."
        case .screen:
            "Pinch to zoom in on the picture; zoomed in, drag with two fingers to look around. Swipe three fingers up for Mission Control, down for App Exposé, sideways to switch Spaces, or use the buttons in the bar."
        case .keyboard:
            "The bar above the keys has esc, tab and arrows. On a small screen the arrows are one key: drag it the way you want to go, and hold to keep going. Tap ⌘ for copy, paste and more, or ⌘ then any key. ⌘ ⌥ ⌃ ⇧ also work with a tap or a drag on the picture."
        case .pencil:
            "On a Mac it draws like a graphics tablet's pen, with pressure and tilt in apps that use them, right where it touches. Double-tap the pencil for the eraser and back. Your palm can rest on the screen. How hard to press is in Settings, in the list of computers."
        case .bar:
            "Drag the bar to move it out of the way, and tap its arrow to fold it. If some buttons don't fit, swipe across them. The ✕ disconnects. What each button does is in the Tips menu, the light bulb."
        case .typing:
            "Shows or hides the keyboard; what you type goes where the computer's cursor is. It also comes up by itself when you click a text field: turn that off in Settings, in the list of computers."
        case .mode:
            "Switches between trackpad mode, where your finger moves the pointer, and touch mode, where you tap right on what you want to click."
        case .showScreen:
            "Turns the computer's picture on or off. With it off, the whole screen here is a trackpad, handy when you can see the computer's own display."
        case .viewOnly:
            "Just watch: with the eye filled in, touches and keys don't reach the computer. Tap it again to take control."
        case .fit:
            "Keep the computer's resolution, give its desktop the shape of this screen, or add this screen to it as an extra one and drag windows onto it. Its displays go back as they were when you leave."
        case .resolution:
            "Pick a lower resolution to make everything on the computer bigger and easier to tap, or a higher one for more space."
        case .sound:
            "Plays the computer's sound here, or turns it off."
        case .microphone:
            "Sends this device's microphone to the computer, for calls: pick \"KVM Microphone\" in the app there. A Mac needs the driver from KVM Settings > Microphone first."
        case .displays:
            "With more than one display, this button picks which one to show. Or push the pointer past the left or right edge of the picture to go to the next."
        case .clipboard:
            "Copy text or a picture here, tap this button, then paste on the computer. What you copy on the computer comes here by itself."
        case .files:
            "Sends photos and files to the computer's Downloads folder. Files the computer sends here are in the same menu, and in the Files app under KVM: send them from the KVM menu on the computer."
        case .password:
            "Types the computer's password and Return, after Face ID or Touch ID. The first tap saves it. Tap it only when the computer shows its password field. Touch and hold for your password manager, or to change or forget the password."
        case .spaces:
            "These four buttons go to the Space on the left, show every window (Mission Control), show the current app's windows (App Exposé), and go to the Space on the right."
        }
    }
}

/// Per-device preferences.
enum Prefs {
    private static let defaults = UserDefaults.standard

    /// Tips already shown (`Tip` raw values).
    static var tipsShown: Set<String> {
        get { Set(defaults.stringArray(forKey: "tipsShown") ?? []) }
        set { defaults.set(Array(newValue), forKey: "tipsShown") }
    }

    /// Where the control bar was dragged to (see `RemoteViewController.barPosition`).
    static var barPosition: CGPoint? {
        get {
            guard let v = defaults.array(forKey: "barPosition") as? [Double], v.count == 2 else { return nil }
            return CGPoint(x: v[0], y: v[1])
        }
        set { defaults.set(newValue.map { [Double($0.x), Double($0.y)] }, forKey: "barPosition") }
    }

    /// Bring up the on-screen keyboard when a text field on the computer takes the focus,
    /// and put it away when the focus leaves (Macs with KVM 0.26 or later, Linux from 0.27.2).
    static var autoKeyboard: Bool {
        get { defaults.object(forKey: "autoKeyboard") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "autoKeyboard") }
    }

    static var pencilTrail: Bool {
        get { defaults.object(forKey: "pencilTrail") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "pencilTrail") }
    }

    static var pencilPressure: PencilPressure {
        get { (defaults.object(forKey: "pencilPressure") as? Int).flatMap(PencilPressure.init) ?? .medium }
        set { defaults.set(newValue.rawValue, forKey: "pencilPressure") }
    }

    static var screenOn: Bool {
        get { defaults.object(forKey: "screenOn") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "screenOn") }
    }

    static var hostFit: HostFit {
        get {
            if let raw = defaults.object(forKey: "hostFit") as? Int { return HostFit(rawValue: UInt8(raw)) ?? .off }
            return defaults.bool(forKey: "fitHost") ? .shape : .off // the earlier on/off setting
        }
        set { defaults.set(Int(newValue.rawValue), forKey: "hostFit") }
    }

    /// How big the computer draws its main display while shown here.
    static var textSize: TextSize {
        get { TextSize(rawValue: UInt8(clamping: defaults.integer(forKey: "textSize"))) ?? .standard }
        set { defaults.set(Int(newValue.rawValue), forKey: "textSize") }
    }

    /// The last computer shown here: its main display's default resolution while shown (for
    /// Settings, which has no computer to ask), and its name.
    static var lastDefaultResolution: (size: CGSize, computer: String)? {
        get {
            guard let wh = defaults.array(forKey: "lastDefaultResolution") as? [Double], wh.count == 2 else { return nil }
            return (CGSize(width: wh[0], height: wh[1]), defaults.string(forKey: "lastResolutionComputer") ?? "")
        }
        set {
            defaults.set(newValue.map { [Double($0.size.width), Double($0.size.height)] }, forKey: "lastDefaultResolution")
            defaults.set(newValue?.computer, forKey: "lastResolutionComputer")
        }
    }

    /// Only watch the computer's screen: this device doesn't take control of it.
    static var viewOnly: Bool {
        get { defaults.bool(forKey: "viewOnly") }
        set { defaults.set(newValue, forKey: "viewOnly") }
    }

    /// Send this device's microphone to the computer while controlling it (it appears there
    /// as "KVM Microphone").
    static var sendMicrophone: Bool {
        get { defaults.bool(forKey: "sendMicrophone") }
        set { defaults.set(newValue, forKey: "sendMicrophone") }
    }

    /// Play the computer's sound while showing its screen.
    static var sound: Bool {
        get { defaults.object(forKey: "sound") as? Bool ?? true }
        set { defaults.set(newValue, forKey: "sound") }
    }

    static var videoQuality: VideoQuality {
        get { defaults.string(forKey: "videoQuality").flatMap(VideoQuality.init) ?? .auto }
        set { defaults.set(newValue.rawValue, forKey: "videoQuality") }
    }

    static var touchMode: RemoteViewController.TouchMode {
        get { defaults.string(forKey: "touchMode").flatMap(RemoteViewController.TouchMode.init) ?? .trackpad }
        set { defaults.set(newValue.rawValue, forKey: "touchMode") }
    }

    /// Trackpad pointer speed multiplier.
    static var pointerSpeed: CGFloat {
        get { CGFloat(defaults.object(forKey: "pointerSpeed") as? Double ?? 1.2) }
        set { defaults.set(Double(newValue), forKey: "pointerSpeed") }
    }
}
