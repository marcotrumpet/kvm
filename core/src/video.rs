//! Screen video transport. The platform app captures and encodes; this module moves the
//! encoded frames and decides the bitrate.
//!
//! Each frame travels on its own unidirectional QUIC stream at a priority below the
//! control stream, so video never delays input and a slow frame never blocks the next
//! one at the transport level. Frame payloads are opaque to the core.
//!
//! Stream layout: `STREAM_VIDEO: u8 | seq: u64 LE | flags: u8 | payload`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::Connection;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, trace};

use crate::protocol::STREAM_VIDEO;

/// Frames sent but not yet acknowledged. On Wi-Fi a frame takes 20-40 ms to be
/// acknowledged, so at 60 fps 2-3 are in flight normally; beyond this the link is behind.
/// The app checks [`VideoSender::can_send`] before encoding and skips the frame instead,
/// which needs no keyframe (the encoder never saw it).
const MAX_IN_FLIGHT: usize = 6;
/// Below the control stream's priority.
const VIDEO_PRIORITY: i32 = -10;
pub(crate) const CONTROL_PRIORITY: i32 = 10;
/// Cursor images: after input, before everything else (they are small and rare).
pub(crate) const CURSOR_PRIORITY: i32 = 0;
pub(crate) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// How long a later frame waits for a missing earlier one before the gap counts as loss.
const GAP_TIMEOUT: Duration = Duration::from_millis(40);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(300);
const FLAG_KEYFRAME: u8 = 1;

/// How often the bitrate is reconsidered.
pub(crate) const RATE_TICK: Duration = Duration::from_millis(500);
const MIN_KBPS: u32 = 1_000;
const START_KBPS: u32 = 12_000;
/// Through a relay server. The public ones carry about 350 kbit/s per connection; anything over
/// that queues up in front of the heartbeats, and of the messages that find a direct path.
const RELAY_MIN_KBPS: u32 = 150;
const RELAY_START_KBPS: u32 = 250;
/// Frames are tiny at that rate and the way is long: more of them are on it at once.
const RELAY_MAX_IN_FLIGHT: usize = 16;
/// Extra delivery delay (over the best seen) that counts as queueing, at least. Wi-Fi
/// jitter alone reaches 20-30 ms, so this has to sit above it.
const QUEUEING_THRESHOLD_MS: f64 = 40.0;
/// Delay-based congestion must persist this many ticks: one jitter spike is not a queue.
const DELAY_TICKS: u32 = 2;
/// Skipped frames per tick (the app found the link busy) that count as congestion.
const BUSY_THRESHOLD: u32 = 3;
const DECREASE: f64 = 0.75;
/// Until the first congestion, climb fast to find the link's capacity; then gently.
const SLOW_START_INCREASE: f64 = 1.3;
const INCREASE: f64 = 1.06;
/// After backing off, wait this long before probing upwards again.
const HOLD_AFTER_DECREASE: Duration = Duration::from_secs(2);

/// What the viewer asks the host to stream. `bitrate_kbps` is the ceiling; the host
/// adapts below it. Asking again while streaming updates the stream in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoParams {
    pub max_width: u16,
    pub max_height: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    /// What to give up first when bits run short: 0 balanced, 1 frame rate (keep text
    /// sharp), 2 resolution (keep motion smooth).
    pub prefer: u8,
    /// Which of the host's displays (an id from its display list); 0 is the main one.
    pub display: u32,
    /// Re-lay out the host's main display (a virtual display mirroring it) instead of only
    /// scaling the picture: 1 at `max_width` x `max_height`, 2 at that aspect ratio but the
    /// host's own number of pixels (so a zoomed-in viewer can ask for more); 0 off. Ignored
    /// for other displays. (A `u8` that was a `bool`: same encoding for 0 and 1.)
    pub fit_host: u8,
    /// Codecs the viewer decodes besides H.264: bit 0 HEVC (`CODEC_HEVC`). Bit 1
    /// (`DRAWS_CURSOR`) isn't a codec: the viewer draws the host's pointer itself from
    /// `Datagram::Cursor` and `CursorImage`, so the host may leave it out of the picture.
    /// Hosts that predate it ignore the bit and keep drawing the pointer into the picture.
    /// Bit 2 (`TEXT_FOCUS`) isn't one either: while the viewer controls the host, the host
    /// says when a text field gets or loses the keyboard focus (`Control::TextFocus`), so a
    /// touch screen can show its keyboard. Hosts that predate it ignore the bit.
    pub codecs: u8,
    /// Also stream the host's sound (as `Datagram::Audio`).
    pub audio: bool,
    /// How big the host draws its main display's desktop while viewed (a macOS host does it
    /// with a virtual display, whatever `fit_host` is): `TEXT_SIZE_*`.
    pub text_size: u8,
}

/// `VideoParams::codecs` bits.
pub const CODEC_HEVC: u8 = 1 << 0;
pub const DRAWS_CURSOR: u8 = 1 << 1;
pub const TEXT_FOCUS: u8 = 1 << 2;

pub const TEXT_SIZE_DEFAULT: u8 = 0;
/// 80% of the default size: more room.
pub const TEXT_SIZE_SMALLER: u8 = 1;
/// 125%.
pub const TEXT_SIZE_LARGER: u8 = 2;
/// 150%.
pub const TEXT_SIZE_LARGEST: u8 = 3;

/// Measurements since the last rate tick.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct LinkStats {
    /// Frames refused or skipped because too many were in flight.
    pub refused: u32,
    /// Mean time from opening a (non-key) frame's stream until the peer had all of it.
    pub mean_delivery_ms: Option<f64>,
}

/// Host side: hands frames to QUIC streams, with backpressure and delivery measurement.
#[derive(Default)]
pub(crate) struct VideoSender {
    seq: AtomicU64,
    in_flight: Arc<AtomicUsize>,
    refused: AtomicU32,
    /// The link goes through a relay server.
    relayed: AtomicBool,
    /// (sum of delivery ms, count) of non-key frames since the last tick.
    delivery: Arc<Mutex<(f64, u32)>>,
}

impl VideoSender {
    pub fn set_relayed(&self, relayed: bool) {
        self.relayed.store(relayed, Ordering::Release);
    }

    pub fn relayed(&self) -> bool {
        self.relayed.load(Ordering::Acquire)
    }

    fn max_in_flight(&self) -> usize {
        if self.relayed() { RELAY_MAX_IN_FLIGHT } else { MAX_IN_FLIGHT }
    }

    /// Returns false if the frame was refused because the link is behind.
    pub fn send(&self, conn: &Connection, payload: Vec<u8>, keyframe: bool) -> bool {
        if self.in_flight.fetch_add(1, Ordering::AcqRel) >= self.max_in_flight() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let conn = conn.clone();
        let in_flight = self.in_flight.clone();
        let delivery = self.delivery.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            match send_frame(&conn, seq, keyframe, &payload).await {
                // Keyframes are several times larger; they would read as congestion.
                Ok(()) if !keyframe => {
                    let mut d = delivery.lock().unwrap();
                    d.0 += started.elapsed().as_secs_f64() * 1000.0;
                    d.1 += 1;
                }
                Ok(()) => {}
                Err(err) => debug!("video frame {seq} not delivered: {err:#}"),
            }
            in_flight.fetch_sub(1, Ordering::AcqRel);
        });
        true
    }

    /// Whether a new frame would be accepted now. The app asks before encoding; a "no"
    /// counts towards congestion.
    pub fn can_send(&self) -> bool {
        let ok = self.in_flight.load(Ordering::Acquire) < self.max_in_flight();
        if !ok {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    pub fn take_stats(&self) -> LinkStats {
        let refused = self.refused.swap(0, Ordering::Relaxed);
        let (sum, n) = std::mem::take(&mut *self.delivery.lock().unwrap());
        LinkStats { refused, mean_delivery_ms: (n > 0).then(|| sum / n as f64) }
    }
}

async fn send_frame(conn: &Connection, seq: u64, keyframe: bool, payload: &[u8]) -> anyhow::Result<()> {
    let mut send = conn.open_uni().await?;
    send.set_priority(VIDEO_PRIORITY).ok();
    let mut header = [0u8; 10];
    header[0] = STREAM_VIDEO;
    header[1..9].copy_from_slice(&seq.to_le_bytes());
    header[9] = if keyframe { FLAG_KEYFRAME } else { 0 };
    send.write_all(&header).await?;
    send.write_all(payload).await?;
    send.finish()?;
    // Resolves once the peer has everything, which is what in-flight should measure.
    let _ = send.stopped().await;
    Ok(())
}

/// Multiplicative-increase / multiplicative-decrease on the encoder bitrate. Congestion
/// shows up as frames waiting longer to be delivered than the best case (queues filling)
/// for more than a moment, or as frames skipped for having too many in flight.
///
/// Climbing until that happens and then cutting by a quarter makes a sawtooth: every few
/// seconds the link overshoots and frames arrive 100 ms late. So the controller also
/// - stops climbing while delivery creeps above the baseline (the queue starts to build
///   well before it is long enough to count as congestion), and steps back a little if the
///   creep persists;
/// - remembers the rate where the link last overshot (`ceiling`): it climbs quickly to a
///   margin below it, then only very slowly, and probes past it only after a long calm.
///
/// Wi-Fi whose radio keeps leaving the channel (AWDL: AirDrop, Continuity) delivers late at any
/// rate, and would drag the rate to the floor one cut at a time. A real queue shrinks when the
/// rate drops; if delivery is as late as before a cut, the lateness isn't ours: the controller
/// goes back to the rate it had, and allows for that much from then on.
pub(crate) struct RateController {
    kbps: f64,
    min_kbps: f64,
    max_kbps: f64,
    /// Best mean delivery time seen: the path's baseline without queueing. Drifts up
    /// slowly so a path change (e.g. relay to direct and back) is re-learned.
    base_ms: Option<f64>,
    /// The previous tick's mean delivery time: creep counts only when two ticks in a row
    /// show it, so one jittery tick doesn't stop the climb.
    last_mean_ms: Option<f64>,
    hold_until: Option<Instant>,
    delayed_ticks: u32,
    creeping_ticks: u32,
    /// No congestion seen yet: probe upwards quickly.
    slow_start: bool,
    /// The rate at which the link last showed congestion or persistent creep.
    ceiling: Option<f64>,
    /// Since when the link has been calm (no creep) while at the ceiling's margin.
    calm_since: Option<Instant>,
    /// The rate and mean delivery time before the cut whose effect is being watched.
    cut: Option<(f64, f64)>,
    /// Extra delivery delay that lower rates were seen not to help. Fades, to be learned
    /// again if the link still has it.
    jitter_ms: f64,
}

/// The rate has to be down to this fraction before judging whether that helped...
const RELIEF_RATE: f64 = 0.8;
/// ... and delivery to this fraction of what it was for it to have helped.
const RELIEF_DELIVERY: f64 = 0.75;
/// Later than this, or with more frames skipped, it is a queue whatever else.
const JITTER_MAX_MS: f64 = 80.0;
const JITTER_BUSY: u32 = 6;
const JITTER_FADE: f64 = 0.995;
/// ... and on ticks when frames weren't late at all: a link that got steady again has to show
/// its queue building early.
const JITTER_FADE_STEADY: f64 = 0.95;

/// Extra delivery delay over the baseline, on two ticks in a row, at which climbing stops.
const CREEP_MS: f64 = 15.0;
/// ... and at which the rate steps back a little.
const CREEP_BACKOFF_MS: f64 = 25.0;
/// Ticks of creep above `CREEP_BACKOFF_MS` before stepping back (each already needs two
/// measurements over it).
const CREEP_TICKS: u32 = 1;
const CREEP_DECREASE: f64 = 0.92;
/// Climb at the normal pace up to this fraction of the ceiling...
const CEILING_MARGIN: f64 = 0.9;
/// ... then at this pace, up to the ceiling itself.
const NEAR_CEILING_INCREASE: f64 = 1.01;
/// Calm at the ceiling for this long: raise it a little and try for more.
const CEILING_PROBE_AFTER: Duration = Duration::from_secs(10);
const CEILING_PROBE: f64 = 1.08;
const HOLD_AFTER_CREEP: Duration = Duration::from_secs(1);

impl RateController {
    /// `relayed`: the link goes through a relay server.
    pub fn new(max_kbps: u32, relayed: bool) -> RateController {
        let (min_kbps, start_kbps) = if relayed { (RELAY_MIN_KBPS, RELAY_START_KBPS) } else { (MIN_KBPS, START_KBPS) };
        let max_kbps = max_kbps.max(MIN_KBPS) as f64;
        RateController {
            kbps: (start_kbps as f64).min(max_kbps),
            min_kbps: min_kbps as f64,
            max_kbps,
            base_ms: None,
            last_mean_ms: None,
            hold_until: None,
            delayed_ticks: 0,
            creeping_ticks: 0,
            slow_start: !relayed, // it starts near what a relay carries
            ceiling: None,
            calm_since: None,
            cut: None,
            jitter_ms: 0.0,
        }
    }

    /// The link is late or busy: whether earlier cuts show that a lower rate doesn't help.
    /// If so, undoes them; if not, remembers where this one starts from.
    fn not_ours(&mut self, stats: LinkStats, base: f64, now: Instant) -> bool {
        let Some(mean) = stats.mean_delivery_ms else { return false };
        match self.cut {
            Some((from, _)) if self.kbps > from * RELIEF_RATE => false, // too early to tell
            Some((from, was)) if mean >= was * RELIEF_DELIVERY && mean < JITTER_MAX_MS && stats.refused <= JITTER_BUSY => {
                self.kbps = from;
                self.jitter_ms = self.jitter_ms.max(mean - base);
                self.cut = None;
                self.ceiling = None;
                self.calm_since = None;
                self.last_mean_ms = None;
                self.delayed_ticks = 0;
                self.creeping_ticks = 0;
                self.hold_until = Some(now + HOLD_AFTER_DECREASE);
                true
            }
            _ => {
                self.cut = Some((self.kbps, mean));
                false
            }
        }
    }

    pub fn kbps(&self) -> u32 {
        self.kbps as u32
    }

    /// Returns the new bitrate when it changed meaningfully.
    pub fn tick(&mut self, stats: LinkStats, now: Instant) -> Option<u32> {
        let before = self.kbps;
        let steady = stats.mean_delivery_ms.zip(self.base_ms).is_some_and(|(mean, base)| mean - base < self.jitter_ms * 0.5);
        self.jitter_ms *= if steady { JITTER_FADE_STEADY } else { JITTER_FADE };
        // The gaps that make frames late also make a few of them wait.
        let busy = if self.jitter_ms > CREEP_MS { JITTER_BUSY + 1 } else { BUSY_THRESHOLD };
        let mut congested = stats.refused >= busy;
        // Delivery over the baseline on this tick and the one before (the smaller of the
        // two, so a single spike doesn't count).
        let mut creep = 0.0;
        if let Some(mean) = stats.mean_delivery_ms {
            let base = self.base_ms.map_or(mean, |b| b.min(mean) * 1.002);
            self.base_ms = Some(base);
            let threshold = QUEUEING_THRESHOLD_MS.max(base * 0.5);
            if mean - base - self.jitter_ms > threshold {
                self.delayed_ticks += 1;
            } else {
                self.delayed_ticks = 0;
            }
            congested |= self.delayed_ticks >= DELAY_TICKS;
            if let Some(last) = self.last_mean_ms {
                creep = (mean.min(last) - base - self.jitter_ms).max(0.0);
            }
        }
        self.last_mean_ms = stats.mean_delivery_ms;
        let base = self.base_ms.unwrap_or(0.0);
        let creep_limit = CREEP_MS.max(base * 0.25);
        let backoff_limit = CREEP_BACKOFF_MS.max(base * 0.4);
        if creep > backoff_limit {
            self.creeping_ticks += 1;
        } else {
            self.creeping_ticks = 0;
        }
        if creep > creep_limit {
            self.calm_since = None;
        }
        let late = congested || self.creeping_ticks >= CREEP_TICKS;
        if late && self.not_ours(stats, base, now) {
            // Back at the rate before the cuts.
        } else if congested {
            self.ceiling = Some(before);
            self.kbps = (self.kbps * DECREASE).max(self.min_kbps);
            self.hold_until = Some(now + HOLD_AFTER_DECREASE);
            self.delayed_ticks = 0;
            self.creeping_ticks = 0;
            self.slow_start = false;
            self.calm_since = None;
            // The queue drains at the lower rate: what was measured before says nothing now.
            self.last_mean_ms = None;
        } else if self.creeping_ticks >= CREEP_TICKS {
            // The queue keeps growing: step back before it counts as congestion.
            self.ceiling = Some(before);
            self.kbps = (self.kbps * CREEP_DECREASE).max(self.min_kbps);
            self.hold_until = Some(now + HOLD_AFTER_CREEP);
            self.creeping_ticks = 0;
            self.slow_start = false;
            self.last_mean_ms = None;
        } else if self.hold_until.is_none_or(|t| now >= t)
            && stats.mean_delivery_ms.is_some()
            && creep <= creep_limit
        {
            // Only probe upwards while frames are actually flowing and arrive on time.
            self.kbps = self.climb(now);
        }
        let changed = (self.kbps - before).abs() / before > 0.04;
        if changed {
            info!(
                "video bitrate {} -> {} kbit/s (busy {}, delivery {:?} ms, base {:?} ms, ceiling {:?})",
                before as u32, self.kbps as u32, stats.refused, stats.mean_delivery_ms.map(|m| m.round()),
                self.base_ms.map(|b| b.round()), self.ceiling.map(|c| c as u32)
            );
        }
        changed.then(|| self.kbps as u32)
    }

    /// The next rate up: fast in slow start and far below the ceiling, slowly near it, and
    /// past it only after a long calm there.
    fn climb(&mut self, now: Instant) -> f64 {
        let factor = if self.slow_start { SLOW_START_INCREASE } else { INCREASE };
        let Some(ceiling) = self.ceiling else {
            return (self.kbps * factor).min(self.max_kbps);
        };
        let margin = ceiling * CEILING_MARGIN;
        if self.kbps < margin {
            self.calm_since = None;
            return (self.kbps * factor).min(margin).min(self.max_kbps);
        }
        let calm_since = *self.calm_since.get_or_insert(now);
        if now.duration_since(calm_since) >= CEILING_PROBE_AFTER {
            // A while at the top without trouble: the link may carry more now.
            self.ceiling = Some(ceiling * CEILING_PROBE);
            self.calm_since = Some(now);
        }
        let ceiling = self.ceiling.unwrap_or(ceiling);
        (self.kbps * NEAR_CEILING_INCREASE).min(ceiling).min(self.max_kbps).max(self.kbps)
    }
}

pub(crate) struct Frame {
    pub payload: Vec<u8>,
    pub keyframe: bool,
}

/// Parses a video stream's contents after the kind byte.
pub(crate) fn parse_frame(bytes: Vec<u8>) -> Option<(u64, Frame)> {
    if bytes.len() < 9 {
        return None;
    }
    let seq = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let keyframe = bytes[8] & FLAG_KEYFRAME != 0;
    Some((seq, Frame { payload: bytes[9..].to_vec(), keyframe }))
}

/// Viewer side: delivers frames in order, decodable from the first keyframe on. A lost
/// frame means waiting for (and requesting) the next keyframe.
pub(crate) async fn receive_loop(
    mut frames: mpsc::UnboundedReceiver<(u64, Frame)>,
    deliver: impl Fn(Frame) + Send + 'static,
    request_keyframe: impl Fn() + Send + 'static,
) {
    let mut orderer = Orderer::default();
    let mut last_request: Option<Instant> = None;
    loop {
        let deadline = orderer.gap_deadline();
        tokio::select! {
            frame = frames.recv() => match frame {
                Some((seq, frame)) => orderer.insert(seq, frame, Instant::now()),
                None => break,
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
        }
        for frame in orderer.ready(Instant::now()) {
            deliver(frame);
        }
        if orderer.needs_keyframe() && last_request.is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_INTERVAL) {
            trace!("requesting keyframe");
            last_request = Some(Instant::now());
            request_keyframe();
        }
    }
}

#[derive(Default)]
struct Orderer {
    /// Next sequence number to deliver, once synced.
    next: u64,
    synced: bool,
    pending: BTreeMap<u64, (Frame, Instant)>,
}

impl Orderer {
    fn insert(&mut self, seq: u64, frame: Frame, now: Instant) {
        if self.synced && seq < self.next {
            return; // arrived after we gave up on it
        }
        self.pending.insert(seq, (frame, now));
    }

    fn needs_keyframe(&self) -> bool {
        !self.synced
    }

    /// When the oldest out-of-order frame stops waiting for the gap before it.
    fn gap_deadline(&self) -> Option<Instant> {
        if !self.synced {
            return None;
        }
        self.pending.values().map(|(_, at)| *at + GAP_TIMEOUT).min()
    }

    fn ready(&mut self, now: Instant) -> Vec<Frame> {
        let mut out = Vec::new();
        loop {
            if !self.synced {
                // Resume at the newest keyframe; everything before it is useless.
                let Some(&seq) = self.pending.iter().rev().find(|(_, (f, _))| f.keyframe).map(|(s, _)| s) else {
                    self.pending.clear();
                    return out;
                };
                self.pending = self.pending.split_off(&seq);
                self.next = seq;
                self.synced = true;
            }
            if let Some((frame, _)) = self.pending.remove(&self.next) {
                self.next += 1;
                out.push(frame);
                continue;
            }
            let gap_expired = self.pending.values().any(|(_, at)| now.duration_since(*at) >= GAP_TIMEOUT);
            if gap_expired {
                debug!("video frame {} lost, waiting for a keyframe", self.next);
                self.synced = false;
                continue;
            }
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(keyframe: bool, tag: u8) -> Frame {
        Frame { payload: vec![tag], keyframe }
    }

    fn tags(frames: Vec<Frame>) -> Vec<u8> {
        frames.into_iter().map(|f| f.payload[0]).collect()
    }

    #[test]
    fn delivers_in_order_from_the_first_keyframe() {
        let mut o = Orderer::default();
        let t = Instant::now();
        o.insert(0, frame(false, 0), t); // not decodable: before any keyframe
        assert!(o.ready(t).is_empty());
        o.insert(2, frame(false, 2), t);
        o.insert(1, frame(true, 1), t);
        assert_eq!(tags(o.ready(t)), vec![1, 2]);
        o.insert(4, frame(false, 4), t);
        o.insert(3, frame(false, 3), t);
        assert_eq!(tags(o.ready(t)), vec![3, 4]);
    }

    #[test]
    fn lost_frame_waits_for_the_next_keyframe() {
        let mut o = Orderer::default();
        let t = Instant::now();
        o.insert(0, frame(true, 0), t);
        assert_eq!(tags(o.ready(t)), vec![0]);
        o.insert(2, frame(false, 2), t); // 1 is missing
        assert!(o.ready(t).is_empty(), "waits for the gap");
        assert!(o.ready(t + GAP_TIMEOUT).is_empty(), "gives up on frame 1");
        assert!(o.needs_keyframe());
        o.insert(1, frame(false, 1), t + GAP_TIMEOUT); // too late
        o.insert(3, frame(true, 3), t + GAP_TIMEOUT);
        o.insert(4, frame(false, 4), t + GAP_TIMEOUT);
        assert_eq!(tags(o.ready(t + GAP_TIMEOUT)), vec![3, 4]);
        assert!(!o.needs_keyframe());
    }

    fn flowing(ms: f64) -> LinkStats {
        LinkStats { refused: 0, mean_delivery_ms: Some(ms) }
    }

    #[test]
    fn rate_reaches_the_ceiling_fast_then_backs_off_on_sustained_queueing() {
        let mut rc = RateController::new(40_000, false);
        let mut t = Instant::now();
        assert_eq!(rc.kbps(), START_KBPS);
        // Healthy Wi-Fi (30 ms delivery): slow start reaches the ceiling within ~2.5 s.
        for _ in 0..5 {
            rc.tick(flowing(30.0), t);
            t += RATE_TICK;
        }
        assert_eq!(rc.kbps(), 40_000);
        // One jitter spike is not congestion.
        assert!(rc.tick(flowing(250.0), t).is_none());
        t += RATE_TICK;
        assert!(rc.tick(flowing(30.0), t).is_none());
        t += RATE_TICK;
        // Sustained queueing is.
        assert!(rc.tick(flowing(90.0), t).is_none());
        t += RATE_TICK;
        assert!(rc.tick(flowing(90.0), t).is_some());
        assert_eq!(rc.kbps(), 30_000);
        // Holds, then creeps up gently (slow start is over).
        t += RATE_TICK;
        assert!(rc.tick(flowing(30.0), t).is_none());
        t += HOLD_AFTER_DECREASE;
        assert!(rc.tick(flowing(30.0), t).is_some());
        assert!(rc.kbps() > 30_000 && rc.kbps() < 33_000);
    }

    #[test]
    fn a_relay_gets_no_more_than_it_carries() {
        let mut rc = RateController::new(40_000, true);
        assert_eq!(rc.kbps(), RELAY_START_KBPS);
        let mut t = Instant::now();
        let (rates, _) = simulate(&mut rc, &mut t, 120, 350.0);
        assert!(rates.iter().all(|r| (RELAY_MIN_KBPS..=450).contains(r)), "{rates:?}");
        // Congestion can push it below what a direct link would settle for.
        for _ in 0..20 {
            rc.tick(LinkStats { refused: 20, mean_delivery_ms: None }, t);
            t += RATE_TICK;
        }
        assert_eq!(rc.kbps(), RELAY_MIN_KBPS);
    }

    /// A link that carries `capacity_kbps`: delivery barely moves well below it, creeps up
    /// as the rate nears it, and jumps once the queue overflows (as in the logs: 6 ms base,
    /// 20-40 ms close to the limit, over 100 ms beyond it).
    fn delivery_ms(kbps: u32, capacity_kbps: f64) -> f64 {
        let r = kbps as f64 / capacity_kbps;
        if r <= 0.85 {
            6.0 + 10.0 * r
        } else if r <= 1.0 {
            14.5 + (r - 0.85) / 0.15 * 25.0
        } else {
            150.0
        }
    }

    /// Runs the controller on that link for `seconds`; returns the rates and how many
    /// times it backed off hard (a quarter or more), per tick from `from_tick` on.
    fn simulate(rc: &mut RateController, t: &mut Instant, ticks: usize, capacity: f64) -> (Vec<u32>, usize) {
        let mut rates = Vec::new();
        let mut hard = 0;
        for _ in 0..ticks {
            let before = rc.kbps();
            rc.tick(flowing(delivery_ms(before, capacity)), *t);
            if (rc.kbps() as f64) <= before as f64 * 0.8 {
                hard += 1;
            }
            rates.push(rc.kbps());
            *t += RATE_TICK;
        }
        (rates, hard)
    }

    #[test]
    fn rate_settles_below_the_link_instead_of_sawing() {
        let capacity = 36_000.0;
        let mut rc = RateController::new(40_000, false);
        let mut t = Instant::now();
        // Finding the link may overshoot once.
        let (_, hard) = simulate(&mut rc, &mut t, 40, capacity);
        assert!(hard <= 1, "{hard} hard back-offs while finding the link");
        // Then two minutes without a single overshoot, close to what the link carries.
        let (rates, hard) = simulate(&mut rc, &mut t, 240, capacity);
        assert_eq!(hard, 0, "rates: {rates:?}");
        let (lo, hi) = (*rates.iter().min().unwrap(), *rates.iter().max().unwrap());
        assert!(hi as f64 <= capacity, "overshot to {hi}: {rates:?}");
        assert!(lo as f64 >= capacity * 0.75, "dropped to {lo}: {rates:?}");
        // The old controller kept climbing into the overflow and dropping by a quarter.
    }

    #[test]
    fn creeping_delivery_stops_the_climb_before_congestion() {
        let mut rc = RateController::new(100_000, false);
        let mut t = Instant::now();
        rc.tick(flowing(6.0), t); // baseline
        t += RATE_TICK;
        // Delivery 20 ms over the baseline, twice: no longer climbing, not backing off.
        rc.tick(flowing(26.0), t);
        t += RATE_TICK;
        let held = rc.kbps();
        assert!(rc.tick(flowing(26.0), t).is_none());
        t += RATE_TICK;
        assert!(rc.tick(flowing(26.0), t).is_none());
        assert_eq!(rc.kbps(), held);
        t += RATE_TICK;
        // 30 ms over it for two ticks: step back a little, well short of the hard cut.
        assert!(rc.tick(flowing(36.0), t).is_none());
        t += RATE_TICK;
        assert!(rc.tick(flowing(36.0), t).is_some());
        assert!(rc.kbps().abs_diff((held as f64 * CREEP_DECREASE) as u32) <= 1);
    }

    #[test]
    fn climbs_slowly_near_the_last_overshoot_and_probes_past_it_after_a_calm() {
        let mut rc = RateController::new(100_000, false);
        let mut t = Instant::now();
        rc.tick(flowing(6.0), t);
        t += RATE_TICK;
        while rc.kbps() < 40_000 {
            rc.tick(flowing(6.0), t);
            t += RATE_TICK;
        }
        rc.tick(flowing(150.0), t); // one late tick could be jitter: still climbing
        t += RATE_TICK;
        let overshoot = rc.kbps();
        rc.tick(flowing(150.0), t);
        t += RATE_TICK;
        assert!(rc.kbps().abs_diff((overshoot as f64 * DECREASE) as u32) <= 1);
        // A calm link: back up to the margin below the overshoot at the normal pace...
        t += HOLD_AFTER_DECREASE;
        let mut ticks = 0;
        while (rc.kbps() as f64) < overshoot as f64 * CEILING_MARGIN {
            rc.tick(flowing(6.0), t);
            t += RATE_TICK;
            ticks += 1;
        }
        assert!(ticks <= 6, "{ticks} ticks to the margin");
        // ... then 1% a tick, never past the overshoot until the link has been calm a while.
        let start = t;
        while t.duration_since(start) < CEILING_PROBE_AFTER - RATE_TICK {
            let before = rc.kbps();
            rc.tick(flowing(6.0), t);
            assert!(rc.kbps() as f64 <= before as f64 * NEAR_CEILING_INCREASE + 1.0);
            assert!(rc.kbps() <= overshoot + 1);
            t += RATE_TICK;
        }
        for _ in 0..4 * CEILING_PROBE_AFTER.as_millis() / RATE_TICK.as_millis() {
            rc.tick(flowing(6.0), t);
            t += RATE_TICK;
        }
        assert!(rc.kbps() > overshoot, "still at {} after a long calm", rc.kbps());
    }

    #[test]
    fn lateness_that_a_lower_rate_does_not_help_does_not_drag_it_down() {
        // An iPad on fast Wi-Fi with AWDL on, as in the log (2026-12-24): frames came 25-60 ms
        // late whatever the rate, which went from 12 Mbit/s to the floor in 45 s.
        let seen = [
            (3, 41.0), (0, 11.0), (1, 26.0), (0, 24.0), (2, 38.0), (0, 25.0), (2, 57.0), (0, 30.0), (0, 90.0), (0, 12.0),
            (3, 43.0), (0, 38.0), (3, 35.0), (4, 46.0), (0, 39.0), (0, 36.0), (0, 36.0), (4, 43.0), (0, 38.0), (0, 50.0),
            (0, 38.0), (0, 40.0), (0, 45.0), (0, 60.0), (0, 46.0), (0, 42.0), (0, 51.0), (0, 59.0),
        ];
        let mut rc = RateController::new(40_000, false);
        let mut t = Instant::now();
        let mut rates = Vec::new();
        for (refused, ms) in seen.into_iter().cycle().take(360) {
            rc.tick(LinkStats { refused, mean_delivery_ms: Some(ms) }, t);
            t += RATE_TICK;
            rates.push(rc.kbps());
        }
        assert!(*rates.iter().min().unwrap() >= 5_000, "{rates:?}");
        assert!(*rates[60..].iter().min().unwrap() >= 8_000, "{rates:?}");
        // The link getting narrow is still noticed: found with a small overshoot, then kept to.
        let (rates, _) = simulate(&mut rc, &mut t, 80, 4_000.0);
        assert!(rates[20..].iter().all(|r| *r <= 4_800), "{rates:?}");
        // ... and once settled, without sawing: at most the odd probe in two minutes.
        let (rates, hard) = simulate(&mut rc, &mut t, 240, 4_000.0);
        assert!(hard <= 1, "{hard} hard back-offs: {rates:?}");
    }

    #[test]
    fn busy_link_counts_as_congestion_and_rate_has_a_floor() {
        let mut rc = RateController::new(30_000, false);
        let t = Instant::now();
        // An occasional skipped frame is fine.
        assert!(rc.tick(LinkStats { refused: 1, mean_delivery_ms: None }, t).is_none());
        for _ in 0..20 {
            rc.tick(LinkStats { refused: 5, mean_delivery_ms: None }, t);
        }
        assert_eq!(rc.kbps(), MIN_KBPS);
        // No frames flowing (idle screen): no probing.
        assert!(rc.tick(LinkStats::default(), t + Duration::from_secs(10)).is_none());
    }
}
