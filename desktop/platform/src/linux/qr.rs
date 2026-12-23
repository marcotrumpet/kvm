//! The code an iPhone or iPad scans to pair: a small window of its own, drawn like the
//! [`super::indicator`] panel.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use qrcodegen::{QrCode, QrCodeEcc};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, PropMode, WindowClass,
};
use x11rb::properties::WmSizeHints;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::indicator::{Canvas, font, scale, width};
use super::monitors;

const WHITE: [u8; 3] = [255, 255, 255];
const BLACK: [u8; 3] = [0, 0, 0];
const GRAY: [u8; 3] = [90, 90, 95];
/// Modules of white around the code, which scanners need.
const QUIET: i32 = 4;

/// Counts [`show`] and [`close`]: a window is closed once this isn't its number any more.
static CURRENT: AtomicU32 = AtomicU32::new(0);

/// Shows `data` as a QR code with `heading` above and `lines` below it, in place of the one
/// shown before. Closed by its user (window button, Escape) or with [`close`].
pub fn show(data: &str, heading: &str, lines: &[&str]) {
    let number = CURRENT.fetch_add(1, Ordering::AcqRel) + 1;
    let (data, heading) = (data.to_string(), heading.to_string());
    let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    std::thread::spawn(move || {
        if let Err(err) = run(number, &data, &heading, &lines) {
            tracing::warn!("can't show the pairing code: {err:#}");
            super::dialog::tell("KVM", "The code can't be shown. Use Copy This Computer's ID instead.");
        }
    });
}

pub fn close() {
    CURRENT.fetch_add(1, Ordering::AcqRel);
}

fn run(number: u32, data: &str, heading: &str, lines: &[String]) -> Result<()> {
    let (conn, screen) = RustConnection::connect(None)?;
    let canvas = draw(data, heading, lines, scale(&conn))?;
    let (w, h) = (canvas.w as u16, canvas.h as u16);

    let root = &conn.setup().roots[screen];
    let all = monitors::list(&conn, screen);
    let d = all.iter().find(|d| d.main).or(all.first()).context("no monitor")?;
    let x = (d.left + (d.width as i32 - w as i32) / 2) as i16;
    let y = (d.top + ((d.height as i32 - h as i32) / 2).max(0)) as i16;
    let window = conn.generate_id()?;
    let options = CreateWindowAux::new().event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS);
    conn.create_window(root.root_depth, window, root.root, x, y, w, h, 0, WindowClass::INPUT_OUTPUT, 0, &options)?;
    let atom = |name: &str| -> Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"KVM pairing code")?;
    conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, b"kvm\0KVM\0")?;
    let delete = atom("WM_DELETE_WINDOW")?;
    conn.change_property32(PropMode::REPLACE, window, atom("WM_PROTOCOLS")?, AtomEnum::ATOM, &[delete])?;
    let kind = atom("_NET_WM_WINDOW_TYPE_DIALOG")?;
    conn.change_property32(PropMode::REPLACE, window, atom("_NET_WM_WINDOW_TYPE")?, AtomEnum::ATOM, &[kind])?;
    let above = atom("_NET_WM_STATE_ABOVE")?;
    conn.change_property32(PropMode::REPLACE, window, atom("_NET_WM_STATE")?, AtomEnum::ATOM, &[above])?;
    let size = (w as i32, h as i32);
    WmSizeHints { min_size: Some(size), max_size: Some(size), ..Default::default() }.set_normal_hints(&conn, window)?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, window, &CreateGCAux::new())?;
    conn.map_window(window)?;
    conn.flush()?;

    while CURRENT.load(Ordering::Acquire) == number {
        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::Expose(_) => {
                    // In strips: a request has a maximum size.
                    const ROWS: usize = 32;
                    for (i, strip) in canvas.data.chunks(canvas.w * 4 * ROWS).enumerate() {
                        let rows = (strip.len() / (canvas.w * 4)) as u16;
                        let top = (i * ROWS) as i16;
                        conn.put_image(ImageFormat::Z_PIXMAP, window, gc, w, rows, 0, top, 0, root.root_depth, strip)?;
                    }
                    conn.flush()?;
                }
                Event::KeyPress(e) if e.detail == 9 => return Ok(()), // Escape
                Event::ClientMessage(e) if e.data.as_data32()[0] == delete => return Ok(()),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn draw(data: &str, heading: &str, lines: &[String], scale: f32) -> Result<Canvas> {
    let code = QrCode::encode_text(data, QrCodeEcc::Medium).ok().context("too long for a code")?;
    let font = font()?;
    let s = |v: f32| (v * scale).round();
    let module = s(6.0) as i32;
    let side = (code.size() + 2 * QUIET) * module;
    let (big, small) = (17.0 * scale, 13.0 * scale);
    let widest = lines.iter().map(|l| width(&font, l, small)).fold(width(&font, heading, big), f32::max);
    let w = side.max((widest + s(40.0)).ceil() as i32);
    let head = s(48.0) as i32;
    let row = s(20.0);
    let h = head + side + (row * lines.len() as f32 + s(12.0)) as i32;
    let mut canvas = Canvas { w: w as usize, h: h as usize, data: vec![255; (w * h * 4) as usize] };
    canvas.rect(0, 0, w, h, WHITE);
    let middle = |text: &str, px: f32| (w as f32 - width(&font, text, px)) / 2.0;
    canvas.text(&font, heading, big, middle(heading, big), s(36.0), BLACK);
    let left = (w - code.size() * module) / 2;
    for y in 0..code.size() {
        for x in 0..code.size() {
            if code.get_module(x, y) {
                let (l, t) = (left + x * module, head + (QUIET + y) * module);
                canvas.rect(l, t, l + module, t + module, BLACK);
            }
        }
    }
    for (i, line) in lines.iter().enumerate() {
        canvas.text(&font, line, small, middle(line, small), (head + side) as f32 + row * (i as f32 + 0.6), GRAY);
    }
    Ok(canvas)
}
