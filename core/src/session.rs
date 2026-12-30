//! One live connection to the peer: framing, heartbeat, failsafe and event delivery.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use n0_future::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::input::{HeldInputs, MotionHistory, MotionReceiver, MotionSender, Release};
use crate::protocol::{self, Control, Cursor, CursorImage, Datagram, Motion, PROTOCOL_VERSION, PenSample};
use crate::video::{self, RateController, VideoParams, VideoSender};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);
/// No pong for this long: release everything and hand control back locally.
pub const STALL_AFTER: Duration = Duration::from_secs(1);
/// No pong for this long: drop the connection so the link reconnects.
pub const DEAD_AFTER: Duration = Duration::from_secs(5);
/// The same through a relay server, where a second's delay is no sign of a lost link.
const RELAY_STALL_AFTER: Duration = Duration::from_secs(3);
const RELAY_DEAD_AFTER: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Clipboard contents larger than this are not shared (send big things as files).
pub const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;
const CLIPBOARD_PRIORITY: i32 = -5;
/// Longest text typed in one go (it travels in a control frame).
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Everything the platform layer needs to react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connected { peer: EndpointId, name: String },
    /// The selected network path changed. `direct` is false when traffic goes via a relay.
    Path { direct: bool, rtt: Duration },
    Latency(Duration),
    /// The peer took control of this machine: start injecting.
    Entered,
    /// The peer released control. Held inputs were already released via events.
    Left,
    Move { dx: i64, dy: i64 },
    Scroll { dx: i64, dy: i64 },
    Key { code: u16, down: bool },
    Button { button: u8, down: bool },
    /// A HID consumer-page usage (media and system keys).
    Consumer { usage: u16, down: bool },
    /// Mouse wheel notches.
    Wheel { dx: i16, dy: i16 },
    /// Text to type (layout-independent).
    Text(String),
    /// A pinch or rotation; see [`Control::Gesture`].
    Gesture { kind: u8, phase: u8, value: i32 },
    /// The peer wants to see this screen: start capturing and send frames.
    VideoRequested(VideoParams),
    /// Stop capturing (the viewer closed, or the session ended).
    VideoStopped,
    /// Encode the next frame as a keyframe.
    KeyframeRequested,
    /// Encode at this bitrate from now on (adapted to the link while sharing).
    VideoBitrate(u32),
    /// The peer copied something; payload format is up to the platform apps.
    Clipboard(Vec<u8>),
    /// Progress of our [`Session::send_files`] transfer.
    FileSendProgress { transfer: u64, sent: u64, total: u64 },
    /// Our transfer finished: delivered, or failed with `error`.
    FileSendDone { transfer: u64, error: Option<String> },
    /// The peer is sending us files; `received`/`total` cover the whole transfer.
    /// `clipboard`: files copied on the peer, cached for pasting rather than downloaded.
    FileReceiveProgress { transfer: u64, name: String, received: u64, total: u64, clipboard: bool },
    FileReceived { transfer: u64, path: std::path::PathBuf, index: u32, count: u32, clipboard: bool },
    FileReceiveFailed { transfer: u64, name: String, error: String, clipboard: bool },
    /// An encoded frame from the peer's screen, in order, decodable.
    VideoFrame { payload: Vec<u8>, keyframe: bool },
    /// Move the pointer to this point on a display (0: main; fractions scaled to 0..=65535).
    PointerAbs { x: u16, y: u16, display: u32 },
    /// The peer's displays (on connecting and when they change).
    DisplayList(Vec<u8>),
    /// While controlled: keep the pointer on this display (`protocol::NO_DISPLAY`: the whole
    /// desktop) and report pushes past `edges` (`protocol::EDGE_*` bits).
    Confine { display: u32, edges: u8 },
    /// While controlling: the peer's pointer was pushed past an edge we asked about, on
    /// `display`. Typically: return control here.
    EdgeExit { edge: u8, along: u16, display: u32 },
    /// Heartbeat lost: held inputs were released and, if this machine was controlling the
    /// peer, control is back to local.
    Stalled,
    Recovered,
    Disconnected { reason: String },
    /// An encoded audio packet of the peer's sound, while viewing it with audio.
    Audio(Vec<u8>),
    /// An encoded packet of the peer's microphone, while it controls this machine.
    Microphone(Vec<u8>),
    /// The peer's screen locked: lock this one too.
    LockRequested,
    /// How to wake the peer later (its MAC address).
    WakeAddress(Vec<u8>),
    /// The peer's user took their machine back: control and viewing ended there.
    TakenBack,
    /// While viewing with `video::DRAWS_CURSOR`: where the peer's pointer is on the display
    /// shown (fractions scaled to 0..=65535) and which `CursorImage` it looks like. While
    /// controlling, `pending_*` is the motion (in the peer's points) sent since the peer read
    /// that position: add it to show where the pointer is about to be.
    Cursor { x: u16, y: u16, visible: bool, shape: u32, pending_dx: i64, pending_dy: i64 },
    /// While viewing with `video::DRAWS_CURSOR`: what the peer's pointer looks like.
    CursorImage(CursorImage),
    /// While viewing with `video::TEXT_FOCUS` and controlling: whether the peer's keyboard
    /// focus is in a text field, and whether it is a password field.
    TextFocus { editing: bool, secure: bool },
    /// The peer's stylus, while it controls this machine; see [`Control::Pen`]. On
    /// [`Event::Left`] a pen still down has to be lifted.
    Pen { phase: u8, tool: u8, display: u32, samples: Vec<PenSample> },
}

pub(crate) type EventTx = mpsc::UnboundedSender<Event>;

#[derive(Default)]
struct RxState {
    motion: MotionReceiver,
    held: HeldInputs,
    controlled: bool,
}

impl RxState {
    fn catch_up(&mut self, m: Motion, events: &EventTx) {
        let Some(d) = self.motion.apply(m) else { return };
        if !self.controlled {
            return;
        }
        if d.has_pointer() {
            let _ = events.send(Event::Move { dx: d.dx, dy: d.dy });
        }
        if d.has_scroll() {
            let _ = events.send(Event::Scroll { dx: d.scroll_x, dy: d.scroll_y });
        }
    }

    /// Releases everything held and drops control, emitting the matching events.
    fn release(&mut self, events: &EventTx) {
        for r in self.held.release_all() {
            let _ = events.send(match r {
                Release::Key(code) => Event::Key { code, down: false },
                Release::Button(button) => Event::Button { button, down: false },
                Release::Consumer(usage) => Event::Consumer { usage, down: false },
            });
        }
        if std::mem::take(&mut self.controlled) {
            let _ = events.send(Event::Left);
        }
    }
}

/// Motion sent to the peer, and what of it the peer may not have applied yet.
#[derive(Default)]
struct TxMotion {
    sender: MotionSender,
    history: MotionHistory,
}

struct Shared {
    conn: Connection,
    control_tx: mpsc::UnboundedSender<Control>,
    motion: Mutex<TxMotion>,
    /// The peer views our screen and draws our pointer itself (`video::DRAWS_CURSOR`).
    peer_draws_cursor: AtomicBool,
    /// The peer views our screen and wants to know about text fields (`video::TEXT_FOCUS`).
    peer_wants_text_focus: AtomicBool,
    cursor_seq: AtomicU64,
    /// Newest `Cursor::seq` received, to drop reordered positions.
    last_cursor_seq: AtomicU64,
    controlling: AtomicBool,
    rx: Mutex<RxState>,
    pings: Mutex<HashMap<u64, Instant>>,
    started: Instant,
    /// Milliseconds since `started` at which the last pong arrived.
    last_pong_ms: AtomicU64,
    events: EventTx,
    /// The peer is viewing our screen.
    hosting: AtomicBool,
    /// We are viewing the peer's screen.
    viewing: AtomicBool,
    video: VideoSender,
    /// Adapts the bitrate while the peer views our screen.
    rate_task: Mutex<Option<JoinHandle<()>>>,
    peer_name: String,
    /// The peer is a remote control (phone, tablet): it controls and views this machine,
    /// and may share its clipboard, but doesn't send files or lock this machine.
    peer_is_remote: bool,
}

impl Shared {
    fn send(&self, c: Control) {
        // A closed channel means the writer is gone and the session is shutting down.
        let _ = self.control_tx.send(c);
    }
}

/// Handle to a live session. Cheap to clone; all methods are non-blocking so they can be
/// called straight from an OS input callback.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    supervisor: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Session {
    /// Runs the handshake on a fresh connection and starts the session tasks.
    /// `peer_is_remote`: see [`Shared::peer_is_remote`].
    /// `publish` runs before anything the peer sends is read: what it asks for right after
    /// the handshake must find the session where the app looks for it.
    pub(crate) async fn establish(
        conn: Connection,
        dialer: bool,
        peer_is_remote: bool,
        name: &str,
        events: EventTx,
        publish: impl FnOnce(&Session),
    ) -> Result<Session> {
        let (send, recv, peer_name) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let hello = protocol::encode_frame(&Control::Hello {
                version: PROTOCOL_VERSION,
                name: name.to_string(),
            });
            // The stream only becomes visible to the peer once data is sent on it, so the
            // dialer speaks first.
            let (mut send, mut recv) = if dialer {
                let (mut send, recv) = conn.open_bi().await.context("opening control stream")?;
                send.write_all(&hello).await.context("sending hello")?;
                (send, recv)
            } else {
                conn.accept_bi().await.context("accepting control stream")?
            };
            let peer_name = match protocol::read_frame(&mut recv).await? {
                Control::Hello { version, name } if version == PROTOCOL_VERSION => protocol::clean_name(&name),
                Control::Hello { version, .. } => {
                    bail!("peer speaks protocol v{version}, we speak v{PROTOCOL_VERSION}")
                }
                other => bail!("expected hello, got {other:?}"),
            };
            if !dialer {
                send.write_all(&hello).await.context("sending hello")?;
            }
            Ok((send, recv, peer_name))
        })
        .await
        .context("handshake timed out")??;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            conn: conn.clone(),
            control_tx,
            motion: Mutex::default(),
            peer_draws_cursor: AtomicBool::new(false),
            peer_wants_text_focus: AtomicBool::new(false),
            cursor_seq: AtomicU64::new(0),
            last_cursor_seq: AtomicU64::new(0),
            controlling: AtomicBool::new(false),
            rx: Mutex::default(),
            pings: Mutex::default(),
            started: Instant::now(),
            last_pong_ms: AtomicU64::new(0),
            events: events.clone(),
            hosting: AtomicBool::new(false),
            viewing: AtomicBool::new(false),
            video: VideoSender::default(),
            rate_task: Mutex::new(None),
            peer_name,
            peer_is_remote,
        });
        send.set_priority(video::CONTROL_PRIORITY).ok();

        let session = Session { shared: shared.clone(), supervisor: Arc::default() };
        publish(&session);

        let tasks = vec![
            tokio::spawn(write_loop(send, control_rx)),
            tokio::spawn(control_loop(shared.clone(), recv)),
            tokio::spawn(datagram_loop(shared.clone())),
            tokio::spawn(heartbeat_loop(shared.clone())),
            tokio::spawn(path_loop(shared.clone())),
            tokio::spawn(uni_loop(shared.clone())),
        ];
        *session.supervisor.lock().unwrap() = Some(tokio::spawn(supervise(shared, tasks)));
        Ok(session)
    }

    pub fn peer(&self) -> EndpointId {
        self.shared.conn.remote_id()
    }

    /// Announces the session. Called by the link once the session is usable, so the app
    /// can act on [`Event::Connected`] straight away.
    pub(crate) fn announce(&self) {
        let _ = self.shared.events.send(Event::Connected {
            peer: self.peer(),
            name: self.shared.peer_name.clone(),
        });
    }

    pub fn is_controlling(&self) -> bool {
        self.shared.controlling.load(Ordering::Acquire)
    }

    /// Take control of the peer. Input sent before this is ignored.
    pub fn enter(&self) {
        self.shared.controlling.store(true, Ordering::Release);
        self.shared.send(Control::Enter);
    }

    pub fn leave(&self) {
        if self.shared.controlling.swap(false, Ordering::AcqRel) {
            self.shared.send(Control::Leave);
        }
    }

    pub fn send_motion(&self, dx: i64, dy: i64, scroll_x: i64, scroll_y: i64) {
        if !self.is_controlling() {
            return;
        }
        let m = {
            let mut tx = self.shared.motion.lock().unwrap();
            let m = tx.sender.add(dx, dy, scroll_x, scroll_y);
            tx.history.record(m); // to reconcile the peer's pointer with (`cursor_event`)
            m
        };
        let bytes = protocol::encode_datagram(&Datagram::Motion(m));
        if let Err(err) = self.shared.conn.send_datagram(bytes.into()) {
            trace!("datagram unavailable ({err}), sending motion reliably");
            self.shared.send(Control::Motion(m));
        }
    }

    pub fn send_key(&self, code: u16, down: bool) {
        if self.is_controlling() {
            let motion = self.shared.motion.lock().unwrap().sender.current();
            self.shared.send(Control::Key { code, down, motion });
        }
    }

    pub fn send_button(&self, button: u8, down: bool) {
        if self.is_controlling() {
            let motion = self.shared.motion.lock().unwrap().sender.current();
            self.shared.send(Control::Button { button, down, motion });
        }
    }

    pub fn send_consumer(&self, usage: u16, down: bool) {
        if self.is_controlling() {
            self.shared.send(Control::Consumer { usage, down });
        }
    }

    /// Asks the peer to stream its screen; frames arrive as [`Event::VideoFrame`].
    pub fn request_video(&self, params: VideoParams) {
        self.shared.viewing.store(true, Ordering::Release);
        self.shared.send(Control::VideoStart(params));
    }

    pub fn stop_video(&self) {
        if self.shared.viewing.swap(false, Ordering::AcqRel) {
            self.shared.send(Control::VideoStop);
        }
    }

    /// Whether the link can take another frame now. Ask before encoding: skipping a frame
    /// then needs no keyframe, refusing an encoded one does.
    pub fn video_can_send(&self) -> bool {
        self.shared.hosting.load(Ordering::Acquire) && self.shared.video.can_send()
    }

    /// Sends an encoded frame of our screen while the peer is viewing it. Returns false if
    /// it was refused (not viewing, or the link is behind): encode the next one as a keyframe.
    pub fn send_video_frame(&self, payload: Vec<u8>, keyframe: bool) -> bool {
        self.shared.hosting.load(Ordering::Acquire)
            && self.shared.video.send(&self.shared.conn, payload, keyframe)
    }

    /// Sends our clipboard contents to the peer, on their own stream.
    pub fn send_clipboard(&self, payload: Vec<u8>) {
        if payload.len() > MAX_CLIPBOARD_BYTES {
            warn!("clipboard too large to share ({} bytes)", payload.len());
            return;
        }
        let conn = self.shared.conn.clone();
        tokio::spawn(async move {
            let result: Result<()> = async {
                let mut send = conn.open_uni().await?;
                send.set_priority(CLIPBOARD_PRIORITY).ok();
                send.write_all(&[protocol::STREAM_CLIPBOARD]).await?;
                send.write_all(&payload).await?;
                send.finish()?;
                Ok(())
            }
            .await;
            if let Err(err) = result {
                warn!("sending clipboard: {err:#}");
            }
        });
    }

    /// Sends files and folders to the peer's download folder, or with `clipboard` to its
    /// clipboard cache (files copied here, to paste there). Returns the transfer id that
    /// the progress and completion events carry.
    pub fn send_files(&self, paths: Vec<std::path::PathBuf>, clipboard: bool) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let transfer = NEXT.fetch_add(1, Ordering::Relaxed) ^ (std::process::id() as u64) << 32;
        tokio::spawn(crate::files::send(self.shared.conn.clone(), transfer, paths, clipboard, self.shared.events.clone()));
        transfer
    }

    /// Moves the peer's pointer to a point on one of its displays, while controlling it.
    pub fn pointer_abs(&self, x: u16, y: u16, display: u32) {
        if self.is_controlling() {
            self.shared.send(Control::PointerAbs { x, y, display });
        }
    }

    /// While controlling: confines the peer's pointer to one of its displays
    /// (`protocol::NO_DISPLAY`: its desktop) and asks for exits past `edges`
    /// (`protocol::EDGE_*`; `NO_DISPLAY` and 0 lift it).
    pub fn confine(&self, display: u32, edges: u8) {
        if self.is_controlling() {
            self.shared.send(Control::Confine { display, edges });
        }
    }

    /// While controlled and confined: the pointer was pushed past an edge of `display`.
    pub fn edge_exit(&self, edge: u8, along: u16, display: u32) {
        if self.shared.rx.lock().unwrap().controlled {
            self.shared.send(Control::EdgeExit { edge, along, display });
        }
    }

    /// Tells the peer which displays this machine has and where they are.
    pub fn send_display_list(&self, list: Vec<u8>) {
        self.shared.send(Control::DisplayList(list));
    }

    pub fn send_wheel(&self, dx: i16, dy: i16) {
        if self.is_controlling() {
            let motion = self.shared.motion.lock().unwrap().sender.current();
            self.shared.send(Control::Wheel { dx, dy, motion });
        }
    }

    /// Types `text` on the peer, while controlling it.
    pub fn send_text(&self, text: String) {
        if text.len() > MAX_TEXT_BYTES {
            warn!("text too long to type ({} bytes)", text.len());
        } else if self.is_controlling() && !text.is_empty() {
            self.shared.send(Control::Text(text));
        }
    }

    /// A pinch or rotation on the peer, while controlling it; see [`Control::Gesture`].
    pub fn send_gesture(&self, kind: u8, phase: u8, value: i32) {
        if self.is_controlling() {
            self.shared.send(Control::Gesture { kind, phase, value });
        }
    }

    /// A stylus on one of the peer's displays, while controlling it; see [`Control::Pen`].
    /// Only for peers whose display list says they take it.
    pub fn send_pen(&self, phase: u8, tool: u8, display: u32, samples: &[PenSample]) {
        if !self.is_controlling() {
            return;
        }
        if samples.is_empty() {
            self.shared.send(Control::Pen { phase, tool, display, samples: Vec::new() });
        }
        for samples in samples.chunks(protocol::MAX_PEN_SAMPLES) {
            self.shared.send(Control::Pen { phase, tool, display, samples: samples.to_vec() });
        }
    }

    /// While the peer views our screen and draws our pointer itself: whether positions can
    /// be sent (they need datagrams). If not, keep the pointer in the picture.
    pub fn cursor_supported(&self) -> bool {
        self.shared.hosting.load(Ordering::Acquire)
            && self.shared.peer_draws_cursor.load(Ordering::Acquire)
            && self.shared.conn.max_datagram_size().is_some()
    }

    /// Where our pointer is on the display shared (fractions scaled to 0..=65535), for a
    /// viewer that draws it itself. Unreliable: send again when it moves, and now and then.
    /// Returns false if it couldn't go (not supported now: put the pointer in the picture).
    pub fn send_cursor(&self, x: u16, y: u16, visible: bool, shape: u32) -> bool {
        if !self.cursor_supported() {
            return false;
        }
        let cursor = Cursor {
            seq: self.shared.cursor_seq.fetch_add(1, Ordering::Relaxed) + 1,
            x,
            y,
            visible,
            shape,
            applied: self.shared.rx.lock().unwrap().motion.applied_seq(),
        };
        let bytes = protocol::encode_datagram(&Datagram::Cursor(cursor));
        match self.shared.conn.send_datagram(bytes.into()) {
            Ok(()) => true,
            Err(err) => {
                trace!("cursor position dropped: {err}");
                false
            }
        }
    }

    /// What our pointer looks like, for a viewer that draws it itself (reliable, on its own
    /// stream).
    pub fn send_cursor_image(&self, image: CursorImage) {
        if !self.shared.hosting.load(Ordering::Acquire) || !self.shared.peer_draws_cursor.load(Ordering::Acquire) {
            return;
        }
        let conn = self.shared.conn.clone();
        tokio::spawn(async move {
            let result = async {
                let mut send = conn.open_uni().await?;
                send.set_priority(video::CURSOR_PRIORITY).ok();
                send.write_all(&[protocol::STREAM_CURSOR]).await?;
                send.write_all(&postcard::to_stdvec(&image)?).await?;
                send.finish()?;
                anyhow::Ok(())
            };
            if let Err(err) = result.await {
                debug!("cursor image not sent: {err:#}");
            }
        });
    }

    /// While the peer views our screen, asked for `video::TEXT_FOCUS` and controls this
    /// machine: whether text focus should be sent (with [`Session::send_text_focus`]).
    pub fn text_focus_wanted(&self) -> bool {
        self.shared.hosting.load(Ordering::Acquire)
            && self.shared.peer_wants_text_focus.load(Ordering::Acquire)
            && self.shared.rx.lock().unwrap().controlled
    }

    /// Whether our keyboard focus is in a text field (and a password field), for a peer
    /// that asked for it. Send it when it changes, on [`Event::VideoRequested`] and on
    /// [`Event::Entered`]; dropped while [`Session::text_focus_wanted`] is false.
    pub fn send_text_focus(&self, editing: bool, secure: bool) {
        if self.text_focus_wanted() {
            self.shared.send(Control::TextFocus { editing, secure });
        }
    }

    /// Sends one encoded audio packet while the peer views our screen. Dropped when the
    /// path carries no datagrams: late sound is worse than none.
    pub fn send_audio(&self, payload: Vec<u8>) {
        if self.shared.hosting.load(Ordering::Acquire) {
            let bytes = protocol::encode_datagram(&Datagram::Audio(payload));
            if let Err(err) = self.shared.conn.send_datagram(bytes.into()) {
                trace!("audio packet dropped: {err}");
            }
        }
    }

    /// Sends one encoded packet of our microphone while we control the peer. Dropped like
    /// `send_audio` when the path carries no datagrams.
    pub fn send_microphone(&self, payload: Vec<u8>) {
        if self.shared.controlling.load(Ordering::Acquire) {
            let bytes = protocol::encode_datagram(&Datagram::Microphone(payload));
            if let Err(err) = self.shared.conn.send_datagram(bytes.into()) {
                trace!("microphone packet dropped: {err}");
            }
        }
    }

    /// Our screen locked: asks the peer to lock too.
    pub fn send_lock(&self) {
        self.shared.send(Control::Lock);
    }

    /// Tells the peer how to wake this machine (see [`Control::WakeAddress`]).
    pub fn send_wake_address(&self, mac: Vec<u8>) {
        self.shared.send(Control::WakeAddress(mac));
    }

    /// The user here takes the machine back from the peer: releases its input, stops
    /// sharing the screen, and tells the peer to stop. False if it wasn't using it.
    pub fn take_back(&self) -> bool {
        let events = &self.shared.events;
        let controlled = {
            let mut rx = self.shared.rx.lock().unwrap();
            let controlled = rx.controlled;
            if controlled {
                rx.release(events); // lifts held input, reports `Left`
            }
            controlled
        };
        let hosting = self.shared.hosting.swap(false, Ordering::AcqRel);
        if !controlled && !hosting {
            return false;
        }
        if hosting {
            stop_rate_control(&self.shared);
            let _ = events.send(Event::VideoStopped);
        }
        self.shared.send(Control::TakeBack);
        true
    }

    /// Sends an extra ping; the answer arrives as [`Event::Latency`].
    pub fn ping(&self) {
        send_ping(&self.shared);
    }

    /// Whether its connection hasn't ended.
    pub fn is_open(&self) -> bool {
        self.shared.conn.close_reason().is_none()
    }

    /// Closes the connection and waits until its final events (releases,
    /// [`Event::Disconnected`]) have been emitted.
    pub async fn shutdown(&self, reason: &str) {
        self.shared.conn.close(0u32.into(), reason.as_bytes());
        self.finished().await;
    }

    /// Closes the connection without waiting: the peer sees it end at once, rather than
    /// when its heartbeat gives up. The final events still follow.
    pub(crate) fn close(&self, reason: &str) {
        self.shared.conn.close(0u32.into(), reason.as_bytes());
    }

    /// Resolves once the session has ended for any reason.
    pub async fn finished(&self) {
        let handle = self.supervisor.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        } else {
            // Another caller is awaiting the supervisor; wait for the connection instead.
            self.shared.conn.closed().await;
        }
    }
}

fn send_ping(shared: &Shared) {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();
    let mut pings = shared.pings.lock().unwrap();
    pings.retain(|_, sent| now.duration_since(*sent) < RELAY_DEAD_AFTER);
    pings.insert(nonce, now);
    drop(pings);
    shared.send(Control::Ping { nonce });
}

async fn write_loop(mut send: SendStream, mut rx: mpsc::UnboundedReceiver<Control>) {
    let mut buf = Vec::new();
    while let Some(first) = rx.recv().await {
        // Batch whatever is already queued into one write.
        buf.clear();
        buf.extend(protocol::encode_frame(&first));
        while let Ok(next) = rx.try_recv() {
            buf.extend(protocol::encode_frame(&next));
        }
        if let Err(err) = send.write_all(&buf).await {
            debug!("control stream write failed: {err}");
            return;
        }
    }
}

async fn control_loop(shared: Arc<Shared>, mut recv: RecvStream) {
    loop {
        let msg = match protocol::read_frame(&mut recv).await {
            Ok(msg) => msg,
            Err(err) => {
                debug!("control stream ended: {err:#}");
                return;
            }
        };
        let events = &shared.events;
        match msg {
            Control::Ping { nonce } => shared.send(Control::Pong { nonce }),
            Control::Pong { nonce } => {
                let sent = shared.pings.lock().unwrap().remove(&nonce);
                if let Some(sent) = sent {
                    let ms = shared.started.elapsed().as_millis() as u64;
                    shared.last_pong_ms.store(ms, Ordering::Release);
                    let _ = events.send(Event::Latency(sent.elapsed()));
                }
            }
            Control::Enter => {
                let mut rx = shared.rx.lock().unwrap();
                if !rx.controlled {
                    rx.controlled = true;
                    let _ = events.send(Event::Entered);
                }
            }
            Control::Leave => shared.rx.lock().unwrap().release(events),
            Control::Motion(m) => shared.rx.lock().unwrap().catch_up(m, events),
            Control::Key { code, down, motion } => {
                let mut rx = shared.rx.lock().unwrap();
                rx.catch_up(motion, events);
                if rx.controlled && rx.held.key(code, down) {
                    let _ = events.send(Event::Key { code, down });
                }
            }
            Control::Button { button, down, motion } => {
                let mut rx = shared.rx.lock().unwrap();
                rx.catch_up(motion, events);
                if rx.controlled && rx.held.button(button, down) {
                    let _ = events.send(Event::Button { button, down });
                }
            }
            Control::Consumer { usage, down } => {
                let mut rx = shared.rx.lock().unwrap();
                if rx.controlled && rx.held.consumer(usage, down) {
                    let _ = events.send(Event::Consumer { usage, down });
                }
            }
            Control::VideoStart(params) => {
                shared.peer_draws_cursor.store(params.codecs & video::DRAWS_CURSOR != 0, Ordering::Release);
                shared.peer_wants_text_focus.store(params.codecs & video::TEXT_FOCUS != 0, Ordering::Release);
                shared.hosting.store(true, Ordering::Release);
                let _ = events.send(Event::VideoRequested(params));
                start_rate_control(&shared, params.bitrate_kbps);
            }
            Control::VideoStop => {
                shared.peer_draws_cursor.store(false, Ordering::Release);
                shared.peer_wants_text_focus.store(false, Ordering::Release);
                if shared.hosting.swap(false, Ordering::AcqRel) {
                    stop_rate_control(&shared);
                    let _ = events.send(Event::VideoStopped);
                }
            }
            Control::VideoKeyframe => {
                let _ = events.send(Event::KeyframeRequested);
            }
            Control::PointerAbs { x, y, display } => {
                if shared.rx.lock().unwrap().controlled {
                    let _ = events.send(Event::PointerAbs { x, y, display });
                }
            }
            Control::Confine { display, edges } => {
                if shared.rx.lock().unwrap().controlled {
                    let _ = events.send(Event::Confine { display, edges });
                }
            }
            Control::EdgeExit { edge, along, display } => {
                if shared.controlling.load(Ordering::Acquire) {
                    let _ = events.send(Event::EdgeExit { edge, along, display });
                }
            }
            Control::DisplayList(list) => {
                let _ = events.send(Event::DisplayList(list));
            }
            Control::Wheel { dx, dy, motion } => {
                let mut rx = shared.rx.lock().unwrap();
                rx.catch_up(motion, events);
                if rx.controlled {
                    let _ = events.send(Event::Wheel { dx, dy });
                }
            }
            Control::Text(text) => {
                if shared.rx.lock().unwrap().controlled {
                    let _ = events.send(Event::Text(text));
                }
            }
            Control::Gesture { kind, phase, value } => {
                if shared.rx.lock().unwrap().controlled {
                    let _ = events.send(Event::Gesture { kind, phase, value });
                }
            }
            Control::Pen { phase, tool, display, mut samples } => {
                if shared.rx.lock().unwrap().controlled {
                    samples.truncate(protocol::MAX_PEN_SAMPLES);
                    let _ = events.send(Event::Pen { phase, tool, display, samples });
                }
            }
            Control::Lock => {
                if !shared.peer_is_remote {
                    let _ = events.send(Event::LockRequested);
                }
            }
            Control::WakeAddress(mac) => {
                if mac.len() == 6 && !shared.peer_is_remote {
                    let _ = events.send(Event::WakeAddress(mac));
                }
            }
            Control::TakeBack => {
                let was_controlling = shared.controlling.swap(false, Ordering::AcqRel);
                let was_viewing = shared.viewing.swap(false, Ordering::AcqRel);
                if was_controlling || was_viewing {
                    let _ = events.send(Event::TakenBack);
                }
            }
            Control::TextFocus { editing, secure } => {
                if shared.viewing.load(Ordering::Acquire) && shared.controlling.load(Ordering::Acquire) {
                    let _ = events.send(Event::TextFocus { editing, secure });
                }
            }
            Control::Hello { .. } => warn!("unexpected hello mid-session"),
        }
    }
}

async fn datagram_loop(shared: Arc<Shared>) {
    while let Ok(bytes) = shared.conn.read_datagram().await {
        match protocol::decode_datagram(&bytes) {
            Ok(Datagram::Motion(m)) => shared.rx.lock().unwrap().catch_up(m, &shared.events),
            Ok(Datagram::Audio(payload)) => {
                if shared.viewing.load(Ordering::Acquire) {
                    let _ = shared.events.send(Event::Audio(payload));
                }
            }
            Ok(Datagram::Microphone(payload)) => {
                if shared.rx.lock().unwrap().controlled {
                    let _ = shared.events.send(Event::Microphone(payload));
                }
            }
            Ok(Datagram::Cursor(c)) => {
                if let Some(event) = cursor_event(&shared, c) {
                    let _ = shared.events.send(event);
                }
            }
            Err(err) => warn!("bad datagram: {err:#}"),
        }
    }
}

/// A host pointer position as an event, brought up to date with the motion sent since the
/// host read it; None if stale or not viewing.
fn cursor_event(shared: &Shared, c: Cursor) -> Option<Event> {
    if !shared.viewing.load(Ordering::Acquire) {
        return None;
    }
    if shared.last_cursor_seq.fetch_max(c.seq, Ordering::AcqRel) >= c.seq {
        return None; // reordered: a newer position is already shown
    }
    let (pending_dx, pending_dy) = if shared.controlling.load(Ordering::Acquire) {
        let mut tx = shared.motion.lock().unwrap();
        let current = tx.sender.current();
        tx.history.pending(c.applied, current)
    } else {
        (0, 0)
    };
    Some(Event::Cursor { x: c.x, y: c.y, visible: c.visible, shape: c.shape, pending_dx, pending_dy })
}

async fn heartbeat_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stalled = false;
    loop {
        tick.tick().await;
        send_ping(&shared);
        let now_ms = shared.started.elapsed().as_millis() as u64;
        let silent = Duration::from_millis(now_ms - shared.last_pong_ms.load(Ordering::Acquire));
        let (stall_after, dead_after) =
            if shared.video.relayed() { (RELAY_STALL_AFTER, RELAY_DEAD_AFTER) } else { (STALL_AFTER, DEAD_AFTER) };
        if silent >= dead_after {
            warn!("no heartbeat for {silent:?}, closing connection");
            shared.conn.close(1u32.into(), b"heartbeat timeout");
            return;
        }
        if silent >= stall_after && !stalled {
            stalled = true;
            warn!("no heartbeat for {silent:?}, releasing input");
            shared.controlling.store(false, Ordering::Release);
            shared.rx.lock().unwrap().release(&shared.events);
            let _ = shared.events.send(Event::Stalled);
        } else if silent < stall_after && stalled {
            stalled = false;
            let _ = shared.events.send(Event::Recovered);
        }
    }
}

async fn path_loop(shared: Arc<Shared>) {
    let conn = shared.conn.clone();
    let mut paths = conn.paths_stream();
    let mut last_direct = None;
    while let Some(list) = paths.next().await {
        let Some(path) = list.iter().find(|p| p.is_selected()) else { continue };
        let direct = path.is_ip();
        if last_direct != Some(direct) {
            last_direct = Some(direct);
            shared.video.set_relayed(!direct);
            info!("connected to {} {}", shared.peer_name, if direct { "directly" } else { "through a relay" });
            let _ = shared.events.send(Event::Path { direct, rtt: path.rtt() });
        }
    }
}

fn start_rate_control(shared: &Arc<Shared>, max_kbps: u32) {
    let mut relayed = shared.video.relayed();
    let mut rc = RateController::new(max_kbps, relayed);
    let _ = shared.events.send(Event::VideoBitrate(rc.kbps()));
    shared.video.take_stats(); // drop measurements from an earlier viewing
    let task = tokio::spawn({
        let shared = shared.clone();
        async move {
            let mut tick = tokio::time::interval(video::RATE_TICK);
            tick.tick().await;
            loop {
                tick.tick().await;
                if relayed != shared.video.relayed() {
                    // Another path: nothing learned about the old one holds.
                    relayed = !relayed;
                    rc = RateController::new(max_kbps, relayed);
                    shared.video.take_stats();
                    info!("video bitrate {} kbit/s {}", rc.kbps(), if relayed { "through the relay" } else { "on the direct path" });
                    let _ = shared.events.send(Event::VideoBitrate(rc.kbps()));
                    continue;
                }
                if let Some(kbps) = rc.tick(shared.video.take_stats(), tokio::time::Instant::now()) {
                    let _ = shared.events.send(Event::VideoBitrate(kbps));
                }
            }
        }
    });
    if let Some(old) = shared.rate_task.lock().unwrap().replace(task) {
        old.abort();
    }
}

fn stop_rate_control(shared: &Shared) {
    if let Some(task) = shared.rate_task.lock().unwrap().take() {
        task.abort();
    }
}

/// Accepts the peer's unidirectional streams and routes them by their first byte.
async fn uni_loop(shared: Arc<Shared>) {
    let (frames_tx, frames_rx) = mpsc::unbounded_channel();
    let deliver = {
        let shared = shared.clone();
        move |frame: video::Frame| {
            if shared.viewing.load(Ordering::Acquire) {
                let _ = shared.events.send(Event::VideoFrame { payload: frame.payload, keyframe: frame.keyframe });
            }
        }
    };
    let request_keyframe = {
        let shared = shared.clone();
        move || {
            if shared.viewing.load(Ordering::Acquire) {
                shared.send(Control::VideoKeyframe);
            }
        }
    };
    let orderer = tokio::spawn(video::receive_loop(frames_rx, deliver, request_keyframe));

    while let Ok(mut recv) = shared.conn.accept_uni().await {
        let shared = shared.clone();
        let frames_tx = frames_tx.clone();
        tokio::spawn(async move {
            let mut kind = [0u8; 1];
            if recv.read_exact(&mut kind).await.is_err() {
                return;
            }
            match kind[0] {
                protocol::STREAM_VIDEO => {
                    let Ok(bytes) = recv.read_to_end(video::MAX_FRAME_BYTES).await else { return };
                    if let Some(frame) = video::parse_frame(bytes) {
                        let _ = frames_tx.send(frame);
                    }
                }
                protocol::STREAM_CLIPBOARD => match recv.read_to_end(MAX_CLIPBOARD_BYTES).await {
                    Ok(bytes) => {
                        let _ = shared.events.send(Event::Clipboard(bytes));
                    }
                    Err(err) => warn!("clipboard from peer not received: {err}"),
                },
                // A remote control sends files on purpose, never as clipboard contents.
                protocol::STREAM_FILE => {
                    crate::files::receive(recv, shared.events.clone(), !shared.peer_is_remote).await;
                }
                protocol::STREAM_CURSOR => {
                    let Ok(bytes) = recv.read_to_end(protocol::MAX_CURSOR_IMAGE_BYTES).await else { return };
                    match postcard::from_bytes::<CursorImage>(&bytes) {
                        Ok(image) if shared.viewing.load(Ordering::Acquire) => {
                            let _ = shared.events.send(Event::CursorImage(image));
                        }
                        Ok(_) => {}
                        Err(err) => warn!("bad cursor image: {err}"),
                    }
                }
                other => warn!("unknown stream kind {other}"),
            }
        });
    }
    orderer.abort();
}

/// Waits for the connection to end, stops the session tasks and emits the final events.
async fn supervise(shared: Arc<Shared>, tasks: Vec<JoinHandle<()>>) {
    let reason = shared.conn.closed().await.to_string();
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    shared.controlling.store(false, Ordering::Release);
    shared.rx.lock().unwrap().release(&shared.events);
    if shared.hosting.swap(false, Ordering::AcqRel) {
        stop_rate_control(&shared);
        let _ = shared.events.send(Event::VideoStopped);
    }
    let _ = shared.events.send(Event::Disconnected { reason });
}
