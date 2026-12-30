//! While someone else uses this computer: a small panel at the top right saying who, with a
//! button to take it back (the Mac's ControlIndicator). Drawn here, above everything, with
//! the desktop's own font; a thread of its own while anything is shown.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fontdue::{Font, FontSettings};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, PropMode,
    StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::monitors;

/// One line of the panel's text, and the id its button is reported with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: String,
    pub text: String,
}

pub type OnTakeBack = Arc<dyn Fn(&str) + Send + Sync>;

const BUTTON: &str = "Take Back";
const BACKGROUND: [u8; 3] = [38, 38, 42];
const BORDER: [u8; 3] = [92, 92, 98];
const FACE: [u8; 3] = [88, 88, 94];
const TEXT: [u8; 3] = [240, 240, 240];
const ACCENT: [u8; 3] = [255, 159, 10];

/// Shows a panel for each notice, and none for an empty list. `on_take_back` gets the id of
/// one whose button is clicked.
pub fn show(notices: Vec<Notice>, on_take_back: OnTakeBack) {
    type Update = (Vec<Notice>, OnTakeBack);
    static PANELS: Mutex<Option<Sender<Update>>> = Mutex::new(None);
    let mut panels = PANELS.lock().unwrap();
    if panels.is_none() {
        if notices.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        *panels = Some(tx);
        let _ = std::thread::Builder::new().name("indicator".into()).spawn(move || {
            while let Ok((notices, act)) = rx.recv() {
                if let Err(err) = run(notices, act, &rx) {
                    tracing::warn!("can't show who is using this computer: {err:#}");
                }
            }
        });
    }
    if let Some(tx) = panels.as_ref() {
        let _ = tx.send((notices, on_take_back));
    }
}

struct Panel {
    notice: Notice,
    window: Window,
    size: (u16, u16),
    /// Left, top, right, bottom.
    button: (i16, i16, i16, i16),
    pixels: Vec<u8>,
}

/// Until there is nothing to show.
fn run(mut notices: Vec<Notice>, mut act: OnTakeBack, updates: &Receiver<(Vec<Notice>, OnTakeBack)>) -> Result<()> {
    if notices.is_empty() {
        return Ok(());
    }
    let (conn, screen) = RustConnection::connect(None)?;
    let scale = scale(&conn);
    let font = font()?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, conn.setup().roots[screen].root, &CreateGCAux::new())?;
    let mut panels: Vec<Panel> = Vec::new();
    let mut raised = Instant::now();
    loop {
        if !panels.iter().map(|p| &p.notice).eq(notices.iter()) {
            for panel in panels.drain(..) {
                conn.destroy_window(panel.window)?;
            }
            for (slot, notice) in notices.iter().enumerate() {
                panels.push(open(&conn, screen, &font, scale, slot, notice.clone())?);
            }
            conn.flush()?;
        }
        if panels.is_empty() {
            return Ok(());
        }
        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::Expose(e) => {
                    if let Some(p) = panels.iter().find(|p| p.window == e.window) {
                        let depth = conn.setup().roots[screen].root_depth;
                        let (w, h) = p.size;
                        conn.put_image(ImageFormat::Z_PIXMAP, p.window, gc, w, h, 0, 0, 0, depth, &p.pixels)?;
                        conn.flush()?;
                    }
                }
                Event::ButtonRelease(e) => {
                    let hit = |p: &&Panel| {
                        let (l, t, r, b) = p.button;
                        p.window == e.event && (l..r).contains(&e.event_x) && (t..b).contains(&e.event_y)
                    };
                    if let Some(panel) = panels.iter().find(hit) {
                        act(&panel.notice.id);
                    }
                }
                _ => {}
            }
        }
        // Full-screen windows opened since may be on top.
        if raised.elapsed() > Duration::from_secs(2) {
            raised = Instant::now();
            for p in &panels {
                conn.configure_window(p.window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
            }
            conn.flush()?;
        }
        if let Ok(update) = updates.recv_timeout(Duration::from_millis(50)) {
            (notices, act) = update;
        }
    }
}

/// How much larger than usual the desktop draws things.
pub(super) fn scale(conn: &RustConnection) -> f32 {
    x11rb::resource_manager::new_from_default(conn)
        .ok()
        .and_then(|db| db.get_value::<f32>("Xft.dpi", "").ok().flatten())
        .map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0))
}

/// The desktop's sans-serif font (fontconfig finds it).
pub(super) fn font() -> Result<Font> {
    let (bytes, collection_index) = font_file("sans-serif:medium")?;
    Font::from_bytes(bytes, FontSettings { collection_index, ..Default::default() }).map_err(|err| anyhow::anyhow!("{err}"))
}

/// The font fontconfig picks for `pattern`, and which one in its file.
pub(super) fn font_file(pattern: &str) -> Result<(Vec<u8>, u32)> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}", pattern])
        .output()
        .context("fc-match")?;
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    let (file, index) = out.split_once('\n').context("no font found")?;
    // The upper half of the index picks a variable font's instance.
    let collection_index = index.trim().parse::<u32>().unwrap_or(0) & 0xFFFF;
    Ok((std::fs::read(file).with_context(|| file.to_string())?, collection_index))
}

pub(super) fn width(font: &Font, text: &str, px: f32) -> f32 {
    text.chars().map(|c| font.metrics(c, px).advance_width).sum()
}

/// BGRX pixels.
pub(super) struct Canvas {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

impl Canvas {
    fn blend(&mut self, x: i32, y: i32, color: [u8; 3], alpha: u8) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let at = (y as usize * self.w + x as usize) * 4;
        for (i, c) in [color[2], color[1], color[0]].into_iter().enumerate() {
            let under = self.data[at + i] as u32;
            self.data[at + i] = ((c as u32 * alpha as u32 + under * (255 - alpha as u32)) / 255) as u8;
        }
    }

    pub fn rect(&mut self, l: i32, t: i32, r: i32, b: i32, color: [u8; 3]) {
        for y in t..b {
            for x in l..r {
                self.blend(x, y, color, 255);
            }
        }
    }

    fn dot(&mut self, cx: f32, cy: f32, radius: f32, color: [u8; 3]) {
        for y in (cy - radius) as i32 - 1..=(cy + radius) as i32 + 1 {
            for x in (cx - radius) as i32 - 1..=(cx + radius) as i32 + 1 {
                let away = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                self.blend(x, y, color, ((radius + 0.5 - away).clamp(0.0, 1.0) * 255.0) as u8);
            }
        }
    }

    pub fn text(&mut self, font: &Font, text: &str, px: f32, x: f32, baseline: f32, color: [u8; 3]) {
        let mut pen = x;
        for c in text.chars() {
            let (m, coverage) = font.rasterize(c, px);
            let (left, top) = ((pen + m.xmin as f32).round() as i32, baseline.round() as i32 - m.ymin - m.height as i32);
            for (i, alpha) in coverage.iter().enumerate() {
                self.blend(left + (i % m.width) as i32, top + (i / m.width) as i32, color, *alpha);
            }
            pen += m.advance_width;
        }
    }
}

fn open(conn: &RustConnection, screen: usize, font: &Font, scale: f32, slot: usize, notice: Notice) -> Result<Panel> {
    let px = 13.0 * scale;
    let s = |v: f32| (v * scale).round();
    // [pad] dot [gap] text [gap] [button] [pad]
    let text_x = s(12.0) + s(10.0) + s(8.0);
    let button_x = text_x + width(font, &notice.text, px).ceil() + s(12.0);
    let button_w = width(font, BUTTON, px).ceil() + s(20.0);
    let (w, h) = ((button_x + button_w + s(8.0)) as usize, s(38.0) as usize);
    let button = (button_x as i32, s(7.0) as i32, (button_x + button_w) as i32, h as i32 - s(7.0) as i32);
    let mut canvas = Canvas { w, h, data: vec![0; w * h * 4] };
    canvas.rect(0, 0, w as i32, h as i32, BORDER);
    let line = s(1.0) as i32;
    canvas.rect(line, line, w as i32 - line, h as i32 - line, BACKGROUND);
    canvas.dot(s(12.0) + s(5.0), h as f32 / 2.0, s(5.0), ACCENT);
    canvas.rect(button.0, button.1, button.2, button.3, FACE);
    let baseline = h as f32 / 2.0 + px * 0.35;
    canvas.text(font, &notice.text, px, text_x, baseline, TEXT);
    canvas.text(font, BUTTON, px, button_x + s(10.0), baseline, TEXT);

    let root = &conn.setup().roots[screen];
    let (x, y) = corner(conn, screen, w as i32, s(12.0) as i32 + slot as i32 * s(48.0) as i32, s(12.0) as i32);
    let window = conn.generate_id()?;
    let options = CreateWindowAux::new()
        .override_redirect(1) // not the window manager's to place, focus or list
        .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE);
    let (w16, h16) = (w as u16, h as u16);
    conn.create_window(root.root_depth, window, root.root, x, y, w16, h16, 0, WindowClass::INPUT_OUTPUT, 0, &options)?;
    conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"KVM indicator")?;
    let atom = |name: &str| -> Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let kind = atom("_NET_WM_WINDOW_TYPE_NOTIFICATION")?;
    conn.change_property32(PropMode::REPLACE, window, atom("_NET_WM_WINDOW_TYPE")?, AtomEnum::ATOM, &[kind])?;
    conn.map_window(window)?;
    let button = (button.0 as i16, button.1 as i16, button.2 as i16, button.3 as i16);
    Ok(Panel { notice, window, size: (w16, h16), button, pixels: canvas.data })
}

/// The top right of the main monitor, below a panel along the top.
fn corner(conn: &RustConnection, screen: usize, width: i32, down: i32, side: i32) -> (i16, i16) {
    let all = monitors::list(conn, screen);
    let Some(d) = all.iter().find(|d| d.main).or(all.first()) else { return (0, 0) };
    let work_top = (|| {
        let atom = conn.intern_atom(true, b"_NET_WORKAREA").ok()?.reply().ok()?.atom;
        let area = conn.get_property(false, conn.setup().roots[screen].root, atom, AtomEnum::CARDINAL, 0, 4).ok()?.reply().ok()?;
        Some(area.value32()?.nth(1)? as i32)
    })()
    .unwrap_or(0);
    // Only believable as a panel's height.
    let top = if work_top > d.top && work_top < d.top + 200 { work_top } else { d.top };
    ((d.left + d.width as i32 - width - side) as i16, (top + down) as i16)
}
