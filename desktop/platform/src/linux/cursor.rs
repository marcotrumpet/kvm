//! The pointer for a viewer that draws it itself (see the Mac's CursorSource): where it is on
//! the display shown, whenever it moves and a few times a second in case one was lost, and
//! what it looks like (XFixes), when that changes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::monitors;
use crate::cursor::{CursorChange, CursorSink, CursorLook};
use crate::video::Display;

const INTERVAL: Duration = Duration::from_micros(1_000_000 / 120);
/// The image is asked for every few polls: it changes rarely and is bigger.
const IMAGE_EVERY: u32 = 4;
/// The monitors, less often still.
const DISPLAYS_EVERY: u32 = 60;
/// Send the position again after this long without a change.
const REFRESH: Duration = Duration::from_millis(250);

/// Following the pointer while alive.
pub struct CursorSource {
    stop: Arc<AtomicBool>,
}

impl CursorSource {
    /// `display` as the viewer named it (0: main).
    pub fn start(display: u32, sink: CursorSink) -> Option<CursorSource> {
        let (conn, screen) = RustConnection::connect(None).ok()?;
        conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new()
            .name("cursor".into())
            .spawn(move || {
                if let Err(err) = follow(&conn, screen, display, sink, &stopped) {
                    tracing::warn!("following the pointer: {err}");
                }
            })
            .ok()?;
        Some(CursorSource { stop })
    }
}

impl Drop for CursorSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn follow(conn: &RustConnection, screen: usize, id: u32, mut sink: CursorSink, stop: &AtomicBool) -> anyhow::Result<()> {
    let root = conn.setup().roots[screen].root;
    let find = || -> Option<Display> {
        let all = monitors::list(conn, screen);
        all.iter().find(|d| id != 0 && d.id == id).or(all.iter().find(|d| d.main)).or(all.first()).cloned()
    };
    let mut shown = find().ok_or_else(|| anyhow::anyhow!("no display"))?;
    // The X cursor sent (its serial) and the size of the display it was sent for.
    let mut look: Option<(u32, u32, u32)> = None;
    let mut shape = 0u32;
    let mut sent: Option<(CursorChange, Instant)> = None;
    let mut polls = 0u32;
    let mut next = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if polls % DISPLAYS_EVERY == 0 {
            shown = find().unwrap_or(shown);
        }
        if polls % IMAGE_EVERY == 0
            && let Ok(image) = conn.xfixes_get_cursor_image()?.reply()
        {
            let now = (image.cursor_serial, shown.width, shown.height);
            if look != Some(now)
                && let Some(picture) = png(&image)
            {
                shape = shape.wrapping_add(1).max(1);
                look = Some(now);
                sink(CursorChange::Look(CursorLook {
                    shape,
                    hot_x: image.xhot,
                    hot_y: image.yhot,
                    width: image.width,
                    height: image.height,
                    display_width: shown.width as u16,
                    display_height: shown.height as u16,
                    png: picture,
                }));
                sent = None; // the position names the new shape
            }
        }
        polls = polls.wrapping_add(1);
        let p = conn.query_pointer(root)?.reply()?;
        let (px, py) = (p.root_x as i32 - shown.left, p.root_y as i32 - shown.top);
        let visible = px >= 0 && py >= 0 && px < shown.width as i32 && py < shown.height as i32;
        let fraction = |v: i32, size: u32| ((v as f64 / size.max(1) as f64).clamp(0.0, 1.0) * 65535.0).round() as u16;
        let change = CursorChange::Position { x: fraction(px, shown.width), y: fraction(py, shown.height), visible, shape };
        if !matches!(&sent, Some((last, at)) if *last == change && at.elapsed() < REFRESH) && sink(change.clone()) {
            sent = Some((change, Instant::now()));
        }
        next += INTERVAL;
        match next.checked_duration_since(Instant::now()) {
            Some(wait) => std::thread::sleep(wait),
            None => next = Instant::now(),
        }
    }
    Ok(())
}

/// XFixes' premultiplied ARGB as a PNG.
fn png(image: &GetCursorImageReply) -> Option<Vec<u8>> {
    let mut rgba = Vec::with_capacity(image.cursor_image.len() * 4);
    for argb in &image.cursor_image {
        let a = argb >> 24;
        let c = |shift: u32| if a == 0 { 0 } else { (((argb >> shift) & 0xFF) * 255 / a).min(255) as u8 };
        rgba.extend_from_slice(&[c(16), c(8), c(0), a as u8]);
    }
    crate::cursor::encode_png(&rgba, image.width as u32, image.height as u32)
}
