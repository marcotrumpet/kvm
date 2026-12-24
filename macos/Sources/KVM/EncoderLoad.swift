import Foundation

/// Keeps screen sharing within what this Mac's video encoder can do. An older one can't
/// encode a large picture 60 times a second: frames would queue up in it, and the viewer
/// would see the past. So only a few are let in at a time, and when that keeps costing
/// frames, the speed measured becomes a budget for the stream's frame rate and size.
/// The speed is what it does while it has something to do: a screen that changes in bursts
/// (a stroke being drawn) gives it few frames a second, which says nothing about it.
/// Not thread safe; times are in seconds, on any steady clock.
struct EncoderLoad {
    /// Frames in the encoder at once. Two keep it busy; one more only adds delay.
    static let maxInside = 2
    /// A frame not back after this long is taken for lost, so the picture can't freeze.
    private static let lostAfter = 1.0
    /// Losing this share of the frames for `slowWindows` seconds in a row is being too slow.
    private static let slowShare = 0.1
    private static let slowWindows = 2
    /// How long all must go well before trying a bigger budget; doubles when that fails. Short
    /// at first: capturing too many frames slows the encoder itself, so the first budget
    /// measured is too low.
    private static let firstRetry = 5.0
    private static let lastRetry = 240.0

    /// Pixels per second the encoder manages; nil while it has kept up with everything.
    private(set) var budget: Double?

    private var inside = 0
    private var lastBegan = -Double.infinity
    private var windowStart: Double?
    private var offered = 0
    private var encoded = 0
    /// Frames that came out in this window, and how long any were inside.
    private var done = 0
    private var busy = 0.0
    private var busySince: Double?
    private var slow = 0
    private var goodSince: Double?
    private var retry = EncoderLoad.firstRetry
    /// The budget before the last raise, to go back to if that was too much.
    private var lastGood: Double?

    /// Whether a frame may go in now.
    func hasRoom(now: Double) -> Bool {
        inside < EncoderLoad.maxInside || now - lastBegan > EncoderLoad.lostAfter
    }

    mutating func began(now: Double) {
        if now - lastBegan > EncoderLoad.lostAfter { inside = 0 }
        if inside == 0 { busySince = now }
        inside += 1
        encoded += 1
        lastBegan = now
    }

    mutating func finished(now: Double) {
        guard inside > 0 else { return }
        done += 1
        inside -= 1
        if inside == 0, let since = busySince {
            busy += now - since
            busySince = nil
        }
    }

    /// A new encoder: what was inside the old one is gone. The budget holds.
    mutating func encoderReplaced() {
        inside = 0
        busySince = nil
        restartWindow(nil)
        slow = 0
    }

    /// A new frame of `pixels` was captured, streaming at up to `fps`. True when the budget
    /// changed.
    mutating func captured(pixels: Double, fps: Int, now: Double) -> Bool {
        guard let start = windowStart, now - start < 2 else { // the first, or after a still screen
            restartWindow(now)
            offered = 1
            return false
        }
        offered += 1
        let elapsed = now - start
        guard elapsed >= 1 else { return false }
        defer { restartWindow(now) }

        let working = busy + (busySince.map { now - $0 } ?? 0)
        let speed = done >= 3 && working > 0 ? Double(done) / working * pixels : nil
        let lost = offered - encoded
        // Fast enough for the frames wanted: those lost came all at once.
        guard lost >= 3, Double(lost) >= Double(offered) * EncoderLoad.slowShare,
              let speed, speed < Double(fps) * pixels else {
            slow = 0
            return raiseIfSteady(pixels: pixels, fps: fps, speed: speed, now: now)
        }
        goodSince = nil
        slow += 1
        guard slow >= EncoderLoad.slowWindows else { return false }
        slow = 0
        if let lastGood {
            retry = min(retry * 2, EncoderLoad.lastRetry)
            budget = lastGood
        } else {
            // Measured while overloaded, which slows the encoder too: from a budget that
            // was fine until now, go down in steps.
            budget = max(speed * 0.95, (budget ?? 0) * 0.85)
        }
        lastGood = nil
        return true
    }

    /// The frame rate, up to `fps`, that the budget allows at `pixels`.
    func fps(upTo fps: Int, pixels: Double) -> Int {
        guard let budget, pixels > 0 else { return fps }
        return min(fps, max(Int(budget / pixels), 5))
    }

    private mutating func restartWindow(_ now: Double?) {
        windowStart = now
        offered = 0
        encoded = 0
        done = 0
        busy = 0
        if busySince != nil { busySince = now }
    }

    /// The encoder may have been busy with something else: after a good while, try more.
    private mutating func raiseIfSteady(pixels: Double, fps: Int, speed: Double?, now: Double) -> Bool {
        guard let budget else { return false }
        guard let since = goodSince else {
            goodSince = now
            return false
        }
        // Measured faster than the budget: up to that, even if few frames come.
        if let speed, speed * 0.9 > budget * 1.15, now - since >= retry * 0.4 {
            goodSince = now
            lastGood = budget
            self.budget = speed * 0.9
            return true
        }
        // Only a stream that uses its budget shows that the budget is enough.
        guard now - since >= retry, Double(offered) >= Double(fps) * 0.7 else { return false }
        goodSince = now
        guard budget < Double(fps) * pixels * 2 else { // it hasn't held anything back for long
            self.budget = nil
            lastGood = nil
            retry = EncoderLoad.firstRetry
            return true
        }
        if lastGood != nil { retry = EncoderLoad.firstRetry } // the last raise held: go on
        lastGood = budget
        self.budget = budget * 1.15
        return true
    }
}
