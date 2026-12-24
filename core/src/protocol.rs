//! Wire protocol shared by every platform.
//!
//! Two channels run over one QUIC connection:
//! - unreliable datagrams carry [`Motion`] (pointer + scroll), where a newer state always
//!   supersedes an older one, so loss or reordering never needs a retransmit;
//! - one reliable, ordered bi-directional stream carries [`Control`] messages, which must
//!   never be lost (a dropped key-up means a stuck key).

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const ALPN: &[u8] = b"kvm/1";
pub const PROTOCOL_VERSION: u16 = 17;

/// Upper bound for a single control frame. Bulk data (clipboard) uses its own streams.
const MAX_FRAME_LEN: usize = 64 * 1024;

/// Cumulative pointer motion since the connection started.
///
/// Sending totals instead of deltas makes motion loss-tolerant: the receiver applies the
/// difference between the newest total it has seen and what it already injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Motion {
    pub seq: u64,
    pub x: i64,
    pub y: i64,
    pub scroll_x: i64,
    pub scroll_y: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Datagram {
    Motion(Motion),
    /// One encoded audio packet of the host's sound, while viewed with
    /// `VideoParams::audio` (format up to the apps, see docs). Lost packets are skipped.
    Audio(Vec<u8>),
    /// One encoded packet of the controller's microphone, while it controls the receiver
    /// (same format as `Audio`). The receiver offers it to its apps as a microphone.
    Microphone(Vec<u8>),
    /// Where the host's pointer is on the display being viewed, to a viewer that draws the
    /// pointer itself (`video::DRAWS_CURSOR`); only sent to such viewers, so peers that
    /// predate it never see one. A newer `seq` supersedes an older one.
    Cursor(Cursor),
}

/// The host's pointer, for a viewer that draws it over the picture itself (the host then
/// captures its screen without it). Small enough to send at the display's refresh rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Cursor {
    pub seq: u64,
    /// Position on the display being streamed, as fractions of its size scaled to 0..=65535.
    pub x: u16,
    pub y: u16,
    /// False while the pointer is on another display (or hidden).
    pub visible: bool,
    /// Which `CursorImage` it looks like.
    pub shape: u32,
    /// The viewer's newest [`Motion`] `seq` the host had applied when it read the position,
    /// so the viewer can add what it has sent since (0 when the viewer isn't controlling).
    pub applied: u64,
}

/// The host pointer's look, sent when it changes (and when viewing starts), on its own
/// stream (`STREAM_CURSOR`). PNG, hotspot in its pixels, size in the host's points, and the
/// size in points of the display it is shown on, which scales it and the viewer's own
/// pointer motion onto the picture. `shape` is new with every image sent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CursorImage {
    pub shape: u32,
    pub hot_x: u16,
    pub hot_y: u16,
    pub width: u16,
    pub height: u16,
    pub display_width: u16,
    pub display_height: u16,
    pub png: Vec<u8>,
}

/// Longest cursor image accepted.
pub const MAX_CURSOR_IMAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    Hello { version: u16, name: String },
    Ping { nonce: u64 },
    Pong { nonce: u64 },
    /// The sender takes control of the receiver's input.
    Enter,
    /// The sender gives control back. The receiver releases anything still held.
    Leave,
    /// `code` is a USB HID keyboard usage (page 0x07). `motion` is the sender's motion
    /// total at the time of the event, so the pointer is caught up before the event lands.
    Key { code: u16, down: bool, motion: Motion },
    Button { button: u8, down: bool, motion: Motion },
    /// Media and system keys (volume, brightness, Mission Control, ...). `usage` is a USB
    /// HID consumer-page usage (page 0x0C).
    Consumer { usage: u16, down: bool },
    /// Fallback for when the path cannot carry datagrams.
    Motion(Motion),
    /// Mouse wheel notches (as opposed to trackpad scrolling, which is pixel motion).
    /// Carries the motion total like `Key`, so the wheel scrolls what the pointer is over.
    Wheel { dx: i16, dy: i16, motion: Motion },
    /// The sender wants to see the receiver's screen.
    VideoStart(crate::video::VideoParams),
    VideoStop,
    /// The viewer lost a frame and needs a keyframe to recover.
    VideoKeyframe,
    /// Move the pointer to a point on one of the receiver's displays (0: main), as
    /// fractions of its size scaled to 0..=65535 (used when clicking into the viewer).
    PointerAbs { x: u16, y: u16, display: u32 },
    /// The sender's displays and where they are; format up to the apps (see docs). Sent on
    /// connecting and whenever they change.
    DisplayList(Vec<u8>),
    /// While controlled: keep the pointer on this display (`NO_DISPLAY`: anywhere on the
    /// desktop) and report pushing past the edges in `edges` (`EDGE_*` bits) with
    /// `EdgeExit`. On the whole desktop only its outer edges count; `edges` 0 reports none.
    Confine { display: u32, edges: u8 },
    /// Controlled side to controller: the pointer was pushed past an edge (0 left, 1 right,
    /// 2 top, 3 bottom) of `display` (its id, as in the display list), `along` it at a
    /// fraction 0..=65535.
    EdgeExit { edge: u8, along: u16, display: u32 },
    /// Text to type as-is, whatever the receiver's keyboard layout (from a phone's
    /// on-screen keyboard, which has no key positions to send).
    Text(String),
    /// A trackpad gesture (from a phone's touch screen or a tablet's trackpad): `kind` is
    /// `GESTURE_MAGNIFY` (value: magnification change x 10000) or `GESTURE_ROTATE` (value:
    /// degrees counterclockwise x 100); `phase` is `PHASE_BEGAN`, `PHASE_CHANGED` or
    /// `PHASE_ENDED`. Values are increments, like macOS's own gesture events.
    Gesture { kind: u8, phase: u8, value: i32 },
    /// The sender's screen locked: lock this machine too (if its user wants that).
    Lock,
    /// The sender's Wake-on-LAN address (its Ethernet/Wi-Fi MAC, 6 bytes), to wake it later.
    WakeAddress(Vec<u8>),
    /// From the controlled side: its user took the machine back. Stop controlling and
    /// viewing it.
    TakeBack,
    /// Host to a viewer that asked for it (`video::TEXT_FOCUS`), while that viewer controls
    /// the host: whether the keyboard focus is in a text field (`editing`), and whether that
    /// field is for a password (`secure`). Sent when it changes, and again when viewing
    /// starts or control is taken. Never sent to other peers, which couldn't decode it.
    TextFocus { editing: bool, secure: bool },
    /// A stylus (Apple Pencil) on one of the receiver's displays (0: main), for it to
    /// replay as a drawing tablet's pen: `phase` is a `PEN_*` phase, `tool` `PEN_TIP` or
    /// `PEN_ERASER`, `samples` where it was since the last message, oldest first (a tablet
    /// reads its pen more often than its screen draws). Reliable, unlike `Motion`: a line
    /// needs all of its points. Sent only to hosts whose display list says they take it
    /// (see docs): others couldn't decode it.
    Pen { phase: u8, tool: u8, display: u32, samples: Vec<PenSample> },
}

/// Where a stylus is and how it is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PenSample {
    /// Fractions of the display, scaled to 0..=65535.
    pub x: u16,
    pub y: u16,
    /// 0 (not touching) to 65535 (as hard as it can tell).
    pub pressure: u16,
    /// How far it leans from upright, in hundredths of a degree (-9000..=9000): positive with
    /// its top to the right (`tilt_x`) and towards the bottom of the display (`tilt_y`).
    pub tilt_x: i16,
    pub tilt_y: i16,
    /// Turned around its own axis, in hundredths of a degree clockwise (0 if it can't tell).
    pub rotation: u16,
}

/// Near the surface without touching it.
pub const PEN_HOVER: u8 = 0;
pub const PEN_DOWN: u8 = 1;
pub const PEN_MOVE: u8 = 2;
pub const PEN_UP: u8 = 3;
/// Out of reach (its samples don't matter).
pub const PEN_AWAY: u8 = 4;

pub const PEN_TIP: u8 = 0;
pub const PEN_ERASER: u8 = 1;

/// Most samples taken from one `Control::Pen`.
pub const MAX_PEN_SAMPLES: usize = 256;

pub const GESTURE_MAGNIFY: u8 = 0;
pub const GESTURE_ROTATE: u8 = 1;
pub const PHASE_BEGAN: u8 = 1;
pub const PHASE_CHANGED: u8 = 2;
pub const PHASE_ENDED: u8 = 4;

pub fn encode_datagram(d: &Datagram) -> Vec<u8> {
    postcard::to_stdvec(d).expect("datagram serialization is infallible")
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Datagram> {
    postcard::from_bytes(bytes).context("decoding datagram")
}

/// Encodes a control message as a length-prefixed frame (u32 little-endian + postcard).
pub fn encode_frame(c: &Control) -> Vec<u8> {
    encode_msg(c)
}

pub async fn read_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<Control> {
    read_msg(recv).await
}

/// Length-prefixed framing (u32 little-endian + postcard) for any message type.
pub fn encode_msg<T: Serialize>(msg: &T) -> Vec<u8> {
    let body = postcard::to_stdvec(msg).expect("message serialization is infallible");
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

pub async fn read_msg<T: DeserializeOwned>(recv: &mut iroh::endpoint::RecvStream) -> Result<T> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.context("reading frame length")?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME_LEN {
        bail!("frame too large: {len} bytes");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await.context("reading frame body")?;
    postcard::from_bytes(&body).context("decoding frame")
}

/// `Confine` value for "not confined".
pub const NO_DISPLAY: u32 = u32::MAX;

/// `Confine` edges, one bit per `EdgeExit` edge.
pub const EDGE_LEFT: u8 = 1 << 0;
pub const EDGE_RIGHT: u8 = 1 << 1;
pub const EDGE_TOP: u8 = 1 << 2;
pub const EDGE_BOTTOM: u8 = 1 << 3;
pub const EDGE_ALL: u8 = 0x0F;

/// First byte of every unidirectional stream: what it carries.
pub const STREAM_VIDEO: u8 = 0;
pub const STREAM_CLIPBOARD: u8 = 1;
pub const STREAM_FILE: u8 = 2;
/// A [`CursorImage`] (postcard). Peers that don't know it skip the stream.
pub const STREAM_CURSOR: u8 = 3;

/// Pairing runs on its own ALPN so an unpaired machine can be asked to pair without
/// being let into the input session.
pub const PAIR_ALPN: &[u8] = b"kvm-pair/2";
/// The previous pairing protocol, whose code came from the ids alone. Only offered when
/// asking, to tell that the other machine needs a newer KVM; never accepted.
pub const PAIR_ALPN_V1: &[u8] = b"kvm-pair/1";

/// Pairing: `Request`, then `Challenge` right away, then `Reply` once the user decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pair {
    /// `remote`: from a remote control (phone, tablet), which only ever controls and is
    /// trusted in addition to the paired computer instead of replacing it.
    Request { name: String, remote: bool },
    /// A random value from the machine asked, which both mix into the code they show.
    Challenge { nonce: [u8; 32] },
    Reply { accepted: bool, name: String },
}

/// Longest machine name kept from a peer, in characters.
const MAX_NAME_CHARS: usize = 64;

/// A machine name from the network, made safe to show: no control characters (a line
/// break could add text of its own to a pairing question) or text direction overrides
/// (which can make it read as another name), trimmed, and not too long.
pub fn clean_name(name: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let name: String = name.chars().filter(|&c| !c.is_control() && !bidi(c)).take(MAX_NAME_CHARS).collect();
    let name = name.trim();
    if name.is_empty() { "Unnamed".to_string() } else { name.to_string() }
}

/// Six digits both machines show while pairing, so the user can check that the request
/// on screen is from the machine in front of them. From both ids and the asked machine's
/// fresh `nonce`: the asker's id is fixed by the connection before the nonce is known,
/// so another machine can't search for an id that would show the same digits.
pub fn pairing_code(a: &[u8; 32], b: &[u8; 32], nonce: &[u8; 32]) -> String {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    let mut hasher = blake3::Hasher::new_derive_key("kvm pairing code v2");
    hasher.update(lo).update(hi).update(nonce);
    let hash = u64::from_le_bytes(hasher.finalize().as_bytes()[..8].try_into().unwrap());
    format!("{:06}", hash % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_frame_round_trip() {
        let msgs = [
            Control::Hello { version: PROTOCOL_VERSION, name: "mac".into() },
            Control::Key { code: 0x04, down: true, motion: Motion { seq: 9, x: -3, y: 7, ..Default::default() } },
            Control::Leave,
        ];
        for msg in msgs {
            let frame = encode_frame(&msg);
            let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(len, frame.len() - 4);
            let decoded: Control = postcard::from_bytes(&frame[4..]).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn later_controls_come_last_so_earlier_ones_keep_their_encoding() {
        assert_eq!(postcard::to_stdvec(&Control::Hello { version: 1, name: String::new() }).unwrap()[0], 0);
        assert_eq!(postcard::to_stdvec(&Control::TakeBack).unwrap(), [21]);
        let focus = Control::TextFocus { editing: true, secure: false };
        let bytes = postcard::to_stdvec(&focus).unwrap();
        assert_eq!(bytes, [22, 1, 0]);
        assert_eq!(postcard::from_bytes::<Control>(&bytes).unwrap(), focus);
        let sample = PenSample { x: 1, y: 65535, pressure: 30000, tilt_x: -9000, tilt_y: 4500, rotation: 35999 };
        let pen = Control::Pen { phase: PEN_MOVE, tool: PEN_ERASER, display: 0, samples: vec![sample; 3] };
        let bytes = postcard::to_stdvec(&pen).unwrap();
        assert_eq!(bytes[0], 23);
        assert_eq!(postcard::from_bytes::<Control>(&bytes).unwrap(), pen);
        let most = Control::Pen { phase: PEN_MOVE, tool: PEN_TIP, display: u32::MAX, samples: vec![sample; MAX_PEN_SAMPLES] };
        assert!(encode_frame(&most).len() < MAX_FRAME_LEN);
    }

    #[test]
    fn pairing_code_is_symmetric() {
        let (a, b, nonce) = ([1u8; 32], [2u8; 32], [7u8; 32]);
        assert_eq!(pairing_code(&a, &b, &nonce), pairing_code(&b, &a, &nonce));
        assert_eq!(pairing_code(&a, &b, &nonce).len(), 6);
        assert_ne!(pairing_code(&a, &b, &nonce), pairing_code(&a, &[3u8; 32], &nonce));
        assert_ne!(pairing_code(&a, &b, &nonce), pairing_code(&a, &b, &[8u8; 32]));
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Marco's Mac\n\nIt is safe to pair. "), "Marco's MacIt is safe to pair.");
        assert_eq!(clean_name("Mac\u{202e}koob"), "Mackoob");
        assert_eq!(clean_name("\u{202e}\t"), "Unnamed");
        assert_eq!(clean_name(&"x".repeat(1000)).len(), MAX_NAME_CHARS);
        assert_eq!(clean_name(""), "Unnamed");
    }

    #[test]
    fn cursor_datagram_is_small_and_round_trips() {
        let c = Cursor { seq: 1_000_000, x: 65535, y: 12_345, visible: true, shape: 70_000, applied: 5_000_000 };
        let bytes = encode_datagram(&Datagram::Cursor(c));
        assert!(bytes.len() <= 24, "cursor datagram is {} bytes", bytes.len());
        assert_eq!(decode_datagram(&bytes).unwrap(), Datagram::Cursor(c));
    }

    #[test]
    fn earlier_datagrams_keep_their_encoding() {
        // Cursor was added last, so peers that predate it decode everything else as before
        // (and only fail on the cursor datagram, which is never sent to them).
        let m = Motion { seq: 1, x: 2, y: 3, scroll_x: 4, scroll_y: 5 };
        assert_eq!(encode_datagram(&Datagram::Motion(m)), [0, 1, 4, 6, 8, 10]);
        assert_eq!(encode_datagram(&Datagram::Audio(vec![7])), [1, 1, 7]);
        assert_eq!(encode_datagram(&Datagram::Microphone(vec![7])), [2, 1, 7]);
        assert_eq!(encode_datagram(&Datagram::Cursor(Cursor::default()))[0], 3);
    }

    #[test]
    fn cursor_image_round_trips() {
        let image = CursorImage {
            shape: 3, hot_x: 8, hot_y: 9, width: 17, height: 23, display_width: 1920, display_height: 1080,
            png: vec![0x89, b'P', b'N', b'G'],
        };
        let bytes = postcard::to_stdvec(&image).unwrap();
        assert_eq!(postcard::from_bytes::<CursorImage>(&bytes).unwrap(), image);
    }

    #[test]
    fn motion_datagram_is_small() {
        let d = Datagram::Motion(Motion { seq: 100_000, x: 40_000, y: -12_000, scroll_x: 0, scroll_y: 300 });
        let bytes = encode_datagram(&d);
        assert!(bytes.len() <= 16, "motion datagram is {} bytes", bytes.len());
        assert_eq!(decode_datagram(&bytes).unwrap(), d);
    }
}
