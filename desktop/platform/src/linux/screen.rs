//! Shares this screen (X11): a monitor (RandR) is copied through shared memory when Damage
//! says something was drawn (only the rows that were), on a connection of its own, with the pointer (XFixes) drawn in
//! unless the viewer draws it; scaled to NV12, encoded with what the
//! system has ([`crate::ff_encoder`]) or OpenH264 ([`crate::h264`]), then packaged for the viewers.
//! Encoding has a thread of its own, so the next picture is copied meanwhile.
//! Unchanged pictures aren't encoded again. Same interface as the Windows host.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Rectangle};
use x11rb::rust_connection::RustConnection;

use super::layout::Layout;
use super::monitors;
use crate::ff_encoder::SystemEncoder;
use crate::h264::SoftwareEncoder;
use crate::video::{Display, H264Packager, Nv12Picture, ScreenParams, fit};

pub fn supported() -> bool {
    true
}

/// The monitors.
pub fn displays() -> Vec<Display> {
    let Ok((conn, screen)) = RustConnection::connect(None) else { return Vec::new() };
    monitors::list(&conn, screen)
}

pub fn display(id: u32) -> Option<Display> {
    let all = displays();
    all.iter().find(|d| if id == 0 { d.main } else { d.id == id }).or(all.first()).cloned()
}

pub type FrameSink = Box<dyn FnMut(Vec<u8>, bool) -> bool + Send>;
/// Whether the link takes another frame now: if not, skipping it before it is encoded costs
/// nothing.
pub type ReadyCheck = Box<dyn Fn() -> bool + Send>;

/// With nothing reported as drawn, the screen is still looked at this often: some full-screen
/// programs draw past X.
const LOOK_ANYWAY: Duration = Duration::from_millis(250);
/// How often the screen saver is held off while someone watches.
const KEEP_AWAKE: Duration = Duration::from_secs(30);
/// The most when the processor encodes: beyond it, that is what can't keep up.
const SOFTWARE_KBPS: u32 = 20_000;

struct Shared {
    params: Mutex<ScreenParams>,
    bitrate_kbps: AtomicU32,
    keyframe: AtomicBool,
    stop: AtomicBool,
}

pub struct ScreenHost {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl ScreenHost {
    pub fn start(params: ScreenParams, sink: FrameSink, ready: ReadyCheck) -> ScreenHost {
        let shared = Arc::new(Shared {
            params: Mutex::new(params),
            bitrate_kbps: AtomicU32::new(params.bitrate_kbps.min(8_000)),
            keyframe: AtomicBool::new(true),
            stop: AtomicBool::new(false),
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("screen".into())
            .spawn(move || run(worker, sink, ready))
            .expect("screen thread");
        ScreenHost { shared, thread: Some(thread) }
    }

    pub fn update(&self, params: ScreenParams) {
        *self.shared.params.lock().unwrap() = params;
        self.shared.keyframe.store(true, Ordering::Release);
    }

    pub fn set_bitrate(&self, kbps: u32) {
        self.shared.bitrate_kbps.store(kbps, Ordering::Release);
    }

    pub fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Release);
    }
}

impl Drop for ScreenHost {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: Arc<Shared>, mut sink: FrameSink, ready: ReadyCheck) {
    let mut layout = Layout::default(); // put back when this ends
    while !shared.stop.load(Ordering::Acquire) {
        if let Err(err) = share(&shared, &mut sink, &ready, &mut layout) {
            tracing::warn!("screen sharing: {err}; retrying");
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    drop(layout);
    tracing::info!("screen sharing stopped");
}

/// Where the time goes, for the log at debug level.
#[derive(Default)]
struct Times {
    frames: u32,
    spent: [Duration; 3],
}

impl Times {
    fn add(&mut self, grab: Duration, convert: Duration, encode: Duration) {
        self.frames += 1;
        for (total, new) in self.spent.iter_mut().zip([grab, convert, encode]) {
            *total += new;
        }
        if self.frames == 120 {
            let [grab, convert, encode] = self.spent.map(|t| t / 120);
            tracing::debug!("a frame takes {grab:.1?} to copy, {convert:.1?} to convert, {encode:.1?} to encode");
            *self = Times::default();
        }
    }
}

enum Encoder {
    System(SystemEncoder),
    OpenH264(SoftwareEncoder),
}

impl Encoder {
    /// The system's best, else our own.
    fn new(width: u32, height: u32, fps: u32, kbps: u32) -> anyhow::Result<Encoder> {
        if let Some(mut encoder) = SystemEncoder::new(width, height, fps, kbps) {
            if encoder.software() {
                encoder.set_bitrate(kbps.min(SOFTWARE_KBPS));
            }
            return Ok(Encoder::System(encoder));
        }
        Ok(Encoder::OpenH264(SoftwareEncoder::new(width, height, fps, kbps.min(SOFTWARE_KBPS))?))
    }

    fn name(&self) -> &'static str {
        match self {
            Encoder::System(e) => e.name(),
            Encoder::OpenH264(_) => "OpenH264",
        }
    }

    fn set_bitrate(&mut self, kbps: u32) {
        match self {
            Encoder::System(e) if e.software() => e.set_bitrate(kbps.min(SOFTWARE_KBPS)),
            Encoder::System(e) => e.set_bitrate(kbps),
            Encoder::OpenH264(e) => e.set_bitrate(kbps.min(SOFTWARE_KBPS)),
        }
    }

    fn encode(&mut self, nv12: &[u8], keyframe: bool) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        match self {
            Encoder::System(e) => e.encode(nv12, keyframe),
            Encoder::OpenH264(e) => Ok(Some(e.encode(nv12, keyframe)?)),
        }
    }
}

/// What the encoder's thread gives back: a picture it is done with, and how long that took.
type Done = (Vec<u8>, Duration);

/// Encodes the pictures (NV12, whether a keyframe is asked for) that come, until no more do.
fn encode(
    shared: &Shared,
    sink: &mut FrameSink,
    mut encoder: Encoder,
    (width, height, fps): (u32, u32, u32),
    pictures: Receiver<(Vec<u8>, bool)>,
    done: Sender<Done>,
) -> anyhow::Result<()> {
    let mut packager = H264Packager::default();
    let mut kbps = 0;
    while let Ok((nv12, keyframe)) = pictures.recv() {
        let started = Instant::now();
        let wanted = shared.bitrate_kbps.load(Ordering::Acquire);
        if wanted != kbps {
            kbps = wanted;
            encoder.set_bitrate(kbps);
        }
        match encoder.encode(&nv12, keyframe) {
            Ok(Some((annex_b, key))) => {
                if let Some(payload) = packager.package(&annex_b, key)
                    && !sink(payload, key)
                {
                    shared.keyframe.store(true, Ordering::Release); // the viewer missed one
                }
            }
            Ok(None) => {}
            Err(err) => {
                // The graphics card gave up (suspended, out of memory): do without.
                tracing::warn!("{} stopped working: {err}; using OpenH264", encoder.name());
                encoder = Encoder::OpenH264(SoftwareEncoder::new(width, height, fps, kbps.min(SOFTWARE_KBPS))?);
                shared.keyframe.store(true, Ordering::Release);
            }
        }
        let _ = done.send((nv12, started.elapsed()));
    }
    Ok(())
}

/// Copies a monitor's picture out of the X server, through shared memory when it can.
struct Grabber<'a> {
    conn: &'a RustConnection,
    root: u32,
    shown: Display,
    shared: Option<SharedMemory>,
    copied: Vec<u8>,
}

struct SharedMemory {
    segment: u32,
    address: *mut u8,
    len: usize,
}

impl SharedMemory {
    fn new(conn: &RustConnection, len: usize) -> anyhow::Result<SharedMemory> {
        conn.shm_query_version()?.reply()?;
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            anyhow::ensure!(id >= 0, "no shared memory");
            let address = libc::shmat(id, std::ptr::null(), 0);
            let segment = conn.generate_id()?;
            // Fails for a server on another machine.
            let attached = conn.shm_attach(segment, id as u32, false).map_err(anyhow::Error::from).and_then(|c| Ok(c.check()?));
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()); // goes once both let go
            anyhow::ensure!(address as isize != -1, "no shared memory");
            let memory = SharedMemory { segment, address: address.cast(), len };
            attached?; // dropping detaches
            Ok(memory)
        }
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        unsafe { libc::shmdt(self.address.cast()) };
    }
}

impl<'a> Grabber<'a> {
    fn new(conn: &'a RustConnection, root: u32, shown: Display) -> Grabber<'a> {
        let len = (shown.width * shown.height * 4) as usize;
        let shared = SharedMemory::new(conn, len)
            .inspect_err(|err| tracing::info!("copying the screen without shared memory: {err}"))
            .ok();
        Grabber { conn, root, shown, shared, copied: Vec::new() }
    }

    /// The picture, with `rows` copied anew: 32 bits per pixel, BGRX on little-endian servers.
    fn grab(&mut self, rows: &[Range<usize>]) -> anyhow::Result<&mut [u8]> {
        let d = &self.shown;
        let stride = d.width as usize * 4;
        let len = stride * d.height as usize;
        for r in rows {
            let (x, y, w, h) = (d.left as i16, (d.top + r.start as i32) as i16, d.width as u16, r.len() as u16);
            if let Some(shm) = &self.shared {
                let at = (r.start * stride) as u32;
                let reply = self
                    .conn
                    .shm_get_image(self.root, x, y, w, h, !0, ImageFormat::Z_PIXMAP.into(), shm.segment, at)?
                    .reply()?;
                anyhow::ensure!(
                    reply.size as usize == r.len() * stride && shm.len == len,
                    "unexpected image format (depth {})",
                    reply.depth
                );
            } else {
                let image = self.conn.get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, !0)?.reply()?;
                anyhow::ensure!(image.data.len() == r.len() * stride, "unexpected image format (depth {})", image.depth);
                self.copied.resize(len, 0);
                self.copied[r.start * stride..r.end * stride].copy_from_slice(&image.data);
            }
        }
        Ok(match &self.shared {
            // The server only writes to it while answering.
            Some(shm) => unsafe { std::slice::from_raw_parts_mut(shm.address, len) },
            None => &mut self.copied,
        })
    }
}

/// Rows are copied in steps of this many.
const STEP: usize = 32;

/// The rows of `shown` that `drawn` (on the whole desktop) touches, as few runs: each costs
/// a round trip to the server.
fn rows_of(drawn: &[Rectangle], shown: &Display) -> Vec<Range<usize>> {
    let (left, right) = (shown.left, shown.left + shown.width as i32);
    let mut rows: Vec<Range<usize>> = drawn
        .iter()
        .filter(|r| (r.x as i32) < right && r.x as i32 + r.width as i32 > left)
        .filter_map(|r| {
            let top = (r.y as i32 - shown.top).clamp(0, shown.height as i32) as usize;
            let bottom = (r.y as i32 + r.height as i32 - shown.top).clamp(0, shown.height as i32) as usize;
            (top < bottom).then(|| top / STEP * STEP..bottom.next_multiple_of(STEP).min(shown.height as usize))
        })
        .collect();
    rows.sort_by_key(|r| r.start);
    let mut runs: Vec<Range<usize>> = Vec::new();
    for r in rows {
        match runs.last_mut() {
            Some(last) if r.start <= last.end + STEP => last.end = last.end.max(r.end),
            _ => runs.push(r),
        }
    }
    if runs.len() > 4 {
        runs = vec![runs[0].start..runs[runs.len() - 1].end];
    }
    runs
}

impl Drop for Grabber<'_> {
    fn drop(&mut self) {
        if let Some(shm) = &self.shared {
            let _ = self.conn.shm_detach(shm.segment);
            let _ = self.conn.flush();
        }
    }
}

fn share(shared: &Shared, sink: &mut FrameSink, ready: &ReadyCheck, layout: &mut Layout) -> anyhow::Result<()> {
    let params = *shared.params.lock().unwrap();
    let (conn, screen) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen].root;
    layout.ensure(&conn, screen, &params);
    let find = |conn: &RustConnection| {
        let all = monitors::list(conn, screen);
        all.iter()
            .find(|d| params.display != 0 && d.id == params.display)
            .or(all.iter().find(|d| d.main))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no display"))
    };
    let shown = find(&conn)?;
    let has_cursor = conn.xfixes_query_version(4, 0).ok().and_then(|c| c.reply().ok()).is_some();
    // Told when something is drawn, rather than comparing pictures all the time.
    let damage = (|| -> anyhow::Result<(u32, u32)> {
        conn.xfixes_query_version(4, 0)?.reply()?;
        conn.damage_query_version(1, 1)?.reply()?;
        let id = conn.generate_id()?;
        conn.damage_create(id, root, ReportLevel::NON_EMPTY)?.check()?;
        let parts = conn.generate_id()?;
        conn.xfixes_create_region(parts, &[])?.check()?;
        Ok((id, parts))
    })()
    .ok();
    conn.randr_select_input(root, randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE)?;

    let (src_w, src_h) = (shown.width, shown.height);
    let (width, height) = fit(src_w, src_h, params.max_width, params.max_height);
    let fps = params.fps.clamp(1, 60) as u32;
    let mut grabber = Grabber::new(&conn, root, shown.clone());
    let mut nv12 = Nv12Picture::new(src_w, src_h, width, height);
    // Where the pointer was drawn into the picture: copied anew to take it out again.
    let mut under_pointer: Option<Rectangle> = None;
    let interval = Duration::from_secs(1) / fps;
    let mut looked: Option<Instant> = None;
    let mut woken: Option<Instant> = None;
    let mut drawn = true;
    let mut pointer = None;
    let mut times = Times::default();
    let (pictures, to_encode) = channel();
    let (give_back, done) = channel::<Done>();
    let mut free = Some((Vec::new(), Duration::ZERO));
    let _ = give_back.send((Vec::new(), Duration::ZERO));
    let name = &shown.name;
    std::thread::scope(|scope| {
        let encoder = std::thread::Builder::new().name("encoder".into()).spawn_scoped(scope, move || {
            let kbps = shared.bitrate_kbps.load(Ordering::Acquire);
            let encoder = Encoder::new(width, height, fps, kbps)?;
            tracing::info!(
                "sharing {name} ({src_w}x{src_h}) as {width}x{height} @ {fps} fps, {kbps} kbit/s, {}",
                encoder.name()
            );
            encode(shared, sink, encoder, (width, height, fps), to_encode, give_back)
        })?;
        let mut copy = || -> anyhow::Result<()> {
            loop {
                let started = Instant::now();
                if shared.stop.load(Ordering::Acquire) || *shared.params.lock().unwrap() != params {
                    return Ok(());
                }
                while let Some(event) = conn.poll_for_event()? {
                    match event {
                        Event::DamageNotify(_) => drawn = true,
                        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) if find(&conn)? != shown => {
                            return Ok(()); // start over with the new size or place
                        }
                        _ => {}
                    }
                }
                // Someone is watching: the display stays on.
                if woken.is_none_or(|t| t.elapsed() >= KEEP_AWAKE) {
                    woken = Some(started);
                    let _ = super::presence::wake(&conn);
                }
                let mut cursor = None;
                if params.draw_cursor && has_cursor {
                    let p = conn.query_pointer(root)?.reply()?;
                    let image = conn.xfixes_get_cursor_image()?.reply()?;
                    let now = Some((p.root_x, p.root_y, image.cursor_serial));
                    drawn |= pointer != now;
                    pointer = now;
                    cursor = Some(image);
                }
                // All of it now and then, whatever Damage says.
                let whole = damage.is_none()
                    || shared.keyframe.load(Ordering::Acquire)
                    || looked.is_none_or(|t| t.elapsed() >= LOOK_ANYWAY);
                if (drawn || whole) && ready() {
                    // Before copying, so that a picture never waits long: two go around, one being
                    // encoded while the next is made.
                    if free.is_none() {
                        match done.recv() {
                            Ok(back) => free = Some(back),
                            Err(_) => return Ok(()),
                        }
                    }
                    let copying = Instant::now();
                    let mut touched = Vec::new();
                    if let Some((damage, parts)) = damage {
                        // Takes what was drawn so far; the next change is reported again.
                        conn.damage_subtract(damage, x11rb::NONE, parts)?;
                        touched = xfixes::fetch_region(&conn, parts)?.reply()?.rectangles;
                    }
                    drawn = false;
                    touched.extend(under_pointer.take());
                    under_pointer = cursor.as_ref().map(|c| Rectangle {
                        x: c.x - c.xhot as i16,
                        y: c.y - c.yhot as i16,
                        width: c.width,
                        height: c.height,
                    });
                    let mut rows = rows_of(&touched, &shown);
                    if whole {
                        looked = Some(started);
                        rows = vec![0..src_h as usize];
                    }
                    let picture = grabber.grab(&rows)?;
                    let grabbed = Instant::now();
                    if let Some(cursor) = &cursor {
                        draw_cursor(picture, src_w, src_h, &shown, cursor);
                    }
                    let keyframe = shared.keyframe.swap(false, Ordering::AcqRel);
                    rows.extend(rows_of(under_pointer.as_slice(), &shown));
                    if nv12.update(picture, &rows, keyframe) || keyframe {
                        let (mut buffer, encoding) = free.take().expect("just had one");
                        buffer.clear();
                        buffer.extend_from_slice(nv12.nv12());
                        times.add(grabbed - copying, grabbed.elapsed(), encoding);
                        if pictures.send((buffer, keyframe)).is_err() {
                            return Ok(()); // why is for the encoder to say
                        }
                    }
                }
                if let Some(rest) = interval.checked_sub(started.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
        };
        let copied = copy();
        drop(pictures); // ends the encoder
        let encoded = encoder.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the encoder crashed")));
        copied.and(encoded)
    })
}

/// Draws XFixes' pointer image (premultiplied ARGB) over the monitor's picture.
fn draw_cursor(
    picture: &mut [u8],
    width: u32,
    height: u32,
    shown: &Display,
    cursor: &x11rb::protocol::xfixes::GetCursorImageReply,
) {
    let left = cursor.x as i32 - cursor.xhot as i32 - shown.left;
    let top = cursor.y as i32 - cursor.yhot as i32 - shown.top;
    for cy in 0..cursor.height as i32 {
        let y = top + cy;
        if y < 0 || y >= height as i32 {
            continue;
        }
        for cx in 0..cursor.width as i32 {
            let x = left + cx;
            if x < 0 || x >= width as i32 {
                continue;
            }
            let argb = cursor.cursor_image[(cy * cursor.width as i32 + cx) as usize];
            let a = argb >> 24;
            if a == 0 {
                continue;
            }
            let i = ((y as u32 * width + x as u32) * 4) as usize;
            for (c, shift) in [0u32, 8, 16].into_iter().enumerate() {
                let src = (argb >> shift) & 0xFF; // premultiplied
                let dst = picture[i + c] as u32;
                picture[i + c] = (src + dst * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_the_rows_that_were_drawn() {
        let shown = Display { id: 1, name: String::new(), left: 1920, top: 56, width: 1280, height: 1000, main: false };
        let rect = |x, y, width, height| Rectangle { x, y, width, height };
        assert_eq!(rows_of(&[], &shown), []);
        assert_eq!(rows_of(&[rect(0, 100, 1920, 500)], &shown), [], "another monitor");
        assert_eq!(rows_of(&[rect(1900, 0, 50, 57)], &shown), [0..32]);
        assert_eq!(rows_of(&[rect(2000, 1050, 9, 900), rect(2000, 60, 9, 9)], &shown), [0..32, 992..1000]);
        assert_eq!(rows_of(&[rect(2000, 56, 9, 40), rect(2000, 150, 9, 9)], &shown), [0..128]);
        let many: Vec<_> = (0..6).map(|i| rect(2000, 56 + i * 160, 9, 9)).collect();
        assert_eq!(rows_of(&many, &shown), [0..832]);
    }
}
