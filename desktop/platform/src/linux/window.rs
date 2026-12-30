//! A window made with egui, for the Settings: X11 straight away and drawn in software
//! ([`crate::raster`]), so it opens wherever the app runs.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::Result;
use egui::{CursorIcon, Event as Ui, Key, Modifiers, MouseWheelUnit, OutputCommand, PointerButton, Pos2, ViewportId};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, GrabMode, Gravity, ImageFormat, KeyButMask, NotifyMode, PropMode, Window, WindowClass,
};
use x11rb::properties::WmSizeHints;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{RELEVANT, clipboard, indicator, keymap, monitors};
use crate::Hotkey;
use crate::raster::Raster;

/// What is in the window.
pub trait Content {
    fn ui(&mut self, ui: &mut egui::Ui);
    /// Waiting for a shortcut to be pressed: all keys go to [`Content::recorded`].
    fn recording(&self) -> bool;
    /// The shortcut pressed, or None to leave it as it was.
    fn recorded(&mut self, shortcut: Option<Hotkey>);
    /// Text copied in the window: what a window puts on the clipboard goes away with it.
    fn copied(&mut self, text: String);
    /// After [`Waker::wake`].
    fn woken(&mut self) -> Next;
}

pub enum Next {
    Continue,
    /// Bring the window to the front.
    Raise,
    Close,
}

/// Tells the window from another thread that there is something new.
pub struct Waker(UnixStream);

impl Waker {
    pub fn wake(&self) {
        let _ = (&self.0).write(&[1]); // full: it is about to wake anyway
    }
}

pub fn waker() -> std::io::Result<(Waker, UnixStream)> {
    let (tx, rx) = UnixStream::pair()?;
    tx.set_nonblocking(true)?;
    rx.set_nonblocking(true)?;
    Ok((Waker(tx), rx))
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        UTF8_STRING, WM_PROTOCOLS, WM_DELETE_WINDOW, _NET_WM_NAME, _NET_WM_ICON, _NET_ACTIVE_WINDOW,
    }
}

/// How long the shortcut to record is waited for.
const RECORDING: Duration = Duration::from_secs(15);

struct Host {
    conn: RustConnection,
    screen: usize,
    window: Window,
    atoms: Atoms,
    keys: Keys,
    /// In pixels.
    size: (u16, u16),
    scale: f32,
    /// For egui's next frame.
    events: Vec<Ui>,
    pointer: Pos2,
    focused: bool,
    /// Something changed since the last frame.
    dirty: bool,
    closed: bool,
    /// Every key goes to the window since then.
    grabbed: Option<Instant>,
}

/// Opens the window, `size` large (in points), and shows `content` in it until it is closed.
pub fn run(title: &str, size: (f32, f32), min: (f32, f32), wake: UnixStream, content: &mut dyn Content) -> Result<()> {
    let (conn, screen) = RustConnection::connect(None)?;
    let atoms = Atoms::new(&conn)?.reply()?;
    let scale = indicator::scale(&conn);
    let monitors = monitors::list(&conn, screen);
    let main = monitors.iter().find(|d| d.main).or(monitors.first());
    let (most_w, most_h) = main.map_or((1024.0, 700.0), |d| (d.width as f32, d.height as f32 - 80.0 * scale));
    let pixels = |(w, h): (f32, f32)| ((w * scale).min(most_w) as u16, (h * scale).min(most_h) as u16);
    let (size, min) = (pixels(size), pixels(min));
    let window = create(&conn, screen, &atoms, title, size, min)?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, window, &CreateGCAux::new())?;
    conn.map_window(window)?;
    let mut host = Host {
        keys: Keys::load(&conn)?,
        conn,
        screen,
        window,
        atoms,
        size,
        scale,
        events: Vec::new(),
        pointer: Pos2::ZERO,
        focused: false,
        dirty: true,
        closed: false,
        grabbed: None,
    };
    let ctx = egui::Context::default();
    setup(&ctx);
    // For the tests: where everything is, as a screen reader would be told.
    let tree = std::env::var_os("KVM_SETTINGS_TREE");
    if tree.is_some() {
        ctx.enable_accesskit();
    }
    let started = Instant::now();
    let mut raster = Raster::default();
    let mut cursors = Cursors::new(&host);
    let mut next_frame: Option<Instant> = None;

    loop {
        while let Some(event) = host.conn.poll_for_event()? {
            host.event(event, content)?;
        }
        if woken(&wake) {
            host.dirty = true;
            match content.woken() {
                Next::Continue => {}
                Next::Raise => host.raise()?,
                Next::Close => return Ok(()),
            }
        }
        if host.closed {
            return Ok(());
        }
        host.record(content)?;
        if host.dirty || next_frame.is_some_and(|at| Instant::now() >= at) {
            host.dirty = false;
            let (w, h) = (host.size.0 as usize, host.size.1 as usize);
            if (raster.width, raster.height) != (w, h) {
                raster.resize(w, h);
            }
            let input = host.input(started);
            let mut out = ctx.run_ui(input, |ui| content.ui(ui));
            for command in out.platform_output.commands.drain(..) {
                if let OutputCommand::CopyText(text) = command {
                    content.copied(text);
                }
            }
            if let (Some(path), Some(update)) = (&tree, &out.platform_output.accesskit_update) {
                write_tree(path, update);
            }
            cursors.set(&host, out.platform_output.cursor_icon)?;
            let delay = out.viewport_output.get(&ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
            next_frame = Instant::now().checked_add(delay.max(Duration::from_millis(15)));
            let background = ctx.global_style().visuals.panel_fill;
            let primitives = ctx.tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
            raster.draw(&primitives, std::mem::take(&mut out.textures_delta), scale, background);
            host.show(&raster, gc)?;
            continue; // the replies may have brought events along
        }
        host.conn.flush()?;
        let until = [next_frame, host.grabbed.map(|at| at + RECORDING)].into_iter().flatten().min();
        wait(&host.conn, &wake, until);
    }
}

fn create(conn: &RustConnection, screen: usize, atoms: &Atoms, title: &str, size: (u16, u16), min: (u16, u16)) -> Result<Window> {
    let root = &conn.setup().roots[screen];
    let window = conn.generate_id()?;
    let events = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::FOCUS_CHANGE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let options = CreateWindowAux::new().event_mask(events).bit_gravity(Gravity::NORTH_WEST);
    let (w, h) = size;
    conn.create_window(root.root_depth, window, root.root, 0, 0, w, h, 0, WindowClass::INPUT_OUTPUT, 0, &options)?;
    let text = |property: Atom, kind: Atom, value: &[u8]| conn.change_property8(PropMode::REPLACE, window, property, kind, value);
    text(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into(), title.as_bytes())?;
    text(atoms._NET_WM_NAME, atoms.UTF8_STRING, title.as_bytes())?;
    text(AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into(), b"kvm\0KVM\0")?;
    conn.change_property32(PropMode::REPLACE, window, atoms.WM_PROTOCOLS, AtomEnum::ATOM, &[atoms.WM_DELETE_WINDOW])?;
    let icon = super::ui::icon();
    let pixels = icon.data.chunks_exact(4).map(|p| u32::from_be_bytes(p.try_into().unwrap()));
    let icon: Vec<u32> = [icon.width as u32, icon.height as u32].into_iter().chain(pixels).collect();
    conn.change_property32(PropMode::REPLACE, window, atoms._NET_WM_ICON, AtomEnum::CARDINAL, &icon)?;
    let min_size = Some((min.0 as i32, min.1 as i32));
    WmSizeHints { min_size, ..Default::default() }.set_normal_hints(conn, window)?;
    Ok(window)
}

fn setup(ctx: &egui::Context) {
    // The desktop's own font, then egui's for what it lacks (symbols).
    if let Ok((bytes, index)) = indicator::font_file("sans-serif") {
        let mut fonts = egui::FontDefinitions::default();
        let data = egui::FontData { index, ..egui::FontData::from_owned(bytes) };
        fonts.font_data.insert("desktop".into(), std::sync::Arc::new(data));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "desktop".into());
        ctx.set_fonts(fonts);
    }
    ctx.set_theme(if dark() { egui::Theme::Dark } else { egui::Theme::Light });
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.all_styles_mut(|style| {
        let small = egui::TextStyle::Small;
        style.text_styles = [(small, 12.0), (egui::TextStyle::Body, 13.5), (egui::TextStyle::Button, 13.5), (egui::TextStyle::Heading, 20.0)]
            .into_iter()
            .map(|(text, size)| (text, egui::FontId::proportional(size)))
            .chain([(egui::TextStyle::Monospace, egui::FontId::monospace(13.0))])
            .collect();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 26.0;
        style.visuals.selection.bg_fill = ACCENT;
        style.visuals.selection.stroke.color = egui::Color32::WHITE;
    });
}

/// What is chosen, or on.
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(38, 110, 220);

/// Whether the desktop is set to dark windows.
fn dark() -> bool {
    let get = |key: &str| {
        let out = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", key]).output();
        out.map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase()).unwrap_or_default()
    };
    get("color-scheme").contains("dark") || get("gtk-theme").contains("dark")
}

fn woken(wake: &UnixStream) -> bool {
    let mut bytes = [0; 64];
    let mut any = false;
    while (&*wake).read(&mut bytes).is_ok_and(|n| n > 0) {
        any = true;
    }
    any
}

/// Until the X server or the waker has something, or that moment.
fn wait(conn: &RustConnection, wake: &UnixStream, until: Option<Instant>) {
    let fd = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut fds = [fd(conn.stream().as_raw_fd()), fd(wake.as_raw_fd())];
    let timeout = until.map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32 + 1);
    // SAFETY: two valid entries, whose descriptors outlive the call.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
}

impl Host {
    fn point(&self, x: i16, y: i16) -> Pos2 {
        Pos2::new(x as f32 / self.scale, y as f32 / self.scale)
    }

    fn event(&mut self, event: Event, content: &mut dyn Content) -> Result<()> {
        match event {
            Event::Expose(e) if e.count == 0 => self.dirty = true,
            Event::ConfigureNotify(e) if e.width > 0 && e.height > 0 => {
                self.dirty |= self.size != (e.width, e.height);
                self.size = (e.width, e.height);
            }
            Event::ClientMessage(e) if e.type_ == self.atoms.WM_PROTOCOLS && e.data.as_data32()[0] == self.atoms.WM_DELETE_WINDOW => {
                self.closed = true;
            }
            Event::DestroyNotify(_) => self.closed = true,
            Event::MappingNotify(_) => self.keys = Keys::load(&self.conn)?,
            // (Not those a grab makes.)
            Event::FocusIn(e) if matches!(e.mode, NotifyMode::NORMAL | NotifyMode::WHILE_GRABBED) => self.focus(true),
            Event::FocusOut(e) if matches!(e.mode, NotifyMode::NORMAL | NotifyMode::WHILE_GRABBED) => {
                if self.grabbed.is_some() {
                    content.recorded(None);
                }
                self.focus(false);
            }
            Event::MotionNotify(e) => {
                self.pointer = self.point(e.event_x, e.event_y);
                self.push(Ui::PointerMoved(self.pointer));
            }
            Event::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => self.push(Ui::PointerGone),
            Event::ButtonPress(e) => self.button(e.detail, true, e.event_x, e.event_y, e.state),
            Event::ButtonRelease(e) => self.button(e.detail, false, e.event_x, e.event_y, e.state),
            Event::KeyPress(e) if self.grabbed.is_some() => {
                if let Some(result) = shortcut(e.detail, e.state) {
                    content.recorded(result);
                }
                self.dirty = true;
            }
            Event::KeyPress(e) => self.key(e.detail, e.state, true),
            Event::KeyRelease(e) if self.grabbed.is_none() => self.key(e.detail, e.state, false),
            Event::Error(err) => tracing::warn!("the X server refused something: {err:?}"),
            _ => {}
        }
        Ok(())
    }

    fn push(&mut self, event: Ui) {
        self.events.push(event);
        self.dirty = true;
    }

    fn focus(&mut self, focused: bool) {
        self.focused = focused;
        self.push(Ui::WindowFocused(focused));
    }

    fn button(&mut self, button: u8, pressed: bool, x: i16, y: i16, state: KeyButMask) {
        let (pos, modifiers) = (self.point(x, y), modifiers(state));
        self.pointer = pos;
        let button = match button {
            1 => PointerButton::Primary,
            2 => PointerButton::Middle,
            3 => PointerButton::Secondary,
            4..=7 => {
                let delta = [(0.0, 1.0), (0.0, -1.0), (1.0, 0.0), (-1.0, 0.0)][button as usize - 4].into();
                if pressed {
                    self.push(Ui::MouseWheel {
                        unit: MouseWheelUnit::Line,
                        delta,
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers,
                    });
                }
                return;
            }
            _ => return,
        };
        self.push(Ui::PointerButton { pos, button, pressed, modifiers });
    }

    fn key(&mut self, code: u8, state: KeyButMask, pressed: bool) {
        let modifiers = modifiers(state);
        let (key, text) = self.keys.look_up(code, state);
        if pressed && modifiers.ctrl {
            match key {
                Some(Key::C) => return self.push(Ui::Copy),
                Some(Key::X) => return self.push(Ui::Cut),
                Some(Key::V) => return self.paste(),
                Some(Key::W) => return self.closed = true,
                _ => {}
            }
        }
        if pressed && modifiers.shift && key == Some(Key::Insert) {
            return self.paste();
        }
        if let Some(key) = key {
            self.push(Ui::Key { key, physical_key: None, pressed, repeat: false, modifiers });
        }
        if let Some(text) = text.filter(|_| pressed && !modifiers.ctrl && !modifiers.alt) {
            self.push(Ui::Text(text.into()));
        }
    }

    fn paste(&mut self) {
        if let Some(text) = clipboard::Clipboard::new().ok().and_then(|mut c| c.text()) {
            self.push(Ui::Paste(text));
        }
    }

    /// Takes the whole keyboard while a shortcut is recorded: the desktop's shortcuts and
    /// the app's own would act otherwise.
    fn record(&mut self, content: &mut dyn Content) -> Result<()> {
        if self.grabbed.is_some_and(|at| at.elapsed() >= RECORDING) {
            content.recorded(None);
            self.dirty = true;
        }
        match (content.recording(), self.grabbed.is_some()) {
            (true, false) => {
                let (now, mode) = (x11rb::CURRENT_TIME, GrabMode::ASYNC);
                self.conn.grab_keyboard(false, self.window, now, mode, mode)?.reply()?;
                self.grabbed = Some(Instant::now());
            }
            (false, true) => {
                self.conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
                self.grabbed = None;
            }
            _ => {}
        }
        Ok(())
    }

    /// What happened, up to a mouse button's press or release, which gets a frame of its own:
    /// egui forgets how far something was dragged in the frame it is let go in, and on a
    /// busy computer a whole drag can come in at once.
    fn next_events(&mut self) -> Vec<Ui> {
        let button = self.events.iter().position(|e| matches!(e, Ui::PointerButton { .. }));
        let rest = self.events.split_off(button.map_or(self.events.len(), |at| at.max(1)));
        self.dirty |= !rest.is_empty();
        std::mem::replace(&mut self.events, rest)
    }

    fn input(&mut self, started: Instant) -> egui::RawInput {
        let size = egui::vec2(self.size.0 as f32, self.size.1 as f32) / self.scale;
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
            max_texture_side: Some(8192),
            time: Some(started.elapsed().as_secs_f64()),
            events: self.next_events(),
            focused: self.focused,
            ..Default::default()
        };
        input.viewports.entry(ViewportId::ROOT).or_default().native_pixels_per_point = Some(self.scale);
        input
    }

    fn show(&self, raster: &Raster, gc: u32) -> Result<()> {
        const ROWS: usize = 32; // in strips: a request has a maximum size
        let depth = self.conn.setup().roots[self.screen].root_depth;
        for (i, strip) in raster.data.chunks(raster.width * 4 * ROWS).enumerate() {
            let rows = (strip.len() / (raster.width * 4)) as u16;
            let (w, top) = (raster.width as u16, (i * ROWS) as i16);
            self.conn.put_image(ImageFormat::Z_PIXMAP, self.window, gc, w, rows, 0, top, 0, depth, strip)?;
        }
        self.conn.flush()?;
        Ok(())
    }

    fn raise(&self) -> Result<()> {
        let root = self.conn.setup().roots[self.screen].root;
        self.conn.map_window(self.window)?;
        let ask = ClientMessageEvent::new(32, self.window, self.atoms._NET_ACTIVE_WINDOW, [2u32, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, root, mask, ask)?;
        Ok(())
    }
}

/// The shortcut this key press makes: None while only modifiers are down (go on waiting),
/// Some(None) for Escape.
fn shortcut(code: u8, state: KeyButMask) -> Option<Option<Hotkey>> {
    let evdev = code.wrapping_sub(8);
    if keymap::is_modifier(evdev) {
        return None;
    }
    let state = u16::from(state);
    let on = |mask: u16| state & mask != 0;
    let hid = keymap::hid(evdev)?;
    let hotkey = Hotkey { ctrl: on(4), alt: on(8), shift: on(1), meta: on(64), hid };
    if hid == 0x29 && state & RELEVANT == 0 {
        return Some(None);
    }
    // Alone or with Shift, only the keys that don't write anything.
    let usable = hotkey.ctrl || hotkey.alt || hotkey.meta || (0x3A..=0x45).contains(&hid);
    usable.then_some(Some(hotkey))
}

fn modifiers(state: KeyButMask) -> Modifiers {
    let on = |mask: u16| u16::from(state) & mask != 0;
    Modifiers { alt: on(8), ctrl: on(4), shift: on(1), mac_cmd: false, command: on(4) }
}

/// What the keys write (the keyboard layout's symbols).
struct Keys {
    first: u8,
    per_key: usize,
    symbols: Vec<u32>,
}

impl Keys {
    fn load(conn: &RustConnection) -> Result<Keys> {
        let (first, last) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let map = conn.get_keyboard_mapping(first, last - first + 1)?.reply()?;
        Ok(Keys { first, per_key: map.keysyms_per_keycode as usize, symbols: map.keysyms })
    }

    fn look_up(&self, code: u8, state: KeyButMask) -> (Option<Key>, Option<char>) {
        let state = u16::from(state);
        let at = |level: usize| -> u32 {
            let start = code.saturating_sub(self.first) as usize * self.per_key;
            if level < self.per_key { self.symbols.get(start + level).copied().unwrap_or(0) } else { 0 }
        };
        // Two symbols (without and with Shift) for each of the first two layouts, then
        // those with AltGr.
        let layout = if state >> 13 & 3 == 1 && at(2) != 0 { 2 } else { 0 };
        let third = if state & 0x80 != 0 && at(4) != 0 { 4 } else { layout };
        let shift = (state & 1 != 0) as usize;
        let numbers = (0xFFAA..=0xFFB9).contains(&at(1)) && state & 0x10 != 0;
        let symbol = match at(third + if numbers { 1 - shift } else { shift }) {
            0 => at(third),
            symbol => symbol,
        };
        let mut text = character(symbol);
        if state & 2 != 0 && shift == 0 {
            text = text.map(|c| c.to_uppercase().next().unwrap_or(c)); // Caps Lock
        }
        let key = named(symbol).or_else(|| Key::from_name(&character(at(layout))?.to_string()));
        (key, text)
    }
}

fn character(symbol: u32) -> Option<char> {
    match symbol {
        0x20..=0x7E | 0xA0..=0xFF => char::from_u32(symbol),
        0xFFAA..=0xFFB9 => char::from_u32(symbol - 0xFF80), // the number pad
        0x0100_0100..=0x0110_FFFF => char::from_u32(symbol - 0x0100_0000),
        _ => None,
    }
}

fn named(symbol: u32) -> Option<Key> {
    Some(match symbol {
        0xFF08 => Key::Backspace,
        0xFF09 | 0xFE20 => Key::Tab,
        0xFF0D | 0xFF8D => Key::Enter,
        0xFF1B => Key::Escape,
        0xFFFF | 0xFF9F => Key::Delete,
        0xFF50 | 0xFF95 => Key::Home,
        0xFF51 | 0xFF96 => Key::ArrowLeft,
        0xFF52 | 0xFF97 => Key::ArrowUp,
        0xFF53 | 0xFF98 => Key::ArrowRight,
        0xFF54 | 0xFF99 => Key::ArrowDown,
        0xFF55 | 0xFF9A => Key::PageUp,
        0xFF56 | 0xFF9B => Key::PageDown,
        0xFF57 | 0xFF9C => Key::End,
        0xFF63 | 0xFF9E => Key::Insert,
        _ => return None,
    })
}

/// The desktop's pointer shapes.
struct Cursors {
    theme: Option<x11rb::cursor::Handle>,
    loaded: HashMap<&'static str, u32>,
    shown: &'static str,
}

impl Cursors {
    fn new(host: &Host) -> Cursors {
        let theme = x11rb::resource_manager::new_from_default(&host.conn)
            .ok()
            .and_then(|db| x11rb::cursor::Handle::new(&host.conn, host.screen, &db).ok()?.reply().ok());
        Cursors { theme, loaded: HashMap::new(), shown: "" }
    }

    fn set(&mut self, host: &Host, icon: CursorIcon) -> Result<()> {
        let name = match icon {
            CursorIcon::PointingHand => "hand2",
            CursorIcon::Text => "xterm",
            CursorIcon::Grab => "hand1",
            CursorIcon::Grabbing | CursorIcon::Move => "fleur",
            _ => "left_ptr",
        };
        let Some(theme) = self.theme.as_ref().filter(|_| name != self.shown) else { return Ok(()) };
        self.shown = name;
        let cursor = match self.loaded.get(name) {
            Some(cursor) => *cursor,
            None => {
                let cursor = theme.load_cursor(&host.conn, name)?;
                self.loaded.insert(name, cursor);
                cursor
            }
        };
        host.conn.change_window_attributes(host.window, &ChangeWindowAttributesAux::new().cursor(cursor))?;
        Ok(())
    }
}

/// One line for each thing with a label: left, top, right, bottom (points), role, label.
fn write_tree(path: &std::ffi::OsStr, update: &egui::accesskit::TreeUpdate) {
    let mut lines = String::new();
    for (_, node) in &update.nodes {
        let Some(b) = node.bounds() else { continue };
        let label = node.label().or(node.value()).unwrap_or_default().replace('\n', " ");
        lines += &format!("{:.0} {:.0} {:.0} {:.0} {:?} {label}\n", b.x0, b.y0, b.x1, b.y1, node.role());
    }
    let new = std::path::Path::new(path).with_extension("new");
    let _ = std::fs::write(&new, lines).and_then(|_| std::fs::rename(&new, path));
}
