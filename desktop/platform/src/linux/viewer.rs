//! Shows the peer's screen in a window (X11): FFmpeg decodes on a thread of its own
//! ([`crate::avcodec`]), the picture is scaled to fit and put with PutImage on a connection
//! of the viewer's own, whose events another thread reads. The peer's pointer is drawn over
//! it here ([`crate::remote_cursor`]), by a third. Clicking the picture (or just moving into
//! it) reports where, as fractions, so the app can take control there; one viewer at a time.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
    ImageFormat, ImageOrder, KeyButMask, NotifyMode, PropMode, Rectangle, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::drop::DropTarget;
use super::monitors;
use crate::avcodec;
use crate::cursor::{CursorLook, decode_png};
use crate::remote_cursor::{Area, Position, RemoteCursor};
use crate::video::{scale_bgra, unpack};

pub use crate::viewer_event::{Options, ViewerEvent, ViewerHandler};

/// This viewer has everything in [`crate::viewer_event`], and draws the peer's pointer.
pub const EXTRAS: bool = true;

/// One open viewer: its connection, window, and latest picture.
struct Viewer {
    conn: RustConnection,
    screen: usize,
    window: Window,
    gc: u32,
    depth: u8,
    wm_protocols: u32,
    wm_delete: u32,
    wm_state: u32,
    full_screen: u32,
    size: Mutex<(u16, u16)>,
    picture: Mutex<Picture>,
    cursor: Mutex<RemoteCursor>,
    /// Tells the pointer's thread that it moved (true) or that the window is gone.
    cursor_moved: (Mutex<Moved>, Condvar),
    drops: Mutex<DropTarget>,
    /// The next picture gives the window its shape.
    shape: AtomicBool,
    /// Coming into the picture counts: the pointer has been outside since it last did.
    hover_armed: AtomicBool,
}

#[derive(Default)]
struct Moved {
    moved: bool,
    closed: bool,
}

#[derive(Default)]
struct Picture {
    bgra: Vec<u8>,
    width: usize,
    height: usize,
    /// `bgra` scaled to the window, without the pointer; and where it is there.
    scaled: Vec<u8>,
    at: (i16, i16, u16, u16),
    /// Where the pointer was last drawn, in `scaled`.
    pointer: Option<Area>,
}

struct Open {
    viewer: Arc<Viewer>,
    frames: Sender<Vec<u8>>,
    handler: ViewerHandler,
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);
static OPTIONS: Mutex<Options> = Mutex::new(Options { hover: false, keep_shape: false });

/// Whether FFmpeg (libavcodec) is installed to decode with.
pub fn supported() -> bool {
    avcodec::available()
}

/// Whether it also decodes HEVC.
pub fn decodes_hevc() -> bool {
    avcodec::hevc_available()
}

/// Any time.
pub fn set_options(options: Options) {
    *OPTIONS.lock().unwrap() = options;
}

pub fn is_open() -> bool {
    OPEN.lock().unwrap().is_some()
}

/// Opens the viewer. Returns its picture area in pixels.
pub fn open(title: &str, handler: ViewerHandler) -> Option<(u32, u32)> {
    if is_open() {
        return size();
    }
    let viewer = match create(title) {
        Ok(viewer) => Arc::new(viewer),
        Err(err) => {
            tracing::warn!("no viewer window: {err}");
            return None;
        }
    };
    let (frames, rx) = channel();
    *OPEN.lock().unwrap() = Some(Open { viewer: viewer.clone(), frames, handler });
    let decoding = viewer.clone();
    let events = viewer.clone();
    let pointer = viewer.clone();
    let started = std::thread::Builder::new().name("viewer".into()).spawn(move || decode_loop(rx, decoding)).is_ok()
        && std::thread::Builder::new().name("viewer events".into()).spawn(move || event_loop(events)).is_ok()
        && std::thread::Builder::new().name("viewer pointer".into()).spawn(move || cursor_loop(pointer)).is_ok();
    if !started {
        OPEN.lock().unwrap().take();
        return None;
    }
    size()
}

/// The picture area in pixels.
pub fn size() -> Option<(u32, u32)> {
    let open = OPEN.lock().unwrap();
    let (w, h) = *open.as_ref()?.viewer.size.lock().unwrap();
    Some((w.max(1) as u32, h.max(1) as u32))
}

/// One frame from the peer (any thread).
pub fn frame(payload: Vec<u8>) {
    if let Some(open) = OPEN.lock().unwrap().as_ref() {
        let _ = open.frames.send(payload);
    }
}

/// Closes the viewer (any thread).
pub fn close() {
    if let Some(open) = OPEN.lock().unwrap().as_ref() {
        let v = &open.viewer;
        let _ = v.conn.destroy_window(v.window);
        let _ = v.conn.flush();
    }
}

fn viewer() -> Option<Arc<Viewer>> {
    OPEN.lock().unwrap().as_ref().map(|o| o.viewer.clone())
}

/// Another of the peer's displays comes next: the window takes its shape.
pub fn new_shape() {
    if let Some(v) = viewer() {
        v.shape.store(true, Ordering::Release);
    }
}

impl Viewer {
    fn change_cursor(&self, change: impl FnOnce(&mut RemoteCursor) -> bool) {
        if change(&mut self.cursor.lock().unwrap()) {
            self.cursor_moved.0.lock().unwrap().moved = true;
            self.cursor_moved.1.notify_one();
        }
    }
}

/// Where the peer's pointer is (fractions 0..=65535). `pending`: the motion sent since;
/// `controlling`: from here.
pub fn cursor(x: u16, y: u16, visible: bool, shape: u32, pending: (i64, i64), controlling: bool) {
    let position = Position { x, y, visible, shape, pending };
    if let Some(v) = viewer() {
        v.change_cursor(|c| {
            c.update(position, controlling);
            true
        });
    }
}

pub fn cursor_look(look: CursorLook) {
    let Some(v) = viewer() else { return };
    let Some((rgba, width, height)) = decode_png(&look.png) else {
        return tracing::warn!("can't read the other computer's pointer");
    };
    v.change_cursor(|c| {
        c.set_look(look, rgba, width, height);
        true
    });
}

/// This motion was just sent to the peer: its pointer moves here right away.
pub fn pointer_moved(dx: i64, dy: i64) {
    if let Some(v) = viewer() {
        v.change_cursor(|c| c.moved(dx, dy));
    }
}

/// The peer's pointer was just put there.
pub fn pointer_jumped(x: u16, y: u16) {
    if let Some(v) = viewer() {
        v.change_cursor(|c| {
            c.jump(x, y);
            true
        });
    }
}

/// The stream starts over, perhaps with the pointer in the picture.
pub fn reset_cursor() {
    if let Some(v) = viewer() {
        v.change_cursor(|c| {
            *c = RemoteCursor::default();
            true
        });
    }
}

/// Back from the peer: the pointer may still be over the picture, which doesn't count as
/// coming into it until it has left.
pub fn disarm_hover() {
    if let Some(v) = viewer() {
        v.hover_armed.store(false, Ordering::Release);
    }
}

pub fn toggle_full_screen() {
    if let Some(v) = viewer() {
        set_full_screen(&v, 2);
    }
}

/// `how`: 0 off, 2 the other way.
fn set_full_screen(v: &Viewer, how: u32) {
    let root = v.conn.setup().roots[v.screen].root;
    let event = ClientMessageEvent::new(32, v.window, v.wm_state, [how, v.full_screen, 0, 1, 0]);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = v.conn.send_event(false, root, mask, event);
    let _ = v.conn.flush();
}

/// Just outside the picture, on the desktop: past `edge` (0 left, 1 right, 2 top, 3 bottom),
/// `along` it (a fraction 0..=65535). Or at the desktop's edge, where there is no outside.
pub fn outside(edge: u8, along: u16) -> Option<(i32, i32)> {
    const GAP: i32 = 12;
    let v = viewer()?;
    let root = v.conn.setup().roots[v.screen].root;
    let origin = v.conn.translate_coordinates(v.window, root, 0, 0).ok()?.reply().ok()?;
    let (x, y, w, h) = v.picture.lock().unwrap().at;
    let (left, top) = ((origin.dst_x + x) as i32, (origin.dst_y + y) as i32);
    let (w, h) = (w as i32, h as i32);
    let along = |size: i32| (along as f64 / 65535.0 * (size - 1) as f64) as i32;
    let (px, py) = match edge {
        0 => (left - GAP, top + along(h)),
        1 => (left + w + GAP, top + along(h)),
        2 => (left + along(w), top - GAP),
        _ => (left + along(w), top + h + GAP),
    };
    let displays = monitors::list(&v.conn, v.screen);
    let on = |d: &&crate::video::Display, x: i32, y: i32| {
        x >= d.left && y >= d.top && x < d.left + d.width as i32 && y < d.top + d.height as i32
    };
    if displays.iter().any(|d| on(&d, px, py)) {
        return Some((px, py));
    }
    let d = displays.iter().find(|d| on(d, left + w / 2, top + h / 2)).or(displays.first())?;
    Some((px.clamp(d.left, d.left + d.width as i32 - 1), py.clamp(d.top, d.top + d.height as i32 - 1)))
}

fn create(title: &str) -> anyhow::Result<Viewer> {
    let (conn, screen) = RustConnection::connect(None)?;
    let setup = conn.setup();
    let s = &setup.roots[screen];
    let (root, depth, black) = (s.root, s.root_depth, s.black_pixel);
    // Pictures are put as 32-bit BGRA: the usual TrueColor layout, little-endian.
    let bgra = setup.image_byte_order == ImageOrder::LSB_FIRST
        && setup.pixmap_formats.iter().any(|f| f.depth == depth && f.bits_per_pixel == 32)
        && (depth == 24 || depth == 32);
    anyhow::ensure!(bgra, "unsupported display format (depth {depth})");
    let atom = |name: &[u8]| -> anyhow::Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    let (wm_protocols, wm_delete) = (atom(b"WM_PROTOCOLS")?, atom(b"WM_DELETE_WINDOW")?);
    let (net_wm_name, utf8) = (atom(b"_NET_WM_NAME")?, atom(b"UTF8_STRING")?);

    let (width, height) = (1280u16, 800u16);
    let window = conn.generate_id()?;
    let events = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::BUTTON_PRESS
        | EventMask::KEY_PRESS
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let aux = CreateWindowAux::new().background_pixel(black).event_mask(events);
    conn.create_window(0, window, root, 0, 0, width, height, 0, WindowClass::INPUT_OUTPUT, 0, &aux)?;
    conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes())?;
    conn.change_property8(PropMode::REPLACE, window, net_wm_name, utf8, title.as_bytes())?;
    conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, b"kvm\0KVM\0")?;
    conn.change_property32(PropMode::REPLACE, window, wm_protocols, AtomEnum::ATOM, &[wm_delete])?;
    let (wm_state, full_screen) = (atom(b"_NET_WM_STATE")?, atom(b"_NET_WM_STATE_FULLSCREEN")?);
    let drops = DropTarget::new(&conn, window)?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, window, &CreateGCAux::new().foreground(black).graphics_exposures(0))?;
    conn.map_window(window)?;
    conn.flush()?;
    Ok(Viewer {
        conn,
        screen,
        window,
        gc,
        depth,
        wm_protocols,
        wm_delete,
        wm_state,
        full_screen,
        size: Mutex::new((width, height)),
        picture: Mutex::new(Picture::default()),
        cursor: Mutex::default(),
        cursor_moved: Default::default(),
        drops: Mutex::new(drops),
        shape: AtomicBool::new(true),
        hover_armed: AtomicBool::new(true),
    })
}

fn notify(viewer: &Viewer, event: ViewerEvent) {
    let handler = OPEN.lock().unwrap().as_ref().filter(|o| o.viewer.window == viewer.window).map(|o| o.handler.clone());
    if let Some(handler) = handler {
        handler(event);
    }
}

/// Where the picture goes in a `cw` x `ch` window, keeping its aspect ratio: x, y, w, h.
fn picture_rect(cw: u16, ch: u16, width: usize, height: usize) -> (i16, i16, u16, u16) {
    let scale = (cw as f64 / width.max(1) as f64).min(ch as f64 / height.max(1) as f64);
    let (w, h) = (((width as f64 * scale) as u16).max(1), ((height as f64 * scale) as u16).max(1));
    (((cw - w.min(cw)) / 2) as i16, ((ch - h.min(ch)) / 2) as i16, w, h)
}

/// A point in the window as fractions of the picture, if it is in it and `inset` pixels
/// from its edges.
fn fraction(v: &Viewer, x: i16, y: i16, inset: i32) -> Option<(u16, u16)> {
    let (pw, ph) = {
        let p = v.picture.lock().unwrap();
        (p.width, p.height)
    };
    let (cw, ch) = *v.size.lock().unwrap();
    let (rx, ry, rw, rh) = picture_rect(cw, ch, pw, ph);
    let (x, y, rw, rh) = ((x - rx) as i32, (y - ry) as i32, rw as i32, rh as i32);
    let inside = pw > 0 && x >= inset && y >= inset && x < rw - inset && y < rh - inset;
    inside.then(|| ((x as f64 / rw as f64 * 65535.0) as u16, (y as f64 / rh as f64 * 65535.0) as u16))
}

/// The first picture is here: the window gets its shape, as large as the monitor allows.
fn give_shape(v: &Viewer, width: usize, height: usize) {
    if OPTIONS.lock().unwrap().keep_shape || is_full_screen(v) {
        return;
    }
    let displays = monitors::list(&v.conn, v.screen);
    let Some(d) = displays.iter().find(|d| d.main).or(displays.first()) else { return };
    // Room for the panel and the title bar.
    let (room_w, room_h) = ((d.width as i32 - 80).max(320), (d.height as i32 - 140).max(200));
    let scale = (room_w as f64 / width as f64).min(room_h as f64 / height as f64);
    let (w, h) = ((width as f64 * scale) as u32, (height as f64 * scale) as u32);
    let at = (d.left + (d.width as i32 - w as i32) / 2, d.top + (d.height as i32 - h as i32) / 2);
    let _ = v.conn.configure_window(v.window, &ConfigureWindowAux::new().x(at.0).y(at.1).width(w).height(h));
    let _ = v.conn.flush();
}

fn is_full_screen(v: &Viewer) -> bool {
    let states = v.conn.get_property(false, v.window, v.wm_state, AtomEnum::ATOM, 0, 32).ok().and_then(|c| c.reply().ok());
    states.and_then(|r| r.value32().map(|mut all| all.any(|a| a == v.full_screen))).unwrap_or(false)
}

fn event_loop(viewer: Arc<Viewer>) {
    let v = &*viewer;
    while let Ok(event) = v.conn.wait_for_event() {
        match event {
            Event::Expose(e) if e.count == 0 => draw(v),
            Event::ConfigureNotify(e) => {
                let changed = {
                    let mut size = v.size.lock().unwrap();
                    let changed = *size != (e.width, e.height);
                    *size = (e.width, e.height);
                    changed
                };
                if changed && e.width > 0 && e.height > 0 {
                    notify(v, ViewerEvent::Resized { width: e.width as u32, height: e.height as u32 });
                }
            }
            Event::ButtonPress(e) if e.detail == 1 => {
                if let Some((x, y)) = fraction(v, e.event_x, e.event_y, 0) {
                    notify(v, ViewerEvent::Clicked { x, y });
                }
            }
            Event::MotionNotify(e) => {
                let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
                if u16::from(e.state) & u16::from(buttons) != 0 || !OPTIONS.lock().unwrap().hover {
                    continue;
                }
                // A few pixels inside, so brushing the edge doesn't count.
                if let Some((x, y)) = fraction(v, e.event_x, e.event_y, 6) {
                    if v.hover_armed.swap(false, Ordering::AcqRel) {
                        notify(v, ViewerEvent::Hovered { x, y });
                    }
                } else if fraction(v, e.event_x, e.event_y, 0).is_none() {
                    v.hover_armed.store(true, Ordering::Release);
                }
            }
            // (Not when it is grabbed for the peer, or let go again.)
            Event::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => v.hover_armed.store(true, Ordering::Release),
            Event::KeyPress(e) => match e.detail {
                95 => set_full_screen(v, 2), // F11
                9 => set_full_screen(v, 0),  // Escape
                _ => {}
            },
            Event::SelectionNotify(e) => {
                let files = v.drops.lock().unwrap().arrived(&v.conn, &e);
                if !files.is_empty() {
                    notify(v, ViewerEvent::Dropped(files));
                }
            }
            Event::ClientMessage(e) if e.type_ == v.wm_protocols && e.data.as_data32()[0] == v.wm_delete => {
                let _ = v.conn.destroy_window(v.window);
                let _ = v.conn.flush();
            }
            Event::ClientMessage(e) => v.drops.lock().unwrap().message(&v.conn, &e),
            Event::DestroyNotify(e) if e.window == v.window => break,
            _ => {}
        }
    }
    v.cursor_moved.0.lock().unwrap().closed = true;
    v.cursor_moved.1.notify_one();
    // Closed first (dropping the frame channel stops the decoder), then the app hears.
    let open = {
        let mut open = OPEN.lock().unwrap();
        if open.as_ref().is_some_and(|o| o.viewer.window == v.window) { open.take() } else { None }
    };
    if let Some(open) = open {
        (open.handler)(ViewerEvent::Closed);
    }
}

fn decode_loop(frames: Receiver<Vec<u8>>, viewer: Arc<Viewer>) {
    // The one for the codec the peer last sent.
    let mut decoder: Option<(bool, avcodec::Decoder)> = None;
    let mut bgra = Vec::new();
    while let Ok(mut payload) = frames.recv() {
        // Behind? Decode everything (later frames build on earlier ones) but draw once.
        let mut size = None;
        loop {
            if let Some((hevc, _, annex_b)) = unpack(&payload) {
                if decoder.as_ref().is_none_or(|(is, _)| *is != hevc) {
                    decoder = avcodec::Decoder::for_codec(hevc).map(|d| (hevc, d));
                    if decoder.is_none() {
                        tracing::warn!("no decoder for the picture (is FFmpeg's libavcodec installed?)");
                        return;
                    }
                }
                if let Some((_, decoder)) = decoder.as_mut() {
                    size = decoder.decode(&annex_b, &mut bgra).or(size);
                }
            }
            match frames.try_recv() {
                Ok(next) => payload = next,
                Err(_) => break,
            }
        }
        let Some((w, h)) = size else { continue };
        {
            let mut p = viewer.picture.lock().unwrap();
            std::mem::swap(&mut p.bgra, &mut bgra);
            (p.width, p.height) = (w, h);
        }
        draw(&viewer);
        if viewer.shape.swap(false, Ordering::AcqRel) {
            give_shape(&viewer, w, h);
        }
    }
}

/// Paints the latest picture, scaled to fit, with black bars around it.
fn draw(v: &Viewer) {
    let (cw, ch) = *v.size.lock().unwrap();
    let mut guard = v.picture.lock().unwrap();
    let p = &mut *guard;
    let c = &v.conn;
    if p.width == 0 || cw == 0 || ch == 0 {
        p.at = Default::default();
        let _ = c.poly_fill_rectangle(v.window, v.gc, &[Rectangle { x: 0, y: 0, width: cw, height: ch }]);
        let _ = c.flush();
        return;
    }
    let (x, y, w, h) = picture_rect(cw, ch, p.width, p.height);
    let bars = [
        Rectangle { x: 0, y: 0, width: cw, height: y as u16 },
        Rectangle { x: 0, y: y + h as i16, width: cw, height: ch.saturating_sub(y as u16 + h) },
        Rectangle { x: 0, y, width: x as u16, height: h },
        Rectangle { x: x + w as i16, y, width: cw.saturating_sub(x as u16 + w), height: h },
    ];
    let bars: Vec<Rectangle> = bars.into_iter().filter(|r| r.width > 0 && r.height > 0).collect();
    if !bars.is_empty() {
        let _ = c.poly_fill_rectangle(v.window, v.gc, &bars);
    }
    scale_bgra(&p.bgra, p.width, p.height, w as usize, h as usize, &mut p.scaled);
    p.at = (x, y, w, h);
    // The pointer goes on for as long as it takes to send.
    let pointer = {
        let cursor = v.cursor.lock().unwrap();
        cursor.area(w as usize, h as usize).and_then(|at| {
            let part = at.within(w as usize, h as usize)?;
            let under = cut(&p.scaled, w as usize, part);
            let mut over = under.clone();
            cursor.draw(at, part, &mut over);
            paste(&mut p.scaled, w as usize, part, &over);
            Some((part, under))
        })
    };
    // In bands that fit the server's request size.
    let row = w as usize * 4;
    let rows = ((c.maximum_request_bytes().saturating_sub(64)) / row).clamp(1, h as usize);
    for (i, band) in p.scaled.chunks(rows * row).enumerate() {
        let top = y + (i * rows) as i16;
        let n = (band.len() / row) as u16;
        let _ = c.put_image(ImageFormat::Z_PIXMAP, v.window, v.gc, w, n, x, top, 0, v.depth, band);
    }
    let _ = c.flush();
    p.pointer = pointer.as_ref().map(|(part, _)| *part);
    if let Some((part, under)) = pointer {
        paste(&mut p.scaled, w as usize, part, &under);
    }
}

/// The rows of a part of a picture `width` wide.
fn cut(picture: &[u8], width: usize, part: Area) -> Vec<u8> {
    let rows = (0..part.height).map(|row| ((part.y as usize + row) * width + part.x as usize) * 4);
    rows.flat_map(|at| &picture[at..at + part.width * 4]).copied().collect()
}

fn paste(picture: &mut [u8], width: usize, part: Area, from: &[u8]) {
    for (row, from) in from.chunks_exact(part.width * 4).enumerate() {
        let at = ((part.y as usize + row) * width + part.x as usize) * 4;
        picture[at..at + from.len()].copy_from_slice(from);
    }
}

/// Keeps the pointer where it is, between pictures.
fn cursor_loop(viewer: Arc<Viewer>) {
    let (state, changed) = &viewer.cursor_moved;
    loop {
        {
            let mut state = changed.wait_while(state.lock().unwrap(), |s| !s.moved && !s.closed).unwrap();
            if state.closed {
                return;
            }
            state.moved = false;
        }
        draw_pointer(&viewer);
        // A mouse can move a thousand times a second; no monitor shows that.
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Only the pointer: takes it off where it was, and puts it where it is.
fn draw_pointer(v: &Viewer) {
    let mut guard = v.picture.lock().unwrap();
    let p = &mut *guard;
    let (x, y, w, h) = p.at;
    let (w, h) = (w as usize, h as usize);
    if p.scaled.len() < w * h * 4 || w == 0 {
        return;
    }
    let cursor = v.cursor.lock().unwrap();
    let at = cursor.area(w, h);
    let now = at.and_then(|at| at.within(w, h));
    if now.is_none() && p.pointer.is_none() {
        return;
    }
    // The new place last. They overlap, mostly: the pointer is drawn on both.
    for part in [p.pointer, now].into_iter().flatten() {
        let mut bgra = cut(&p.scaled, w, part);
        if let Some(at) = at {
            cursor.draw(at, part, &mut bgra);
        }
        let (px, py) = (x + part.x as i16, y + part.y as i16);
        let (pw, ph) = (part.width as u16, part.height as u16);
        let _ = v.conn.put_image(ImageFormat::Z_PIXMAP, v.window, v.gc, pw, ph, px, py, 0, v.depth, &bgra);
    }
    let _ = v.conn.flush();
    p.pointer = now;
}
