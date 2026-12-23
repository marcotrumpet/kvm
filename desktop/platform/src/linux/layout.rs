//! Re-laying out the desktop for a viewer, like the Mac's virtual display, through RandR:
//! - fitted (its shape, or bigger and smaller text): the main monitor draws a desktop of
//!   another size, scaled onto the panel by the graphics card (a CRTC transform, what
//!   `xrandr --scale-from` does), or in a mode of that size where there are no transforms
//!   (virtual machines);
//! - extended: a monitor without a screen, on an output nothing is plugged into, if the
//!   driver lets one be switched on.
//!
//! How things were is also written to a file first, so a crash can be undone at the next
//! start ([`restore_leftover`]).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _, ModeFlag, ModeInfo, Rotation, SetConfig};
use x11rb::protocol::render::Transform;
use x11rb::protocol::xproto::{AtomEnum, ConfigureWindowAux, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::monitors;
use crate::video::{ScreenParams, fitted_size};

const ONE: i32 = 1 << 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    Fit(u32, u32),
    Extend(u32, u32),
}

/// The desktop as a viewer wants it, while alive.
#[derive(Default)]
pub struct Layout {
    applied: Option<(Want, Saved)>,
    /// This was refused: not tried again for the same request.
    refused: Option<Want>,
}

#[derive(Debug, Clone, PartialEq)]
struct Crtc {
    id: u32,
    x: i16,
    y: i16,
    mode: u32,
    rotation: u16,
    outputs: Vec<u32>,
    /// Row by row, then the filter's name.
    transform: [i32; 9],
    filter: String,
}

/// Everything to put back.
#[derive(Debug, Clone, Default, PartialEq)]
struct Saved {
    /// Pixels and millimeters.
    screen: (u16, u16, u32, u32),
    crtcs: Vec<Crtc>,
    /// A mode we made, and the output it was added to.
    made: Option<(u32, u32)>,
}

impl Layout {
    /// Makes the desktop what `params` asks for (or puts it back). The viewer is shown
    /// whatever comes out, so failures are only logged.
    pub fn ensure(&mut self, conn: &RustConnection, screen: usize, params: &ScreenParams) {
        let want = self.wanted(conn, screen, params);
        if want == self.applied.as_ref().map(|a| a.0) || (want.is_some() && want == self.refused) {
            return;
        }
        self.restore(conn, screen);
        self.refused = None;
        let Some(want) = want else { return };
        match apply(conn, screen, want) {
            Ok(saved) => {
                tracing::info!("desktop laid out for the viewer: {want:?}");
                self.applied = Some((want, saved));
            }
            Err(err) => {
                tracing::warn!("can't lay out the desktop for the viewer ({want:?}): {err:#}");
                self.refused = Some(want);
                if let Want::Extend(w, h) = want {
                    // No spare output: the main monitor in the viewer's shape instead.
                    let instead = Want::Fit(w, h);
                    if let Ok(saved) = apply(conn, screen, instead) {
                        tracing::info!("no extra screen here: fitted the main one instead");
                        self.applied = Some((want, saved));
                    }
                }
            }
        }
    }

    fn wanted(&self, conn: &RustConnection, screen: usize, p: &ScreenParams) -> Option<Want> {
        if p.fit_host != 3 && (p.display != 0 || (p.fit_host == 0 && p.text_size == 0)) {
            return None;
        }
        // The size the main monitor has by itself.
        let native = match &self.applied {
            Some((_, saved)) => native_size(conn, screen, &saved.crtcs),
            None => monitors::list(conn, screen).iter().find(|d| d.main).map(|d| (d.width, d.height)),
        }?;
        let (w, h) = fitted_size(native, p.fit_host, p.max_width, p.max_height, p.text_size);
        Some(if p.fit_host == 3 { Want::Extend(w, h) } else { Want::Fit(w, h) })
    }

    pub fn restore(&mut self, conn: &RustConnection, screen: usize) {
        if let Some((_, saved)) = self.applied.take() {
            put_back(conn, screen, &saved);
        }
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        if self.applied.is_some()
            && let Ok((conn, screen)) = RustConnection::connect(None)
        {
            self.restore(&conn, screen);
        }
    }
}

/// Undoes a layout left behind by a KVM that didn't get to.
pub fn restore_leftover() {
    let Some(saved) = std::fs::read_to_string(file()).ok().and_then(|text| Saved::parse(&text)) else { return };
    if let Ok((conn, screen)) = RustConnection::connect(None) {
        tracing::info!("putting back the displays as they were before KVM stopped");
        put_back(&conn, screen, &saved);
    }
}

/// Gone with the session, like the ids in it.
fn file() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let display = std::env::var("DISPLAY").unwrap_or_default().replace(['/', ':'], "_");
    dir.join(format!("kvm-displays{display}"))
}

/// The monitor to fit: the primary one's CRTC, else the first at the top left.
fn main_crtc(conn: &RustConnection, screen: usize, crtcs: &[Crtc]) -> Option<usize> {
    let root = conn.setup().roots[screen].root;
    let primary = conn.randr_get_output_primary(root).ok()?.reply().ok()?.output;
    crtcs
        .iter()
        .position(|c| primary != 0 && c.outputs.contains(&primary))
        .or_else(|| (0..crtcs.len()).min_by_key(|&i| (crtcs[i].x, crtcs[i].y)))
}

fn mode_size(conn: &RustConnection, screen: usize, c: &Crtc) -> Option<(u32, u32)> {
    let root = conn.setup().roots[screen].root;
    let modes = conn.randr_get_screen_resources_current(root).ok()?.reply().ok()?.modes;
    let m = modes.iter().find(|m| m.id == c.mode)?;
    let turned = c.rotation & u16::from(Rotation::ROTATE90 | Rotation::ROTATE270) != 0;
    let (w, h) = (m.width as u32, m.height as u32);
    Some(if turned { (h, w) } else { (w, h) })
}

/// The main monitor's size on the desktop, from how it was saved.
fn native_size(conn: &RustConnection, screen: usize, crtcs: &[Crtc]) -> Option<(u32, u32)> {
    let c = &crtcs[main_crtc(conn, screen, crtcs)?];
    let (w, h) = mode_size(conn, screen, c)?;
    let scaled = |v: u32, by: i32| (v as f64 * by as f64 / ONE as f64).round() as u32;
    Some((scaled(w, c.transform[0]), scaled(h, c.transform[4])))
}

fn save(conn: &RustConnection, screen: usize) -> Result<Saved> {
    let root = conn.setup().roots[screen].root;
    let resources = conn.randr_get_screen_resources_current(root)?.reply()?;
    let mut crtcs = Vec::new();
    for &id in &resources.crtcs {
        let info = conn.randr_get_crtc_info(id, resources.config_timestamp)?.reply()?;
        if info.mode == 0 || info.outputs.is_empty() {
            continue;
        }
        let t = conn.randr_get_crtc_transform(id)?.reply()?;
        let m = t.current_transform;
        crtcs.push(Crtc {
            id,
            x: info.x,
            y: info.y,
            mode: info.mode,
            rotation: info.rotation.into(),
            outputs: info.outputs,
            transform: [
                m.matrix11, m.matrix12, m.matrix13, m.matrix21, m.matrix22, m.matrix23, m.matrix31, m.matrix32, m.matrix33,
            ],
            filter: String::from_utf8_lossy(&t.current_filter_name).into_owned(),
        });
    }
    ensure!(!crtcs.is_empty(), "no monitor is on");
    let size = conn.get_geometry(root)?.reply()?;
    let s = &conn.setup().roots[screen];
    // Millimeters by the resolution at connection, so programs' idea of the DPI stays.
    let mm = |px: u16, full: u16, mm: u16| (px as u32 * mm as u32 / full.max(1) as u32).max(1);
    Ok(Saved {
        screen: (
            size.width,
            size.height,
            mm(size.width, s.width_in_pixels, s.width_in_millimeters),
            mm(size.height, s.height_in_pixels, s.height_in_millimeters),
        ),
        crtcs,
        made: None,
    })
}

fn set_crtc(conn: &RustConnection, c: &Crtc) -> Result<()> {
    let status = conn
        .randr_set_crtc_config(c.id, 0u32, 0u32, c.x, c.y, c.mode, Rotation::from(c.rotation), &c.outputs)?
        .reply()?
        .status;
    ensure!(status == SetConfig::SUCCESS, "the driver refused it ({status:?})");
    Ok(())
}

fn set_transform(conn: &RustConnection, c: &Crtc) -> Result<()> {
    let [a, b, d, e, f, g, h, i, j] = c.transform;
    let t = Transform {
        matrix11: a, matrix12: b, matrix13: d, matrix21: e, matrix22: f, matrix23: g, matrix31: h, matrix32: i, matrix33: j,
    };
    conn.randr_set_crtc_transform(c.id, t, c.filter.as_bytes(), &[])?.check()?;
    Ok(())
}

fn screen_size(conn: &RustConnection, screen: usize, saved: &Saved, width: u16, height: u16) -> Result<()> {
    let root = conn.setup().roots[screen].root;
    let (w, h, mm_w, mm_h) = saved.screen;
    let mm = |px: u16, full: u16, mm: u32| (px as u32 * mm / full.max(1) as u32).max(1);
    conn.randr_set_screen_size(root, width, height, mm(width, w, mm_w), mm(height, h, mm_h))?.check()?;
    Ok(())
}

fn apply(conn: &RustConnection, screen: usize, want: Want) -> Result<Saved> {
    let mut saved = save(conn, screen)?;
    std::fs::write(file(), saved.text()).context("noting how the displays were")?;
    let docks = HiddenDocks::find(conn, screen);
    conn.grab_server()?;
    let result = match want {
        Want::Fit(w, h) => fit(conn, screen, &mut saved, w, h),
        Want::Extend(w, h) => extend(conn, screen, &mut saved, w, h),
    };
    let _ = conn.ungrab_server();
    let _ = conn.flush();
    if let Err(err) = result {
        put_back(conn, screen, &saved);
        return Err(err);
    }
    docks.keep_hidden(conn, screen);
    Ok(saved)
}

fn fit(conn: &RustConnection, screen: usize, saved: &mut Saved, w: u32, h: u32) -> Result<()> {
    let main = main_crtc(conn, screen, &saved.crtcs).context("no main monitor")?;
    let old = native_size(conn, screen, &saved.crtcs).context("no main monitor")?;
    let (mode_w, mode_h) = mode_size(conn, screen, &saved.crtcs[main]).context("no main monitor")?;
    let mut new = saved.crtcs.clone();
    // Monitors past the main one keep touching it.
    let (left, top) = (new[main].x as i32, new[main].y as i32);
    let (dx, dy) = (w as i32 - old.0 as i32, h as i32 - old.1 as i32);
    for (i, c) in new.iter_mut().enumerate() {
        if i != main && c.x as i32 >= left + old.0 as i32 {
            c.x = (c.x as i32 + dx) as i16;
        } else if i != main && c.y as i32 >= top + old.1 as i32 {
            c.y = (c.y as i32 + dy) as i16;
        }
    }
    let c = &mut new[main];
    c.transform = [scale(w, mode_w), 0, 0, 0, scale(h, mode_h), 0, 0, 0, ONE];
    c.filter = "bilinear".into();

    // Room for the old and the new layout while going from one to the other.
    let mut bounds = (left + w as i32, top + h as i32);
    for (i, c) in new.iter().enumerate().filter(|(i, _)| *i != main) {
        let (cw, ch) = mode_size(conn, screen, c).unwrap_or((0, 0));
        let t = saved.crtcs[i].transform;
        let scaled = |v: u32, by: i32| (v as f64 * by as f64 / ONE as f64).ceil() as i32;
        bounds = (bounds.0.max(c.x as i32 + scaled(cw, t[0])), bounds.1.max(c.y as i32 + scaled(ch, t[4])));
    }
    ensure!(bounds.0 <= i16::MAX as i32 && bounds.1 <= i16::MAX as i32, "the desktop would be too big");
    let bounds = (bounds.0 as u16, bounds.1 as u16);
    let room = room(conn, screen, &saved.crtcs, (bounds.0.max(saved.screen.0), bounds.1.max(saved.screen.1)));
    screen_size(conn, screen, saved, room.0, room.1)?;
    if let Err(err) = set_transform(conn, &new[main]) {
        tracing::info!("no display scaling here ({err}): trying a mode of that size");
        let output = new[main].outputs[0];
        let mode = make_mode(conn, screen, saved, output, w, h)?;
        new[main] = Crtc { mode, ..saved.crtcs[main].clone() };
        ensure!(new[main].rotation == u16::from(Rotation::ROTATE0), "the monitor is turned");
    }
    set_all(conn, screen, saved, &new, bounds.0, bounds.1)
}

/// At least `size`, and enough for the whole modes of the monitors that are on: X refuses a
/// smaller desktop even when they are scaled down to fit one (as the desktop's own settings
/// may have them).
fn room(conn: &RustConnection, screen: usize, on: &[Crtc], size: (u16, u16)) -> (u16, u16) {
    let past = |at: i16, len: u32| (at as i64 + len as i64).clamp(0, i16::MAX as i64) as u16;
    on.iter().fold(size, |(w, h), c| {
        let (mode_w, mode_h) = mode_size(conn, screen, c).unwrap_or((0, 0));
        (w.max(past(c.x, mode_w)), h.max(past(c.y, mode_h)))
    })
}

/// Sets the monitors, then the desktop to `width` x `height` around them. The desktop now
/// has room for both arrangements.
fn set_all(conn: &RustConnection, screen: usize, saved: &Saved, new: &[Crtc], width: u16, height: u16) -> Result<()> {
    // X doesn't shrink the desktop below the mode of a monitor that is on, even one scaled
    // down to fit: such a monitor goes off meanwhile (as xrandr does it).
    let too_big = |c: &Crtc| {
        mode_size(conn, screen, c)
            .is_some_and(|(w, h)| c.x as i32 + w as i32 > width as i32 || c.y as i32 + h as i32 > height as i32)
    };
    let (off_first, others): (Vec<&Crtc>, Vec<&Crtc>) = new.iter().partition(|c| too_big(c));
    for c in others {
        set_crtc(conn, c)?;
    }
    for c in &off_first {
        set_crtc(conn, &off(c.id))?;
    }
    screen_size(conn, screen, saved, width, height)?;
    for c in off_first {
        // Drivers without transforms refuse even setting none.
        let _ = set_transform(conn, c);
        set_crtc(conn, c)?;
    }
    Ok(())
}

/// The factor that shows `to` pixels on a mode's `from`. Rounded down: X rounds the result up
/// to whole pixels, and one more than asked would be past the desktop's edge.
fn scale(to: u32, from: u32) -> i32 {
    (to as i64 * ONE as i64 / from as i64) as i32
}

fn off(id: u32) -> Crtc {
    Crtc {
        id, x: 0, y: 0, mode: 0, rotation: 1, outputs: Vec::new(),
        transform: [ONE, 0, 0, 0, ONE, 0, 0, 0, ONE], filter: String::new(),
    }
}

/// Adds a `w` x `h` mode at 60 Hz to `output` (removed again by [`put_back`]).
fn make_mode(conn: &RustConnection, screen: usize, saved: &mut Saved, output: u32, w: u32, h: u32) -> Result<u32> {
    let root = conn.setup().roots[screen].root;
    // Reduced blanking (CVT-RB): 160 pixels across, about 460 microseconds down.
    let total_w = w + 160;
    let blank = (h as f64 * 0.00046 / (1.0 / 60.0 - 0.00046)).ceil() as u32 + 1;
    let total_h = h + blank.max(3 + 10 + 6);
    let name = format!("KVM-{w}x{h}-{:x}", std::process::id());
    let info = ModeInfo {
        id: 0,
        width: w as u16,
        height: h as u16,
        dot_clock: total_w * total_h * 60,
        hsync_start: (w + 48) as u16,
        hsync_end: (w + 80) as u16,
        htotal: total_w as u16,
        hskew: 0,
        vsync_start: (h + 3) as u16,
        vsync_end: (h + 13) as u16,
        vtotal: total_h as u16,
        name_len: name.len() as u16,
        mode_flags: ModeFlag::HSYNC_POSITIVE | ModeFlag::VSYNC_NEGATIVE,
    };
    let mode = conn.randr_create_mode(root, info, name.as_bytes())?.reply()?.mode;
    saved.made = Some((mode, output));
    let _ = std::fs::write(file(), saved.text());
    conn.randr_add_output_mode(output, mode)?.check()?;
    Ok(mode)
}

fn extend(conn: &RustConnection, screen: usize, saved: &mut Saved, w: u32, h: u32) -> Result<()> {
    let root = conn.setup().roots[screen].root;
    let resources = conn.randr_get_screen_resources_current(root)?.reply()?;
    let used: Vec<u32> = saved.crtcs.iter().map(|c| c.id).collect();
    let mut spare = Vec::new();
    for &output in &resources.outputs {
        let info = conn.randr_get_output_info(output, resources.config_timestamp)?.reply()?;
        if info.crtc != 0 || info.connection == randr::Connection::CONNECTED {
            continue;
        }
        let Some(&crtc) = info.crtcs.iter().find(|c| !used.contains(c)) else { continue };
        let name = String::from_utf8_lossy(&info.name).to_uppercase();
        // Outputs meant for this first (the Intel and dummy drivers have them).
        spare.push((!name.starts_with("VIRTUAL") && !name.starts_with("DUMMY"), output, crtc, info.name));
    }
    spare.sort();
    ensure!(!spare.is_empty(), "no spare video output");
    let main = main_crtc(conn, screen, &saved.crtcs).context("no main monitor")?;
    let (x, y) = (saved.screen.0, saved.crtcs[main].y.max(0));
    let bounds = (x as u32 + w, (y as u32 + h).max(saved.screen.1 as u32));
    ensure!(bounds.0 <= i16::MAX as u32 && bounds.1 <= i16::MAX as u32, "the desktop would be too big");
    let mut last = anyhow::anyhow!("no spare video output");
    for (_, output, crtc, name) in spare {
        let tried = (|| -> Result<()> {
            let mode = make_mode(conn, screen, saved, output, w, h)?;
            let bounds = (bounds.0 as u16, bounds.1 as u16);
            let room = room(conn, screen, &saved.crtcs, bounds);
            screen_size(conn, screen, saved, room.0, room.1)?;
            set_crtc(conn, &Crtc {
                id: crtc,
                x: x as i16,
                y,
                mode,
                rotation: Rotation::ROTATE0.into(),
                outputs: vec![output],
                transform: [ONE, 0, 0, 0, ONE, 0, 0, 0, ONE],
                filter: String::new(),
            })?;
            if room != bounds {
                set_all(conn, screen, saved, &saved.crtcs, bounds.0, bounds.1)?;
            }
            Ok(())
        })();
        match tried {
            Ok(()) => {
                let atom = conn.intern_atom(false, &name)?.reply()?.atom;
                monitors::EXTENDED.store(atom, Ordering::Release);
                return Ok(());
            }
            Err(err) => {
                drop_mode(conn, saved);
                last = err;
            }
        }
    }
    Err(last)
}

fn drop_mode(conn: &RustConnection, saved: &mut Saved) {
    if let Some((mode, output)) = saved.made.take() {
        let _ = conn.randr_delete_output_mode(output, mode).map(|c| c.check());
        let _ = conn.randr_destroy_mode(mode).map(|c| c.check());
    }
}

fn put_back(conn: &RustConnection, screen: usize, saved: &Saved) {
    let docks = HiddenDocks::find(conn, screen);
    let result = (|| -> Result<()> {
        monitors::EXTENDED.store(0, Ordering::Release);
        let root = conn.setup().roots[screen].root;
        conn.grab_server()?;
        // Off first: ours, and any that wouldn't fit the old size.
        if let Some((mode, _)) = saved.made {
            let resources = conn.randr_get_screen_resources_current(root)?.reply()?;
            for &id in &resources.crtcs {
                let info = conn.randr_get_crtc_info(id, resources.config_timestamp)?.reply()?;
                if info.mode == mode {
                    set_crtc(conn, &off(id))?;
                }
            }
        }
        let now = conn.get_geometry(root)?.reply()?;
        let (w, h) = (saved.screen.0, saved.screen.1);
        let on = save(conn, screen).map(|s| s.crtcs).unwrap_or_default();
        let room = room(conn, screen, &on, (w.max(now.width), h.max(now.height)));
        screen_size(conn, screen, saved, room.0, room.1)?;
        for c in &saved.crtcs {
            // Drivers without transforms refuse even setting none.
            let _ = set_transform(conn, c);
            if let Err(err) = set_crtc(conn, c) {
                tracing::warn!("putting a display back: {err:#}"); // unplugged meanwhile, perhaps
            }
        }
        // Again only where it takes a smaller desktop.
        let on: Vec<Crtc> = save(conn, screen)?.crtcs;
        let kept: Vec<Crtc> = saved.crtcs.iter().filter(|c| on.iter().any(|o| o.id == c.id)).cloned().collect();
        if (w, h) != room {
            set_all(conn, screen, saved, &kept, w, h)?;
        }
        Ok(())
    })();
    drop_mode(conn, &mut saved.clone());
    let _ = conn.ungrab_server();
    let _ = conn.flush();
    match result {
        Ok(()) => tracing::info!("displays back as they were"),
        Err(err) => tracing::warn!("putting the displays back: {err:#}"),
    }
    let _ = std::fs::remove_file(file());
    docks.keep_hidden(conn, screen);
}

/// Panels that hide by themselves. Xfce leaves the hidden panel just past the desktop's edge
/// and a thin strip on the edge, which brings it back, and moves neither when the desktop
/// changes size: a taller one had the panel in the middle, over the windows, and the strip
/// where nothing should happen.
struct HiddenDocks {
    desktop: (i32, i32),
    docks: Vec<Dock>,
}

struct Dock {
    window: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// No panel is this thin, only such strips.
const STRIP: i32 = 8;

impl HiddenDocks {
    fn find(conn: &RustConnection, screen: usize) -> HiddenDocks {
        Self::try_find(conn, screen).unwrap_or(HiddenDocks { desktop: (0, 0), docks: Vec::new() })
    }

    fn try_find(conn: &RustConnection, screen: usize) -> Result<HiddenDocks> {
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| -> Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let (list, kind, dock) = (atom("_NET_CLIENT_LIST")?, atom("_NET_WM_WINDOW_TYPE")?, atom("_NET_WM_WINDOW_TYPE_DOCK")?);
        let desktop = desktop_size(conn, screen).context("no desktop size")?;
        let windows = conn.get_property(false, root, list, AtomEnum::WINDOW, 0, 4096)?.reply()?;
        let mut docks = Vec::new();
        for window in windows.value32().into_iter().flatten() {
            // Any of them may be closing.
            let Ok(kinds) = conn.get_property(false, window, kind, AtomEnum::ATOM, 0, 16)?.reply() else { continue };
            if !kinds.value32().into_iter().flatten().any(|k| k == dock) {
                continue;
            }
            let Ok(at) = conn.translate_coordinates(window, root, 0, 0)?.reply() else { continue };
            let Ok(g) = conn.get_geometry(window)?.reply() else { continue };
            docks.push(Dock { window, x: at.dst_x as i32, y: at.dst_y as i32, width: g.width as i32, height: g.height as i32 });
        }
        Ok(HiddenDocks { desktop, docks })
    }

    /// Puts them where they belong on the desktop as it is now. Now, and again once the window
    /// manager and the panel have seen the change: they may undo it.
    fn keep_hidden(self, conn: &RustConnection, screen: usize) {
        let Some(new) = desktop_size(conn, screen) else { return };
        if new == self.desktop || self.docks.is_empty() {
            return;
        }
        for d in &self.docks {
            d.place(conn, self.desktop, new);
        }
        std::thread::spawn(move || {
            let Ok((conn, screen)) = RustConnection::connect(None) else { return };
            let root = conn.setup().roots[screen].root;
            for wait in [300, 700] {
                std::thread::sleep(Duration::from_millis(wait));
                if desktop_size(&conn, screen) != Some(new) {
                    return; // changed again: that change sees to them
                }
                for d in &self.docks {
                    let at = conn.translate_coordinates(d.window, root, 0, 0).ok().and_then(|c| c.reply().ok());
                    if at.is_some_and(|at| (at.dst_x as i32, at.dst_y as i32) == (d.x, d.y)) {
                        d.place(&conn, self.desktop, new);
                    }
                }
            }
        });
    }
}

fn desktop_size(conn: &RustConnection, screen: usize) -> Option<(i32, i32)> {
    let g = conn.get_geometry(conn.setup().roots[screen].root).ok()?.reply().ok()?;
    Some((g.width as i32, g.height as i32))
}

impl Dock {
    fn place(&self, conn: &RustConnection, old: (i32, i32), new: (i32, i32)) {
        if let Some((x, y)) = self.moved(old, new) {
            let _ = conn.configure_window(self.window, &ConfigureWindowAux::new().x(x).y(y));
            let _ = conn.flush();
        }
    }

    /// Where to, when the desktop goes from one size to another.
    fn moved(&self, old: (i32, i32), new: (i32, i32)) -> Option<(i32, i32)> {
        let (x, y) = (self.x, self.y);
        let to = if self.width.min(self.height) <= STRIP {
            // Along its edge it keeps its place: the middle, the far end or the near one.
            let along = |at: i32, len: i32, old: i32, new: i32| {
                if (2 * at + len - old).abs() <= 2 {
                    (new - len) / 2
                } else if at + len >= old {
                    new - len
                } else {
                    at
                }
            };
            (along(x, self.width, old.0, new.0), along(y, self.height, old.1, new.1))
        } else {
            // Out of sight stays out of sight.
            let past = |at: i32, old: i32, new: i32| if at >= old && at < new { at - old + new } else { at };
            (past(x, old.0, new.0), past(y, old.1, new.1))
        };
        (to != (x, y)).then_some(to)
    }
}

impl Saved {
    fn text(&self) -> String {
        let (w, h, mm_w, mm_h) = self.screen;
        let mut out = format!("screen {w} {h} {mm_w} {mm_h}\n");
        let join = |v: &[String]| v.join(" ");
        for c in &self.crtcs {
            let transform: Vec<String> = c.transform.iter().map(i32::to_string).collect();
            let outputs: Vec<String> = c.outputs.iter().map(u32::to_string).collect();
            let filter = if c.filter.is_empty() { "-" } else { &c.filter };
            out += &format!(
                "crtc {} {} {} {} {} {filter} {} {}\n",
                c.id, c.x, c.y, c.mode, c.rotation, join(&transform), join(&outputs)
            );
        }
        if let Some((mode, output)) = self.made {
            out += &format!("made {mode} {output}\n");
        }
        out
    }

    fn parse(text: &str) -> Option<Saved> {
        let mut saved = Saved::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            match f[0] {
                "screen" if f.len() == 5 => {
                    saved.screen = (f[1].parse().ok()?, f[2].parse().ok()?, f[3].parse().ok()?, f[4].parse().ok()?);
                }
                "crtc" if f.len() > 16 => {
                    let mut transform = [0; 9];
                    for (t, v) in transform.iter_mut().zip(&f[7..16]) {
                        *t = v.parse().ok()?;
                    }
                    saved.crtcs.push(Crtc {
                        id: f[1].parse().ok()?,
                        x: f[2].parse().ok()?,
                        y: f[3].parse().ok()?,
                        mode: f[4].parse().ok()?,
                        rotation: f[5].parse().ok()?,
                        filter: if f[6] == "-" { String::new() } else { f[6].into() },
                        transform,
                        outputs: f[16..].iter().map(|v| v.parse().ok()).collect::<Option<_>>()?,
                    });
                }
                "made" if f.len() == 3 => saved.made = Some((f[1].parse().ok()?, f[2].parse().ok()?)),
                _ => return None,
            }
        }
        (saved.screen.0 > 0 && !saved.crtcs.is_empty()).then_some(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_to_exactly_the_size() {
        for mode in [1024, 1080, 1366, 1920, 2560, 3840] {
            for want in 500..4000u32 {
                let shown = (mode as i64 * scale(want, mode) as i64 + ONE as i64 - 1) / ONE as i64;
                assert_eq!(shown, want as i64, "{want} on {mode}");
            }
        }
    }

    #[test]
    fn hidden_docks_stay_at_their_edge() {
        let dock = |x, y, width, height| Dock { window: 1, x, y, width, height };
        let (small, tall) = ((1536, 864), (1720, 1200));
        // Hidden below: only moved where it would show.
        assert_eq!(dock(615, 989, 306, 49).moved(small, tall), Some((615, 1325)));
        assert_eq!(dock(615, 1325, 306, 49).moved(tall, small), None);
        assert_eq!(dock(615, 1325, 306, 49).moved(small, tall), None);
        // On screen: the panel's own business.
        assert_eq!(dock(615, 815, 306, 49).moved(small, tall), None);
        // The strip that brings it back, there and back.
        assert_eq!(dock(615, 861, 306, 3).moved(small, tall), Some((707, 1197)));
        assert_eq!(dock(707, 1197, 306, 3).moved(tall, small), Some((615, 861)));
        assert_eq!(dock(1533, 300, 3, 264).moved(small, tall), Some((1717, 468)));
        assert_eq!(dock(0, 0, 306, 3).moved(small, tall), None);
    }

    #[test]
    fn what_was_saved_reads_back() {
        let crtc = |id, x, filter: &str, outputs: &[u32]| Crtc {
            id, x, y: -5, mode: 70, rotation: 1, outputs: outputs.to_vec(),
            transform: [ONE, 0, 0, 0, 2 * ONE, 0, 0, 0, ONE], filter: filter.into(),
        };
        let saved = Saved {
            screen: (3200, 1080, 847, 286),
            crtcs: vec![crtc(63, 0, "", &[66]), crtc(64, 1920, "bilinear", &[67, 68])],
            made: Some((99, 67)),
        };
        assert_eq!(Saved::parse(&saved.text()), Some(saved));
        assert_eq!(Saved::parse("screen 1 2"), None);
        assert_eq!(Saved::parse(""), None);
    }
}
