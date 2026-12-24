import CoreMedia
import os
import QuartzCore
import ScreenCaptureKit
import VideoToolbox

/// Shares this Mac's main display with the peer: ScreenCaptureKit capture, hardware H.264 or
/// HEVC encoding in low-latency mode, frames handed to the core.
///
/// Frame payload: `hevc << 7 | nalLengthSize: u8 | parameterSetCount: u8 | (len: u16 BE,
/// bytes)* | AVCC`. Keyframes carry the parameter sets (HEVC: VPS, SPS, PPS; H.264: SPS,
/// PPS), so the viewer can (re)start decoding at any keyframe.
/// State is confined to `queue` or the main thread, as marked; hence `@unchecked Sendable`.
final class ScreenHost: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let core: Core
    private let queue = DispatchQueue(label: "kvm.screen-host", qos: .userInteractive)
    private var stream: SCStream?
    /// The display being captured, and what the viewer last asked for. Main thread.
    private var capturedDisplay: CGDirectDisplayID = 0
    private var lastParams: VideoParams?
    private var encoder: VTCompressionSession?
    /// The newest captured frame, re-encoded when a keyframe is needed while the screen is
    /// idle (ScreenCaptureKit only delivers frames when something changes).
    private var lastFrame: CVPixelBuffer?
    private var lastFrameTime = CMTime.zero
    private var lastEncodedTime = CMTime.invalid
    /// `lastFrame` came while the encoder was full: it goes in once there is room.
    private var frameWaiting = false
    private var load = EncoderLoad()
    /// Counts encoders, to tell a replaced one's late frames.
    private var encoderNumber = 0
    private let forceKeyframe = OSAllocatedUnfairLock(initialState: true)
    private var starting = false
    /// Counts capture starts, to tell one that was given up on (or stopped) when it finally
    /// returns. Main thread.
    private var attempt = 0
    /// Starts given up on in a row because they took too long. Main thread.
    private var slowStarts = 0
    /// How long ScreenCaptureKit may take to start before trying again. It has hung for
    /// minutes (once, 20 Dec 2026), the viewer black all along and asking again in vain.
    private static let startTimeout: TimeInterval = 10
    private static let maxSlowStarts = 2
    // Adaptive quality, confined to `queue`. `fullSize` is the largest size the viewer
    // accepts; `level` the rung of the quality ladder currently streamed.
    private struct Level: Equatable {
        let scale: Double
        let fps: Int
    }
    /// The captured display's native pixel size.
    private var nativeSize = CGSize.zero
    private var fullSize = CGSize.zero
    private var ladder: [Level] = []
    private var level = 0
    private var targetKbps = 12_000
    private var encoderSize = CGSize.zero
    /// The viewer decodes HEVC: encode with it when this Mac can.
    private var wantsHEVC = false
    /// The viewer wants this Mac's sound too.
    private var wantsAudio = false
    /// Sound is encoded on its own queue, so it never waits behind a video frame.
    private let audioQueue = DispatchQueue(label: "kvm.screen-audio", qos: .userInteractive)
    private let audioEncoder = AudioEncoder()
    /// The frame rate streamed: the rung's, or less when the encoder is too slow for it.
    private var fps: Int { ladder.isEmpty ? 60 : fps(of: ladder[level]) }
    private var appliedFps = 0
    /// What the viewer asked for, and what goes for now (see `penUsed`).
    private var asked = VideoPreference.balanced
    private var maxFps = 60
    private var prefer: VideoPreference { drawing && asked == .balanced ? .frameRate : asked }
    private var drawing = false
    private var drawsUntil = 0.0
    private let penSeen = OSAllocatedUnfairLock(initialState: 0.0)
    /// How long after the last pen event the picture is still for drawing. Long, as going back
    /// and forth between two strokes would cost a new encoder and a keyframe each time.
    private static let drawingLasts = 10.0
    /// Bits per pixel per frame below which a rung looks bad (step down), and the headroom
    /// needed to step back up. Low, because a desktop is mostly static and H.264 spends
    /// almost nothing on unchanged areas.
    private static let minBitsPerPixel = 0.012
    private static let upBitsPerPixel = 0.02
    /// Main thread: whether the screen is being shared.
    var onSharingChanged: ((Bool) -> Void)?
    /// At the login window (`LoginWindowHost`): grab the display a few times a second rather
    /// than capture it with ScreenCaptureKit, which wants a user session. Set once at start.
    static var grabsDisplay = false
    /// Grabbing instead of capturing: main thread; the display it grabs, on `queue`.
    private var grabber: DispatchSourceTimer?
    private var grabbedDisplay: CGDirectDisplayID = 0
    /// The viewer draws the pointer itself: it is left out of the capture and sent on its
    /// own (`CursorSource`). Main thread; `capturesCursor` is its opposite, on `queue`.
    private var sendsCursor = false
    private var capturesCursor = true
    private lazy var cursor = CursorSource(core: core) { [weak self] in self?.capturedDisplay ?? CGMainDisplayID() }

    init(core: Core) {
        self.core = core
        super.init()
        audioEncoder.onPayload = { [core] in core.sendAudio($0) }
        NotificationCenter.default.addObserver(forName: Settings.sharingResolutionChanged, object: nil, queue: .main) { [weak self] _ in
            guard let self, isSharing, let lastParams else { return }
            start(lastParams)
        }
    }

    var isSharing: Bool { stream != nil || grabber != nil }

    /// Main thread.
    func start(_ params: VideoParams) {
        lastParams = params
        if stream != nil || grabber != nil {
            // Already streaming: the viewer changed its settings, window size or display.
            let display = target(for: params)
            updateCursor(params)
            if display != capturedDisplay {
                switchDisplay(to: display, params: params)
            } else {
                let fitted = ScreenHost.fittedSize(of: display)
                queue.async { [self] in
                    if let fitted { nativeSize = fitted }
                    reconfigure(params)
                }
            }
            return
        }
        guard !starting else { return }
        guard ScreenHost.grabsDisplay || Permissions.screenRecording else {
            Log.warn("screen sharing requested but Screen Recording is not granted")
            Permissions.requestScreenRecording()
            return
        }
        starting = true
        attempt += 1
        let mine = attempt
        Task { @MainActor in
            do {
                guard try await begin(params, attempt: mine) else { return } // given up on
                starting = false
                slowStarts = 0
                onSharingChanged?(true)
            } catch {
                guard mine == attempt else { return }
                starting = false
                Log.warn("starting screen capture: \(error)")
                stop()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.startTimeout) { [weak self] in
            self?.startTookTooLong(mine)
        }
    }

    /// Main thread: start `mine` hasn't finished. Starts it again, which a late return of
    /// this one then can't disturb; after a couple of tries, waits for the last one instead
    /// (if ScreenCaptureKit serves them one at a time, giving up on all would never share).
    private func startTookTooLong(_ mine: Int) {
        guard starting, mine == attempt else { return }
        guard slowStarts < Self.maxSlowStarts, let params = lastParams else {
            Log.warn("screen capture still hasn't started: waiting for it")
            return
        }
        slowStarts += 1
        Log.warn("screen capture didn't start within \(Int(Self.startTimeout)) s: trying again")
        starting = false
        start(params)
    }

    /// Main thread.
    func stop() {
        let wasSharing = isSharing
        // A start still under way is stopped too, when it returns.
        attempt += 1
        starting = false
        slowStarts = 0
        let stream = self.stream
        self.stream = nil
        grabber?.cancel()
        grabber = nil
        capturedDisplay = 0
        cursor.stop()
        sendsCursor = false
        VirtualDisplay.shared.remove(owner: self)
        stream?.stopCapture { _ in }
        audioQueue.async { [self] in audioEncoder.reset() }
        queue.async { [self] in
            if let encoder { VTCompressionSessionInvalidate(encoder) }
            encoder = nil
            lastFrame = nil
            fullSize = .zero
            nativeSize = .zero
            level = 0
        }
        if wasSharing {
            Log.info("screen sharing stopped")
            onSharingChanged?(false)
        }
    }

    func requestKeyframe() {
        forceKeyframe.withLock { $0 = true }
        queue.async { [self] in
            if let frame = lastFrame { encode(frame, at: CMClockGetTime(CMClockGetHostTimeClock())) }
        }
    }

    /// Main thread: the viewer picked another display; capture it without restarting.
    private func switchDisplay(to id: CGDirectDisplayID, params: VideoParams) {
        if grabber != nil {
            capturedDisplay = id
            let native = ScreenHost.pixelSize(of: id)
            queue.async { [self] in
                grabbedDisplay = id
                nativeSize = native
                reconfigure(params)
            }
            return
        }
        Task { @MainActor in
            do {
                let display = try await ScreenHost.scDisplay(id)
                try await stream?.updateContentFilter(SCContentFilter(display: display, excludingWindows: []))
                capturedDisplay = display.displayID
                // Capture has moved off a virtual display we let go: unplug it now.
                if VirtualDisplay.shared.released, display.displayID != VirtualDisplay.shared.id {
                    VirtualDisplay.shared.remove(owner: self)
                }
                let native = ScreenHost.nativeSize(of: display)
                queue.async { [self] in
                    nativeSize = native
                    reconfigure(params)
                }
                Log.info("screen sharing display -> \(display.displayID)")
            } catch {
                Log.warn("switching display: \(error)")
            }
        }
    }

    /// Main thread: displays changed; if ours went away, fall back to the main display.
    func displaysChanged() {
        guard stream != nil, let params = lastParams else { return }
        let wanted = target(for: params)
        if wanted != capturedDisplay {
            switchDisplay(to: wanted, params: params)
        }
    }

    /// Main thread: the display to capture for `params`. With `fitHost`, a virtual display
    /// at the viewer's size or shape that the main display mirrors. Otherwise ours (if any)
    /// goes: right away, or once capture has moved off it (removing a display while it is
    /// captured stops the capture).
    private func target(for params: VideoParams) -> CGDirectDisplayID {
        let virtual = VirtualDisplay.shared
        let size = CGSize(width: params.maxWidth, height: params.maxHeight)
        let textScale = params.textSize.scale
        if params.fitHost == .extend,
           let id = virtual.fit(to: size, shapeOnly: false, mirror: false, textScale: textScale, owner: self) {
            // The extra screen stays while the viewer looks at the others too.
            return params.display == 0 ? id : Displays.resolve(params.display)
        }
        if params.fitHost != .off, params.fitHost != .extend, params.display == 0,
           let id = virtual.fit(to: size, shapeOnly: params.fitHost == .shape, textScale: textScale, owner: self) {
            return id
        }
        // Also at the default size, to draw a HiDPI main display at 1x while it is viewed.
        if params.fitHost == .off, params.display == 0,
           params.textSize != .standard || (Settings.sharesAtStandardResolution && virtual.mainIsHiDPI),
           let id = virtual.fitLikeMain(textScale: textScale, owner: self) {
            return id
        }
        guard stream != nil, capturedDisplay == virtual.id, let physical = virtual.release(owner: self) else {
            virtual.remove(owner: self)
            return Displays.resolve(params.display)
        }
        return params.display == 0 ? physical : Displays.resolve(params.display)
    }

    /// Main thread: the size the virtual display was set to, if `id` is it. Its display
    /// mode can lag behind a resize.
    private static func fittedSize(of id: CGDirectDisplayID) -> CGSize? {
        id == VirtualDisplay.shared.id ? VirtualDisplay.shared.pixelSize : nil
    }

    private static func scDisplay(_ id: CGDirectDisplayID) async throws -> SCDisplay {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard let display = content.displays.first(where: { $0.displayID == id })
            ?? content.displays.first(where: { $0.displayID == CGMainDisplayID() })
            ?? content.displays.first else {
            throw CoreError(description: "no display to capture")
        }
        return display
    }

    private static func nativeSize(of display: SCDisplay) -> CGSize {
        if let fitted = fittedSize(of: display.displayID) { return fitted }
        let mode = CGDisplayCopyDisplayMode(display.displayID)
        return CGSize(width: Double(mode?.pixelWidth ?? display.width), height: Double(mode?.pixelHeight ?? display.height))
    }

    /// False if `attempt` was given up on or stopped meanwhile: nothing of it is kept.
    @MainActor
    private func begin(_ params: VideoParams, attempt: Int) async throws -> Bool {
        if ScreenHost.grabsDisplay {
            let id = target(for: params)
            if ScreenHost.grab(id) != nil {
                try beginGrabbing(id, params)
                return true
            }
            Log.warn("grabbing display \(id) failed: trying ScreenCaptureKit")
        }
        let display = try await ScreenHost.scDisplay(target(for: params))
        guard attempt == self.attempt else { return false }
        capturedDisplay = display.displayID
        sendsCursor = wantsCursorSent(params)
        let capturesCursor = !sendsCursor
        // Native pixel size, scaled down to fit what the viewer asked for.
        let native = ScreenHost.nativeSize(of: display)
        let full = ScreenHost.fit(native, params)
        let start = queue.sync { () -> Level in
            wantsHEVC = params.hevc
            wantsAudio = params.audio
            self.capturesCursor = capturesCursor
            nativeSize = native
            fullSize = full
            asked = params.prefer
            maxFps = max(params.fps, 1)
            ladder = ScreenHost.ladder(maxFps: maxFps, prefer: prefer)
            level = pick(current: 0)
            appliedFps = fps
            return Level(scale: ladder[level].scale, fps: fps)
        }
        let width = Int(full.width * start.scale) & ~1
        let height = Int(full.height * start.scale) & ~1
        let config = ScreenHost.configuration(width: width, height: height, fps: start.fps, audio: params.audio,
                                              cursor: capturesCursor)

        let encoder = try queue.sync { try makeEncoder(width: width, height: height) }
        queue.sync {
            // One from a start given up on, still waiting for its capture.
            if let old = self.encoder { VTCompressionSessionInvalidate(old) }
            self.encoder = encoder
            self.encoderSize = CGSize(width: width, height: height)
        }
        forceKeyframe.withLock { $0 = true }

        let stream = SCStream(filter: SCContentFilter(display: display, excludingWindows: []),
                              configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioQueue)
        try await stream.startCapture()
        guard attempt == self.attempt else {
            Log.info("a screen capture start finished too late: discarded")
            try? await stream.stopCapture()
            return false
        }
        self.stream = stream
        if sendsCursor { cursor.start() }
        Log.info("screen sharing started: \(width)x\(height) @ \(start.fps) fps, \(targetKbps) kbit/s (up to \(params.bitrateKbps))"
                 + "\(params.hevc ? ", HEVC if available" : "")\(params.audio ? ", with sound" : "")"
                 + "\(sendsCursor ? ", pointer drawn by the viewer" : "")")
        return true
    }

    /// Main thread: whether to leave the pointer out of the picture and send it on its own:
    /// when the viewer draws it and the link carries its positions. Not at the login window,
    /// whose grabs draw it in.
    private func wantsCursorSent(_ params: VideoParams) -> Bool {
        params.drawsCursor && !ScreenHost.grabsDisplay && core.cursorSupported
    }

    /// Main thread, while streaming: the viewer asked anew. It may have no pointer image
    /// (a new window), or no longer draw the pointer.
    private func updateCursor(_ params: VideoParams) {
        guard grabber == nil else { return }
        let sends = wantsCursorSent(params)
        if sends { cursor.start() } else { cursor.stop() }
        guard sends != sendsCursor else { return }
        sendsCursor = sends
        Log.info(sends ? "the viewer draws the pointer" : "the pointer is in the picture again")
        queue.async { [self] in capturesCursor = !sends } // applied by `reconfigure`, which follows
    }

    /// Any thread: the core adapted the bitrate to the link.
    func setBitrate(_ kbps: Int) {
        queue.async { [self] in
            targetKbps = kbps
            if let encoder { applyBitrate(encoder) }
            guard fullSize != .zero else { return } // not started yet: used when it starts
            retune()
        }
    }

    /// Any thread: the viewer's stylus is near or drawing. A stroke has to follow the hand:
    /// unless the viewer chose otherwise, frames come before sharpness for a while.
    func penUsed() {
        let now = CACurrentMediaTime()
        let news = penSeen.withLock { last -> Bool in // it comes many times a second
            guard now - last > 0.5 else { return false }
            last = now
            return true
        }
        guard news else { return }
        queue.async { [self] in
            drawsUntil = now + ScreenHost.drawingLasts
            guard !drawing else { return }
            setDrawing(true)
            endDrawingWhenIdle()
        }
    }

    /// On `queue`.
    private func endDrawingWhenIdle() {
        queue.asyncAfter(deadline: .now() + max(drawsUntil - CACurrentMediaTime(), 0.1)) { [weak self] in
            guard let self else { return }
            if CACurrentMediaTime() < drawsUntil { endDrawingWhenIdle() } else { setDrawing(false) }
        }
    }

    /// On `queue`.
    private func setDrawing(_ on: Bool) {
        let before = prefer
        drawing = on
        guard prefer != before, encoder != nil, fullSize != .zero else { return }
        ladder = ScreenHost.ladder(maxFps: maxFps, prefer: prefer)
        level = 0
        let next = pick(current: 0)
        let size = CGSize(width: Int(fullSize.width * ladder[next].scale) & ~1, height: Int(fullSize.height * ladder[next].scale) & ~1)
        if size == encoderSize, fps(of: ladder[next]) == appliedFps { level = next } else { change(to: next) }
    }

    /// On `queue`: the bitrate or the encoder's budget changed: stream what fits them now.
    private func retune() {
        let next = pick(current: level)
        if next != level || fps != appliedFps { change(to: next) }
    }

    /// The display's size scaled down to fit the viewer's maximum, never up.
    private static func fit(_ native: CGSize, _ params: VideoParams) -> CGSize {
        let scale = min(1, Double(params.maxWidth) / native.width, Double(params.maxHeight) / native.height)
        return CGSize(width: max(native.width * scale, 320), height: max(native.height * scale, 200))
    }

    /// Rungs from best to most economical. Balanced halves the frame rate before giving up
    /// resolution, so text stays sharp; the other preferences protect one side further.
    private static func ladder(maxFps: Int, prefer: VideoPreference) -> [Level] {
        let low = min(maxFps, 30)
        let rungs: [Level] = switch prefer {
        case .balanced:
            [Level(scale: 1, fps: maxFps), Level(scale: 1, fps: low), Level(scale: 0.75, fps: low), Level(scale: 0.5, fps: low)]
        case .resolution:
            [Level(scale: 1, fps: maxFps), Level(scale: 1, fps: min(maxFps, 20)), Level(scale: 1, fps: min(maxFps, 15)),
             Level(scale: 0.75, fps: min(maxFps, 15))]
        case .frameRate:
            [Level(scale: 1, fps: maxFps), Level(scale: 0.75, fps: maxFps), Level(scale: 0.5, fps: maxFps), Level(scale: 0.5, fps: low)]
        }
        return rungs.reduce(into: []) { out, rung in if out.last != rung { out.append(rung) } }
    }

    /// On `queue`: new viewer settings while streaming.
    private func reconfigure(_ params: VideoParams) {
        guard nativeSize != .zero else { return }
        if params.hevc != wantsHEVC {
            wantsHEVC = params.hevc
            encoderSize = .zero // a new encoder for the other codec
        }
        wantsAudio = params.audio // applied with the capture settings below
        fullSize = ScreenHost.fit(nativeSize, params)
        asked = params.prefer
        maxFps = max(params.fps, 1)
        ladder = ScreenHost.ladder(maxFps: maxFps, prefer: prefer)
        let next = pick(current: 0)
        Log.info("viewer settings: up to \(params.maxWidth)x\(params.maxHeight) @ \(params.fps) fps, \(params.bitrateKbps) kbit/s, prefer \(params.prefer)")
        change(to: next)
        forceKeyframe.withLock { $0 = true }
    }

    /// The best rung the bitrate and the encoder can sustain, with hysteresis between rungs.
    private func pick(current: Int) -> Int {
        // Below this, a smaller picture is better than fewer frames.
        let slowest = switch prefer {
        case .balanced: 24
        case .resolution: 15
        case .frameRate: 45
        }
        for (i, rung) in ladder.enumerated() {
            let rate = fps(of: rung)
            let bpp = Double(targetKbps) * 1000 / Double(rate) / pixels(of: rung)
            let needed = i < current ? ScreenHost.upBitsPerPixel : ScreenHost.minBitsPerPixel
            if (bpp >= needed && rate >= min(rung.fps, slowest)) || i == ladder.count - 1 { return i }
        }
        return current
    }

    private func pixels(of rung: Level) -> Double {
        fullSize.width * rung.scale * fullSize.height * rung.scale
    }

    private func fps(of rung: Level) -> Int {
        load.fps(upTo: rung.fps, pixels: pixels(of: rung))
    }

    private static func configuration(width: Int, height: Int, fps: Int, audio: Bool, cursor: Bool) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.capturesAudio = audio
        config.sampleRate = Int(AudioStream.sampleRate)
        config.channelCount = Int(AudioStream.channels)
        config.excludesCurrentProcessAudio = true
        config.width = width
        config.height = height
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        config.showsCursor = cursor
        config.queueDepth = 5 // two being encoded, the last one kept, and room for the next
        return config
    }

    /// On `queue`: switch rungs. A new size needs a new encoder (and a keyframe); a new
    /// frame rate only a capture and encoder setting.
    private func change(to next: Int) {
        let rung = ladder[next]
        let width = Int(fullSize.width * rung.scale) & ~1
        let height = Int(fullSize.height * rung.scale) & ~1
        let resize = CGSize(width: width, height: height) != encoderSize
        level = next
        let fps = self.fps
        appliedFps = fps
        if resize {
            guard let newEncoder = try? makeEncoder(width: width, height: height) else { return }
            if let encoder { VTCompressionSessionInvalidate(encoder) }
            encoder = newEncoder
            encoderSize = CGSize(width: width, height: height)
            lastFrame = nil
            forceKeyframe.withLock { $0 = true }
        } else if let encoder {
            VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: fps as CFNumber)
        }
        Log.info("screen sharing quality -> \(width)x\(height) @ \(fps) fps for \(targetKbps) kbit/s\(fps < rung.fps ? " (as fast as this Mac encodes)" : "")")
        let config = ScreenHost.configuration(width: width, height: height, fps: fps, audio: wantsAudio, cursor: capturesCursor)
        DispatchQueue.main.async { [self] in
            stream?.updateConfiguration(config) { error in
                if let error { Log.warn("changing capture settings: \(error)") }
            }
        }
    }

    /// On `queue`. The cap keeps bursts (keyframes) from overshooting the link by much.
    private func applyBitrate(_ session: VTCompressionSession) {
        let bps = targetKbps * 1000
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bps as CFNumber)
        let limits = [bps / 8 * 3 / 2, 1] as CFArray // bytes per second, measured over 1 s
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits)
    }

    /// On `queue`.
    /// HEVC when the viewer asked for it and this Mac encodes it in low-latency mode,
    /// otherwise H.264.
    private func makeEncoder(width: Int, height: Int) throws -> VTCompressionSession {
        if wantsHEVC, let session = ScreenHost.makeSession(kCMVideoCodecType_HEVC, width: width, height: height) {
            return configure(session)
        }
        guard let session = ScreenHost.makeSession(kCMVideoCodecType_H264, width: width, height: height) else {
            throw CoreError(description: "creating the H.264 encoder failed")
        }
        return configure(session)
    }

    private static func makeSession(_ codec: CMVideoCodecType, width: Int, height: Int) -> VTCompressionSession? {
        let spec = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: kCFBooleanTrue] as CFDictionary
        var session: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height),
            codecType: codec, encoderSpecification: spec,
            imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &session)
        guard status == noErr, let session else {
            Log.warn("creating the \(codec == kCMVideoCodecType_HEVC ? "HEVC" : "H.264") encoder failed (\(status))")
            return nil
        }
        return session
    }

    private func configure(_ session: VTCompressionSession) -> VTCompressionSession {
        let props: [CFString: Any] = [
            kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_AllowFrameReordering: false,
            kVTCompressionPropertyKey_ExpectedFrameRate: fps,
            // Keyframes are sent on demand (start, loss, backpressure), so allow long gaps.
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: 30,
        ]
        for (key, value) in props {
            VTSessionSetProperty(session, key: key, value: value as CFTypeRef)
        }
        applyBitrate(session)
        VTCompressionSessionPrepareToEncodeFrames(session)
        encoderNumber += 1
        load.encoderReplaced()
        frameWaiting = false
        return session
    }

    // MARK: Grabbing (login window)

    private typealias CreateImage = @convention(c) (CGDirectDisplayID) -> Unmanaged<CGImage>?
    /// CGDisplayCreateImage: gone from the SDK, still in CoreGraphics, and what works
    /// before anyone logs in.
    private static let createImage: CreateImage? = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "CGDisplayCreateImage")
        .map { unsafeBitCast($0, to: CreateImage.self) }

    private static func grab(_ id: CGDirectDisplayID) -> CGImage? {
        createImage?(id)?.takeRetainedValue()
    }

    private static func pixelSize(of id: CGDirectDisplayID) -> CGSize {
        if let mode = CGDisplayCopyDisplayMode(id) { return CGSize(width: mode.pixelWidth, height: mode.pixelHeight) }
        return CGSize(width: CGDisplayPixelsWide(id), height: CGDisplayPixelsHigh(id))
    }

    @MainActor
    private func beginGrabbing(_ id: CGDirectDisplayID, _ params: VideoParams) throws {
        capturedDisplay = id
        let native = ScreenHost.pixelSize(of: id)
        let full = ScreenHost.fit(native, params)
        let start = queue.sync { () -> Level in
            wantsHEVC = params.hevc
            wantsAudio = false
            nativeSize = native
            fullSize = full
            grabbedDisplay = id
            asked = params.prefer
            maxFps = 10
            ladder = ScreenHost.ladder(maxFps: maxFps, prefer: prefer)
            level = pick(current: 0)
            appliedFps = fps
            return Level(scale: ladder[level].scale, fps: fps)
        }
        let width = Int(full.width * start.scale) & ~1
        let height = Int(full.height * start.scale) & ~1
        let encoder = try queue.sync { try makeEncoder(width: width, height: height) }
        queue.sync {
            self.encoder = encoder
            self.encoderSize = CGSize(width: width, height: height)
        }
        forceKeyframe.withLock { $0 = true }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(100))
        timer.setEventHandler { [weak self] in self?.grabFrame() }
        timer.resume()
        grabber = timer
        Log.info("screen sharing started (grabbing): \(width)x\(height), \(targetKbps) kbit/s")
    }

    /// On `queue`: one grab, scaled to the encoder's size, with the pointer drawn in.
    private func grabFrame() {
        let width = Int(encoderSize.width), height = Int(encoderSize.height)
        guard width > 0, height > 0, let image = ScreenHost.grab(grabbedDisplay) else { return }
        var buffer: CVPixelBuffer?
        let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary] as CFDictionary
        guard CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA, attributes, &buffer) == kCVReturnSuccess,
              let buffer else { return }
        CVPixelBufferLockBaseAddress(buffer, [])
        if let context = CGContext(data: CVPixelBufferGetBaseAddress(buffer), width: width, height: height,
                                   bitsPerComponent: 8, bytesPerRow: CVPixelBufferGetBytesPerRow(buffer),
                                   space: CGColorSpaceCreateDeviceRGB(),
                                   bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue) {
            context.interpolationQuality = .medium
            context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
            drawPointer(in: context, width: width, height: height)
        }
        CVPixelBufferUnlockBaseAddress(buffer, [])
        take(buffer, at: CMClockGetTime(CMClockGetHostTimeClock()))
    }

    /// A grab has no pointer: draw an arrow where it is.
    private func drawPointer(in context: CGContext, width: Int, height: Int) {
        guard let location = CGEvent(source: nil)?.location else { return }
        let bounds = CGDisplayBounds(grabbedDisplay)
        guard bounds.width > 0, bounds.contains(location) else { return }
        let scale = CGFloat(width) / bounds.width
        let x = (location.x - bounds.minX) * scale
        let y = CGFloat(height) - (location.y - bounds.minY) * scale // the context is bottom-up
        let s = max(scale, 0.5)
        let arrow = CGMutablePath()
        arrow.move(to: CGPoint(x: x, y: y))
        arrow.addLine(to: CGPoint(x: x, y: y - 17 * s))
        arrow.addLine(to: CGPoint(x: x + 4.5 * s, y: y - 13 * s))
        arrow.addLine(to: CGPoint(x: x + 7.5 * s, y: y - 19.5 * s))
        arrow.addLine(to: CGPoint(x: x + 10 * s, y: y - 18.5 * s))
        arrow.addLine(to: CGPoint(x: x + 7 * s, y: y - 12 * s))
        arrow.addLine(to: CGPoint(x: x + 12 * s, y: y - 12 * s))
        arrow.closeSubpath()
        context.addPath(arrow)
        context.setFillColor(CGColor(gray: 0, alpha: 1))
        context.setStrokeColor(CGColor(gray: 1, alpha: 1))
        context.setLineWidth(1.2 * s)
        context.drawPath(using: .fillStroke)
    }

    // MARK: Capture (on `queue`)

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        if type == .audio { // on `audioQueue`
            if sampleBuffer.isValid { audioEncoder.encode(sampleBuffer) }
            return
        }
        guard type == .screen, sampleBuffer.isValid, let frame = sampleBuffer.imageBuffer else { return }
        // Skip "idle"/"blank" status updates that carry no new content.
        if let info = (CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first,
           let raw = info[.status] as? Int, SCFrameStatus(rawValue: raw) != .complete {
            return
        }
        take(frame, at: sampleBuffer.presentationTimeStamp)
    }

    /// A newly captured frame.
    private func take(_ frame: CVPixelBuffer, at time: CMTime) {
        lastFrame = frame
        lastFrameTime = time
        encode(frame, at: time, new: true)
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        Log.warn("screen capture stopped: \(error)")
        DispatchQueue.main.async { self.stop() }
    }

    /// `new`: just captured, not one encoded again or late.
    private func encode(_ frame: CVPixelBuffer, at time: CMTime, new: Bool = false) {
        guard let encoder else { return }
        // Link busy: skip this frame before encoding, so the next can still build on the
        // last one sent (an encoded frame refused later would force a large keyframe).
        guard core.videoCanSend() else { return }
        // During a resolution change, frames of the old size are still in flight.
        guard CVPixelBufferGetWidth(frame) == Int(encoderSize.width),
              CVPixelBufferGetHeight(frame) == Int(encoderSize.height) else { return }
        // Counted only here: a frame skipped for the link says nothing about the encoder.
        if new, load.captured(pixels: encoderSize.width * encoderSize.height, fps: fps, now: CACurrentMediaTime()) {
            retune()
            guard encoder === self.encoder else { return } // a new size: this frame no longer fits
        }
        // Encoder behind: keep only the newest frame for when it has room (see `EncoderLoad`).
        guard load.hasRoom(now: CACurrentMediaTime()) else {
            frameWaiting = true
            return
        }
        frameWaiting = false
        let key = forceKeyframe.withLock { k -> Bool in
            defer { k = false }
            return k
        }
        let options = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
        load.began(now: CACurrentMediaTime())
        // Always later than the one before, also for a frame encoded again.
        let time = lastEncodedTime.isValid ? max(time, lastEncodedTime + CMTime(value: 1, timescale: 1000)) : time
        lastEncodedTime = time
        let number = encoderNumber
        let status = VTCompressionSessionEncodeFrame(
            encoder, imageBuffer: frame, presentationTimeStamp: time, duration: .invalid,
            frameProperties: options, infoFlagsOut: nil
        ) { [weak self] status, _, sample in
            guard let self else { return }
            queue.async { self.encoderFinished(number) }
            guard status == noErr, let sample else { return }
            self.send(sample)
        }
        if status != noErr { load.finished(now: CACurrentMediaTime()) } // the handler isn't called then
    }

    /// On `queue`: a frame left encoder `number`.
    private func encoderFinished(_ number: Int) {
        guard number == encoderNumber else { return }
        load.finished(now: CACurrentMediaTime())
        if frameWaiting, let lastFrame { encode(lastFrame, at: lastFrameTime) }
    }

    private func send(_ sample: CMSampleBuffer) {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
        let keyframe = !(attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false)
        guard let block = sample.dataBuffer, let format = sample.formatDescription else { return }

        var payload = Data()
        var nalLength: Int32 = 4
        var parameterSets: [Data] = []
        let hevc = CMFormatDescriptionGetMediaSubType(format) == kCMVideoCodecType_HEVC
        let parameterSet = hevc ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex
                                : CMVideoFormatDescriptionGetH264ParameterSetAtIndex
        if keyframe {
            var count = 0
            parameterSet(format, 0, nil, nil, &count, &nalLength)
            for i in 0..<count {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                if parameterSet(format, i, &pointer, &size, nil, nil) == noErr, let pointer {
                    parameterSets.append(Data(bytes: pointer, count: size))
                }
            }
        }
        payload.append(UInt8(nalLength) | (hevc ? 0x80 : 0))
        payload.append(UInt8(parameterSets.count))
        for set in parameterSets {
            payload.append(UInt8(set.count >> 8))
            payload.append(UInt8(set.count & 0xFF))
            payload.append(set)
        }
        let length = CMBlockBufferGetDataLength(block)
        var bytes = Data(count: length)
        bytes.withUnsafeMutableBytes { raw in
            _ = CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: raw.baseAddress!)
        }
        payload.append(bytes)

        if !core.sendVideoFrame(payload, keyframe: keyframe) {
            // Refused (link behind): the next frame must not depend on this one.
            forceKeyframe.withLock { $0 = true }
        }
    }
}
