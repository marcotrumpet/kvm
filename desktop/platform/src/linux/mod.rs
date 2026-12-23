//! X11: input through the core protocol and XTest, the tray as a StatusNotifierItem (ksni).
//! Wayland sessions aren't supported yet (no global input capture or injection there
//! without libei and portals).

pub mod clipboard;
pub mod cursor;
mod drop;
pub mod indicator;
mod inject;
mod keymap;
mod motion;
#[cfg_attr(not(feature = "h264"), allow(dead_code))] // only for sharing the screen
pub mod layout;
pub mod monitors;
pub mod presence;
pub mod qr;
#[cfg_attr(not(feature = "opus"), allow(dead_code))] // capture is only used with libopus
pub mod mic;
#[cfg(feature = "h264")]
pub mod screen;
#[cfg(feature = "opus")]
pub mod sound;
pub mod text_focus;
pub mod updater;
pub mod viewer;

pub use inject::Injector;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus, ModMask, Window, WindowClass,
};
use x11rb::protocol::xinput::PointerEventFlags;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::edges::{EdgeWatch, Side};
use crate::{Delegate, Hotkey, Input, MenuEntry};

struct X {
    conn: RustConnection,
    root: Window,
    /// Ours, unmapped: wakes the event loop to quit.
    window: Window,
    screen: usize,
}

static X: OnceLock<X> = OnceLock::new();
static REMOTE: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
/// The switching shortcuts, each with the id [`Delegate::hotkey`] gets.
static HOTKEYS: Mutex<Vec<(Hotkey, String)>> = Mutex::new(Vec::new());

fn x() -> Option<&'static X> {
    if let Some(x) = X.get() {
        return Some(x);
    }
    let (conn, screen) = RustConnection::connect(None).ok()?;
    let s = &conn.setup().roots[screen];
    let root = s.root;
    let window = conn.generate_id().ok()?;
    conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new()).ok()?;
    conn.flush().ok()?;
    let _ = X.set(X { conn, root, window, screen });
    X.get()
}

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

/// Watching the sides that lead to other computers.
static EDGES: Mutex<Option<EdgeWatch>> = Mutex::new(None);
/// Where the pointer was when control went to a peer, to put it back there.
static LEFT_AT: Mutex<Option<(i16, i16)>> = Mutex::new(None);

/// Where the pointer is, and the buttons and modifiers held.
fn pointer(x: &X) -> Option<(i16, i16, u16)> {
    let p = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    Some((p.root_x, p.root_y, p.mask.into()))
}

/// Raw mouse events, only while they are of use.
fn select_motion(x: &X) {
    static SELECTED: Mutex<bool> = Mutex::new(false);
    let wanted = capture::is_remote() || EDGES.lock().unwrap().as_ref().is_some_and(|e| !e.is_empty());
    let mut selected = SELECTED.lock().unwrap();
    if *selected != wanted {
        *selected = wanted;
        motion::select(x, wanted);
    }
}

/// Where the pointer is parked while controlling the peer: the middle of the main monitor.
static CENTER: Mutex<(i16, i16)> = Mutex::new((0, 0));

fn center() -> (i16, i16) {
    *CENTER.lock().unwrap()
}

fn find_center(x: &X) {
    let all = monitors::list(&x.conn, x.screen);
    if let Some(d) = all.iter().find(|d| d.main).or(all.first()) {
        *CENTER.lock().unwrap() = ((d.left + d.width as i32 / 2) as i16, (d.top + d.height as i32 / 2) as i16);
    }
}

/// The modifiers as X reports them in a key event's state.
fn hotkey_mask(h: &Hotkey) -> u16 {
    let mut m = 0u16;
    if h.shift { m |= u16::from(ModMask::SHIFT) }
    if h.ctrl { m |= u16::from(ModMask::CONTROL) }
    if h.alt { m |= u16::from(ModMask::M1) }
    if h.meta { m |= u16::from(ModMask::M4) }
    m
}

const RELEVANT: u16 = 1 | 4 | 8 | 64; // Shift, Control, Mod1 (Alt), Mod4 (Super)

pub mod capture {
    use super::*;

    /// The switching shortcuts, each with the id [`Delegate::hotkey`] gets.
    pub fn set_hotkeys(hotkeys: Vec<(Hotkey, String)>) {
        let before = std::mem::replace(&mut *HOTKEYS.lock().unwrap(), hotkeys.clone());
        let Some(x) = x() else { return };
        let keys = |list: &[(Hotkey, String)]| list.iter().map(|(h, _)| *h).collect::<Vec<_>>();
        let (old, new) = (keys(&before), keys(&hotkeys));
        for h in old.iter().filter(|h| !new.contains(h)) {
            grab_hotkey(x, h, false);
        }
        for h in new.iter().filter(|h| !old.contains(h)) {
            grab_hotkey(x, h, true);
        }
        let _ = x.conn.flush();
    }

    /// A passive grab of a shortcut (or its end), also with Caps Lock and Num Lock on.
    fn grab_hotkey(x: &X, hotkey: &Hotkey, on: bool) {
        let Some(code) = keymap::evdev(hotkey.hid) else { return };
        let mask = hotkey_mask(hotkey);
        for extra in [0u16, 2, 16, 18] {
            let modifiers = ModMask::from(mask | extra);
            let _ = match on {
                true => x.conn.grab_key(true, x.root, modifiers, code + 8, GrabMode::ASYNC, GrabMode::ASYNC),
                false => x.conn.ungrab_key(code + 8, x.root, modifiers),
            };
        }
    }

    /// Moving the pointer across at the sides of the desktop works here.
    pub const EDGES: bool = true;

    /// Which sides of the desktop lead to which computer (the id [`Delegate::crossed`] gets).
    /// Call again when the monitors change.
    pub fn set_edges(sides: Vec<(Side, String)>) {
        let Some(x) = x() else { return };
        let displays = monitors::list(&x.conn, x.screen);
        super::EDGES.lock().unwrap().get_or_insert_with(EdgeWatch::default).set(sides, &displays);
        select_motion(x);
        let _ = x.conn.flush();
    }

    /// Puts this computer's pointer there.
    pub fn place_pointer(px: i32, py: i32) {
        let Some(x) = x() else { return };
        let _ = x.conn.warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, px as i16, py as i16);
        let _ = x.conn.flush();
    }

    /// Takes keyboard and pointer for the peer. False while something else has them.
    fn grab(x: &X) -> bool {
        let c = &x.conn;
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let cursor = invisible_cursor(x).unwrap_or(x11rb::NONE); // the parked pointer is hidden
        let (now, none) = (x11rb::CURRENT_TIME, x11rb::NONE);
        let keyboard = c.grab_keyboard(false, x.root, now, GrabMode::ASYNC, GrabMode::ASYNC);
        let keyboard = keyboard.ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let pointer = if motion::available(x) {
            motion::grab(x, cursor)
        } else {
            let pointer = c.grab_pointer(false, x.root, mask, GrabMode::ASYNC, GrabMode::ASYNC, none, cursor, now);
            pointer.ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.status == GrabStatus::SUCCESS)
        };
        keyboard && pointer
    }

    /// Grabs keyboard and pointer for the peer (or lets go). The pointer is parked in the
    /// middle of the screen meanwhile, and then put back where it was.
    pub fn set_remote(on: bool) {
        let Some(x) = x() else { return };
        REMOTE.store(on, Ordering::Release);
        let c = &x.conn;
        if on {
            *LEFT_AT.lock().unwrap() = pointer(x).map(|(px, py, _)| (px, py));
            if !grab(x) {
                // The menu this was chosen from holds them until it has closed.
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        if !is_remote() {
                            return;
                        }
                        if grab(x) {
                            if !is_remote() {
                                release(x); // meanwhile
                            }
                            return;
                        }
                    }
                    tracing::warn!("another program holds the mouse and keyboard: they also act here");
                });
            }
            find_center(x);
            let (cx, cy) = center();
            let _ = c.warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, cx, cy);
        } else {
            release(x);
            if let Some((px, py)) = LEFT_AT.lock().unwrap().take() {
                let _ = c.warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, px, py);
            }
            if let Some(edges) = super::EDGES.lock().unwrap().as_mut() {
                edges.disarm();
            }
        }
        select_motion(x);
        let _ = c.flush();
    }

    fn release(x: &X) {
        let _ = x.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        if motion::available(x) {
            motion::ungrab(x);
        } else {
            let _ = x.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        let _ = x.conn.flush();
    }

    pub fn is_remote() -> bool {
        REMOTE.load(Ordering::Acquire)
    }

    /// A cursor with nothing visible (a 1x1 pixmap, all masked out), made once.
    fn invisible_cursor(x: &X) -> Option<u32> {
        static CURSOR: OnceLock<Option<u32>> = OnceLock::new();
        *CURSOR.get_or_init(|| {
            let c = &x.conn;
            let pixmap = c.generate_id().ok()?;
            c.create_pixmap(1, pixmap, x.root, 1, 1).ok()?;
            let cursor = c.generate_id().ok()?;
            c.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0).ok()?;
            let _ = c.free_pixmap(pixmap);
            Some(cursor)
        })
    }
}

pub mod ui {
    use super::*;
    use ksni::blocking::TrayMethods;

    static TRAY: Mutex<Option<ksni::blocking::Handle<Tray>>> = Mutex::new(None);
    /// Updates go to a thread of their own: the blocking handle runs a runtime of its own,
    /// which panics when called from one of the app's tokio workers.
    static UPDATES: Mutex<Option<std::sync::mpsc::Sender<Box<dyn FnOnce(&mut Tray) + Send>>>> = Mutex::new(None);

    /// The menu last set: the app sets the first one before there is a tray.
    static MENU: Mutex<Vec<MenuEntry>> = Mutex::new(Vec::new());

    struct Tray {
        delegate: Arc<dyn Delegate>,
        menu: Vec<MenuEntry>,
        tooltip: String,
    }

    impl ksni::Tray for Tray {
        fn id(&self) -> String {
            "kvm".into()
        }

        fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
            tracing::warn!("no tray icon until a StatusNotifierItem host runs: {reason:?}");
            true
        }

        fn title(&self) -> String {
            "KVM".into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![icon()]
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip { title: self.tooltip.clone(), ..Default::default() }
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            self.menu.iter().map(build).collect()
        }
    }

    fn build(entry: &MenuEntry) -> ksni::MenuItem<Tray> {
        use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
        match entry {
            MenuEntry::Item { id, label, enabled, checked } => {
                let id = id.clone();
                // A shortcut follows a tab.
                let label = match label.split_once('\t') {
                    Some((label, shortcut)) => format!("{label} ({shortcut})"),
                    None => label.clone(),
                };
                let activate = Box::new(move |t: &mut Tray| t.delegate.menu(&id));
                match checked {
                    Some(checked) => {
                        CheckmarkItem { label, enabled: *enabled, checked: *checked, activate, ..Default::default() }.into()
                    }
                    None => StandardItem { label, enabled: *enabled, activate, ..Default::default() }.into(),
                }
            }
            MenuEntry::Submenu { label, children } => SubMenu {
                label: label.clone(),
                enabled: !children.is_empty(),
                submenu: children.iter().map(build).collect(),
                ..Default::default()
            }
            .into(),
            MenuEntry::Separator => ksni::MenuItem::Separator,
        }
    }

    fn update(f: impl FnOnce(&mut Tray) + Send + 'static) {
        if let Some(updates) = UPDATES.lock().unwrap().as_ref() {
            let _ = updates.send(Box::new(f));
        }
    }

    pub fn set_menu(entries: Vec<MenuEntry>) {
        *MENU.lock().unwrap() = entries;
        update(|t| t.menu = MENU.lock().unwrap().clone());
    }

    pub fn set_tooltip(text: &str) {
        let text = text.to_string();
        update(|t| t.tooltip = text);
    }

    pub fn quit() {
        QUIT.store(true, Ordering::Release);
        if let Some(x) = X.get() {
            let event = ClientMessageEvent::new(32, x.window, x11rb::NONE, [0u32; 5]);
            let _ = x.conn.send_event(false, x.window, EventMask::NO_EVENT, event);
            let _ = x.conn.flush();
        }
    }

    /// Runs the X event loop on this thread until [`quit`].
    pub fn run(delegate: Arc<dyn Delegate>) -> anyhow::Result<()> {
        let x = x().ok_or_else(|| anyhow::anyhow!("no X11 display (Wayland sessions aren't supported yet)"))?;
        layout::restore_leftover();
        let _ = x.conn.randr_select_input(x.root, randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE);
        let _ = x.conn.flush();
        let tray = Tray { delegate: delegate.clone(), menu: MENU.lock().unwrap().clone(), tooltip: "KVM".into() };
        // Started at sign-in, this may be here before the desktop's panel: the icon then
        // appears with it.
        match tray.assume_sni_available(true).spawn() {
            Ok(handle) => {
                let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce(&mut Tray) + Send>>();
                let updater = handle.clone();
                std::thread::spawn(move || {
                    for f in rx {
                        updater.update(f);
                    }
                });
                *UPDATES.lock().unwrap() = Some(tx);
                update(|t| t.menu = MENU.lock().unwrap().clone()); // set meanwhile
                *TRAY.lock().unwrap() = Some(handle);
            }
            Err(err) => tracing::warn!("no tray: {err}"),
        }
        let to = delegate.clone();
        presence::watch_lock(Arc::new(move || to.screen_locked()));
        // How far the mouse moved here since it was last looked at.
        let mut moved: Option<(f64, f64)> = None;
        while !QUIT.load(Ordering::Acquire) {
            let event = match x.conn.poll_for_event()? {
                Some(event) => event,
                None => {
                    // Caught up: where all that movement has led.
                    if let Some((dx, dy)) = moved.take() {
                        watch_edges(x, &delegate, dx, dy);
                    }
                    x.conn.wait_for_event()?
                }
            };
            match event {
                Event::XinputRawMotion(e) if capture::is_remote() => {
                    for input in motion::remote(x, &e) {
                        delegate.input(input);
                    }
                }
                Event::XinputRawMotion(e) => {
                    let (dx, dy) = motion::local(x, &e);
                    let so_far = moved.get_or_insert((0.0, 0.0));
                    *so_far = (so_far.0 + dx, so_far.1 + dy);
                }
                Event::XinputDeviceChanged(_) => motion::forget(),
                Event::Error(err) => tracing::warn!("the X server refused something: {err:?}"),
                event => handle(x, &delegate, event),
            }
        }
        UPDATES.lock().unwrap().take();
        if let Some(handle) = TRAY.lock().unwrap().take() {
            handle.shutdown().wait();
        }
        Ok(())
    }

    /// The mouse moved here: past a side that leads to another computer?
    fn watch_edges(x: &X, delegate: &Arc<dyn Delegate>, dx: f64, dy: f64) {
        const BUTTONS: u16 = 0x1F00;
        if capture::is_remote() {
            return;
        }
        let Some((px, py, held)) = pointer(x) else { return };
        let busy = held & (BUTTONS | RELEVANT) != 0;
        let to = EDGES.lock().unwrap().as_mut().and_then(|e| e.moved(px as i32, py as i32, dx, dy, busy));
        if let Some(to) = to {
            delegate.crossed(&to, px as i32, py as i32);
        }
    }

    /// The key that last came up, and when: a held key repeats as a release and a press at
    /// the same moment.
    static RELEASED: Mutex<(u8, u32)> = Mutex::new((0, 0));

    fn handle(x: &X, delegate: &Arc<dyn Delegate>, event: Event) {
        let remote = capture::is_remote();
        let send = |input: Input| delegate.input(input);
        match event {
            Event::KeyPress(e) | Event::KeyRelease(e) => {
                let down = matches!(event, Event::KeyPress(_));
                let code = e.detail.wrapping_sub(8);
                let hid = keymap::hid(code);
                let repeated = down && *RELEASED.lock().unwrap() == (e.detail, e.time);
                if !down {
                    *RELEASED.lock().unwrap() = (e.detail, e.time);
                }
                let held = u16::from(e.state) & RELEVANT;
                let pressed = HOTKEYS
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(h, _)| hid == Some(h.hid) && held == hotkey_mask(h))
                    .map(|(_, id)| id.clone());
                if let Some(id) = pressed {
                    if down && !repeated {
                        delegate.hotkey(&id);
                    }
                    return;
                }
                if !remote {
                    return;
                }
                if let Some(usage) = keymap::media_usage(code) {
                    send(Input::Consumer { usage, down });
                } else if let Some(hid) = hid {
                    send(Input::Key { hid, down });
                }
            }
            // Scrolling that came as such comes again as these clicks (emulated).
            Event::XinputButtonPress(ref e) | Event::XinputButtonRelease(ref e)
                if remote && !e.flags.contains(PointerEventFlags::POINTER_EMULATED) =>
            {
                button(delegate, e.detail, matches!(event, Event::XinputButtonPress(_)));
            }
            Event::ButtonPress(e) | Event::ButtonRelease(e) if remote => {
                button(delegate, e.detail as u32, matches!(event, Event::ButtonPress(_)));
            }
            // With raw events the pointer is only kept away from the edges and corners, which
            // do things on some desktops.
            Event::XinputMotion(e) if remote => {
                let (cx, cy) = center();
                let far = |at: i32, center: i16| ((at >> 16) - center as i32).abs() > 100;
                if far(e.root_x, cx) || far(e.root_y, cy) {
                    let _ = x.conn.warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, cx, cy);
                    let _ = x.conn.flush();
                }
            }
            Event::MotionNotify(e) if remote => {
                let (cx, cy) = center();
                let (dx, dy) = ((e.root_x - cx) as i64, (e.root_y - cy) as i64);
                if dx != 0 || dy != 0 {
                    send(Input::Motion { dx, dy });
                    let _ = x.conn.warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, cx, cy);
                    let _ = x.conn.flush();
                }
            }
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                find_center(x);
                delegate.displays_changed();
            }
            _ => {}
        }
    }

    /// A mouse button for the peer; the wheel's are 4 to 7.
    fn button(delegate: &Arc<dyn Delegate>, button: u32, down: bool) {
        delegate.input(match (button, down) {
            (1, _) => Input::Button { button: 0, down },
            (2, _) => Input::Button { button: 2, down },
            (3, _) => Input::Button { button: 1, down },
            (8, _) => Input::Button { button: 3, down },
            (9, _) => Input::Button { button: 4, down },
            (4, true) => Input::Wheel { dx: 0, dy: 1 },
            (5, true) => Input::Wheel { dx: 0, dy: -1 },
            (6, true) => Input::Wheel { dx: 1, dy: 0 },
            (7, true) => Input::Wheel { dx: -1, dy: 0 },
            _ => return,
        });
    }

    /// The app icon's look at 32x32, as ARGB32 in network byte order.
    fn icon() -> ksni::Icon {
        const N: i32 = 32;
        let mut data = Vec::with_capacity((N * N * 4) as usize);
        for py in 0..N {
            for px in 0..N {
                let (fx, fy) = (px as f32 + 0.5, py as f32 + 0.5);
                let inside = |l: f32, t: f32, r: f32, b: f32| fx >= l && fx <= r && fy >= t && fy <= b;
                let frame = |l: f32, t: f32, r: f32, b: f32| inside(l, t, r, b) && !inside(l + 2.0, t + 2.0, r - 2.0, b - 2.0);
                let corner = (fx.min(N as f32 - fx).min(7.0) - 7.0).powi(2) + (fy.min(N as f32 - fy).min(7.0) - 7.0).powi(2);
                if corner > 49.0 {
                    data.extend_from_slice(&[0, 0, 0, 0]);
                    continue;
                }
                let t = (fx + fy) / (2.0 * N as f32);
                let (r, g, b) = (255.0 - 71.0 * t, 181.0 - 122.0 * t, 71.0 + 143.0 * t);
                let front = frame(13.0, 12.0, 28.0, 23.0) || inside(19.5, 23.0, 21.5, 26.0) || inside(16.0, 25.5, 25.0, 27.5);
                let back = !inside(11.0, 10.0, 30.0, 25.0) && frame(4.0, 5.0, 19.0, 16.0);
                let px = if front || back { [255, 255, 255, 255] } else { [255, r as u8, g as u8, b as u8] };
                data.extend_from_slice(&px);
            }
        }
        ksni::Icon { width: N, height: N, data }
    }
}

/// GNOME's manual proxy setting (Settings > Network > Proxy), as a URL for HTTPS_PROXY.
/// Other desktops usually export HTTPS_PROXY themselves.
pub fn system_proxy() -> Option<String> {
    let get = |schema: &str, key: &str| -> Option<String> {
        let out = std::process::Command::new("gsettings").args(["get", schema, key]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().trim_matches('\'').to_string())
    };
    if get("org.gnome.system.proxy", "mode")? != "manual" {
        return None;
    }
    let host = get("org.gnome.system.proxy.https", "host").filter(|h| !h.is_empty())?;
    let port = get("org.gnome.system.proxy.https", "port").and_then(|p| p.parse::<u16>().ok()).unwrap_or(8080);
    Some(format!("http://{host}:{port}"))
}

/// Questions and notices through zenity or kdialog, whichever is installed. Blocking.
/// The text is shown as-is (it can hold a name another machine chose): zenity without
/// markup, and for kdialog and notifications, which guess, with no angle brackets.
pub mod dialog {
    use std::process::Command;

    fn no_tags(text: &str) -> String {
        text.replace('<', "‹").replace('>', "›")
    }

    pub fn ask(title: &str, text: &str) -> bool {
        let zenity = Command::new("zenity")
            .args(["--question", "--no-markup", "--title", title, "--text", text])
            .status();
        match zenity {
            Ok(status) => status.success(),
            Err(_) => Command::new("kdialog")
                .args(["--title", title, "--yesno", &no_tags(text)])
                .status()
                .is_ok_and(|s| s.success()),
        }
    }

    pub fn tell(title: &str, text: &str) {
        let zenity = Command::new("zenity").args(["--info", "--no-markup", "--title", title, "--text", text]).status();
        if zenity.is_err() {
            let _ = Command::new("notify-send").args([title, &no_tags(text)]).status();
        }
    }

    /// Something worth knowing that needs no answer. Doesn't block.
    pub fn note(title: &str, text: &str) {
        let _ = Command::new("notify-send").args([title, &no_tags(text)]).spawn();
    }

    /// None if cancelled.
    pub fn choose_folder(title: &str) -> Option<std::path::PathBuf> {
        let out = Command::new("zenity")
            .args(["--file-selection", "--directory", "--title", title])
            .output()
            .or_else(|_| Command::new("kdialog").args(["--getexistingdirectory", "."]).output())
            .ok()?;
        let path = String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string();
        (out.status.success() && !path.is_empty()).then(|| path.into())
    }

    /// A file chooser, several files at once; empty if cancelled.
    pub fn choose_files(title: &str) -> Vec<std::path::PathBuf> {
        let out = Command::new("zenity")
            .args(["--file-selection", "--multiple", "--separator=\n", "--title", title])
            .output()
            .or_else(|_| Command::new("kdialog").args(["--multiple", "--separate-output", "--getopenfilename", "."]).output());
        match out {
            Ok(o) if o.status.success() => {
                String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.is_empty()).map(Into::into).collect()
            }
            _ => Vec::new(),
        }
    }
}
