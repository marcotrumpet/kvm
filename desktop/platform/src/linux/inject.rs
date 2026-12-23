//! Replays the peer's input with XTest: absolute pointer positions, keys by keycode, text
//! through spare keycodes given the characters' keysyms.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask, KeyButMask, ModMask};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;

use super::{BUTTON_PRESS, BUTTON_RELEASE, KEY_PRESS, KEY_RELEASE, MOTION_NOTIFY, X, keymap, monitors, x};
use crate::pointer::{EdgeExit, Pointer};

/// Trackpad scrolling comes in pixels, but XTest only has wheel notches: one per this many.
const PIXELS_PER_NOTCH: i64 = 30;
/// One notch of Ctrl+wheel zoom per this much magnification (x 10000).
const ZOOM_PER_NOTCH: i32 = 1_000;
/// A spare keycode isn't given another character sooner than this after its last use: apps
/// look the character up when they get to the key, not when it is sent.
const REUSE_AFTER: Duration = Duration::from_millis(400);

const CTRL: u8 = 29;
const SHIFT: u8 = 42;
const ALT: u8 = 56;
const SUPER: u8 = 125;

#[derive(Default)]
pub struct Injector {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    pointer: Pointer,
    /// Held down by the peer: evdev codes and X buttons.
    keys: HashSet<u8>,
    buttons: HashSet<u8>,
    scroll: (i64, i64),
    zoom: i32,
    typing: Typing,
}

/// Keycodes the layout leaves empty, lent to characters being typed.
#[derive(Default)]
struct Typing {
    spare: Vec<(u8, Option<Instant>)>,
    chars: HashMap<u32, u8>,
}

fn fake(x: &X, kind: u8, detail: u8, px: i16, py: i16) {
    let _ = x.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, x.root, px, py, 0);
}

fn tap(x: &X, codes: &[u8]) {
    for &c in codes {
        fake(x, KEY_PRESS, c + 8, 0, 0);
    }
    for &c in codes.iter().rev() {
        fake(x, KEY_RELEASE, c + 8, 0, 0);
    }
}

fn click(x: &X, button: u8, times: u32) {
    for _ in 0..times.min(50) {
        fake(x, BUTTON_PRESS, button, 0, 0);
        fake(x, BUTTON_RELEASE, button, 0, 0);
    }
}

/// Notches; up and left positive. X: 4 up, 5 down, 6 left, 7 right.
fn notches(x: &X, dx: i64, dy: i64) {
    click(x, if dy > 0 { 4 } else { 5 }, dy.unsigned_abs() as u32);
    click(x, if dx > 0 { 6 } else { 7 }, dx.unsigned_abs() as u32);
}

fn move_to(x: &X, p: &Pointer) {
    fake(x, MOTION_NOTIFY, 0, p.x as i16, p.y as i16);
}

impl Injector {
    pub fn begin(&self) {
        let Some(x) = x() else { return };
        let at = x.conn.query_pointer(x.root).ok().and_then(|c| c.reply().ok());
        let (px, py) = at.map_or((0.0, 0.0), |p| (p.root_x as f64, p.root_y as f64));
        let mut s = self.state.lock().unwrap();
        s.pointer.begin(px, py, monitors::list(&x.conn, x.screen));
        s.scroll = (0, 0);
        s.zoom = 0;
    }

    /// Releases anything still held (the core already does; a second line of defense) and
    /// gives the spare keycodes back.
    pub fn end(&self) {
        let Some(x) = x() else { return };
        let mut s = self.state.lock().unwrap();
        for code in std::mem::take(&mut s.keys) {
            fake(x, KEY_RELEASE, code + 8, 0, 0);
        }
        for b in std::mem::take(&mut s.buttons) {
            fake(x, BUTTON_RELEASE, b, 0, 0);
        }
        s.pointer.confine(u32::MAX, 0);
        s.typing.give_back(x);
        let _ = x.conn.flush();
    }

    /// The monitors changed while controlled.
    pub fn displays_changed(&self) {
        let Some(x) = x() else { return };
        self.state.lock().unwrap().pointer.set_displays(monitors::list(&x.conn, x.screen));
    }

    /// Moves the pointer; reports a push past an edge the peer asked about.
    pub fn motion(&self, dx: i64, dy: i64) -> Option<EdgeExit> {
        let x = x()?;
        let mut s = self.state.lock().unwrap();
        let dragging = !s.buttons.is_empty();
        let exit = s.pointer.motion(dx, dy, dragging);
        move_to(x, &s.pointer);
        let _ = x.conn.flush();
        exit
    }

    pub fn confine(&self, display: u32, edges: u8) {
        self.state.lock().unwrap().pointer.confine(display, edges);
    }

    /// To a point on a display (an id from the display list; 0 the main one).
    pub fn warp(&self, fx: u16, fy: u16, display: u32) {
        let Some(x) = x() else { return };
        let mut s = self.state.lock().unwrap();
        s.pointer.warp(fx, fy, display);
        move_to(x, &s.pointer);
        let _ = x.conn.flush();
    }

    pub fn button(&self, button: u8, down: bool) {
        // Wire: 0 left, 1 right, 2 middle, 3 back, 4 forward. X: 1 left, 2 middle, 3 right, 8, 9.
        let b = match button {
            0 => 1,
            1 => 3,
            2 => 2,
            3 => 8,
            4 => 9,
            _ => return,
        };
        let Some(x) = x() else { return };
        let mut s = self.state.lock().unwrap();
        if down { s.buttons.insert(b) } else { s.buttons.remove(&b) };
        fake(x, if down { BUTTON_PRESS } else { BUTTON_RELEASE }, b, 0, 0);
        let _ = x.conn.flush();
    }

    /// Mouse wheel notches; up and left positive.
    pub fn wheel(&self, dx: i16, dy: i16) {
        let Some(x) = x() else { return };
        notches(x, dx as i64, dy as i64);
        let _ = x.conn.flush();
    }

    /// Pixels, as notches; remainders carry over.
    pub fn scroll(&self, dx: i64, dy: i64) {
        let Some(x) = x() else { return };
        let mut s = self.state.lock().unwrap();
        let carry = |rest: &mut i64, d: i64| {
            if *rest != 0 && d != 0 && rest.signum() != d.signum() {
                *rest = 0; // turned round: respond at once
            }
            *rest += d;
            let n = *rest / PIXELS_PER_NOTCH;
            *rest -= n * PIXELS_PER_NOTCH;
            n
        };
        let (nx, ny) = (carry(&mut s.scroll.0, dx), carry(&mut s.scroll.1, dy));
        notches(x, nx, ny);
        let _ = x.conn.flush();
    }

    /// A trackpad gesture. Pinching zooms with Ctrl+wheel, which most apps know; X has
    /// nothing for rotation.
    pub fn gesture(&self, kind: u8, phase: u8, value: i32) {
        const MAGNIFY: u8 = 0;
        const BEGAN: u8 = 1;
        let Some(x) = x() else { return };
        if kind != MAGNIFY {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if phase == BEGAN {
            s.zoom = 0;
        }
        s.zoom = s.zoom.saturating_add(value);
        let n = s.zoom / ZOOM_PER_NOTCH;
        s.zoom -= n * ZOOM_PER_NOTCH;
        if n == 0 {
            return;
        }
        let press = !s.keys.contains(&CTRL);
        if press {
            fake(x, KEY_PRESS, CTRL + 8, 0, 0);
        }
        notches(x, 0, n as i64);
        if press {
            fake(x, KEY_RELEASE, CTRL + 8, 0, 0);
        }
        let _ = x.conn.flush();
    }

    pub fn key(&self, hid: u16, down: bool) {
        let (Some(x), Some(code)) = (x(), keymap::evdev(hid)) else { return };
        let mut s = self.state.lock().unwrap();
        // Held keys repeat by themselves here: the peer's own repeats would double them.
        let changed = if down { s.keys.insert(code) } else { s.keys.remove(&code) };
        if changed {
            fake(x, if down { KEY_PRESS } else { KEY_RELEASE }, code + 8, 0, 0);
            let _ = x.conn.flush();
        }
    }

    pub fn consumer(&self, usage: u16, down: bool) {
        let Some(x) = x() else { return };
        if let Some(code) = keymap::media_evdev(usage) {
            fake(x, if down { KEY_PRESS } else { KEY_RELEASE }, code + 8, 0, 0);
        } else if down && let Some(codes) = system_shortcut(usage, &desktop_name()) {
            tap(x, codes);
        }
        let _ = x.conn.flush();
    }

    /// The Mac's shortcuts for its overview and Spaces (Ctrl with an arrow), done here:
    /// `right`/`left` the next workspace, up and down the overview.
    pub fn space_shortcut(&self, hid: u16) {
        let Some(x) = x() else { return };
        {
            // The peer holds a modifier for it: another key keeps its release from counting
            // as a tap, which opens the menu on many desktops.
            let s = self.state.lock().unwrap();
            if s.keys.contains(&SUPER) || s.keys.contains(&126) {
                tap(x, &[CTRL]);
            }
        }
        match hid {
            0x4F => switch_workspace(x, 1),
            0x50 => switch_workspace(x, -1),
            _ => {
                let held: Vec<u8> = {
                    let s = self.state.lock().unwrap();
                    s.keys.iter().copied().filter(|c| keymap::is_modifier(*c)).collect()
                };
                for &c in &held {
                    fake(x, KEY_RELEASE, c + 8, 0, 0);
                }
                if let Some(codes) = system_shortcut(0x29F, &desktop_name()) {
                    tap(x, codes);
                }
                for &c in &held {
                    fake(x, KEY_PRESS, c + 8, 0, 0);
                }
                if held.contains(&SUPER) || held.contains(&126) {
                    tap(x, &[CTRL]);
                }
            }
        }
        let _ = x.conn.flush();
    }

    /// Types text as-is, whatever the keyboard layout; line breaks and tabs as keys.
    pub fn text(&self, text: &str) {
        let Some(x) = x() else { return };
        let mut s = self.state.lock().unwrap();
        // Programs capitalize whatever a key gives while Caps Lock is on: off meanwhile.
        let caps = x.conn.query_pointer(x.root).ok().and_then(|c| c.reply().ok())
            .is_some_and(|p| u16::from(p.mask) & u16::from(KeyButMask::LOCK) != 0);
        if caps {
            set_caps_lock(x, false);
        }
        let mut last = '\0';
        for c in text.chars() {
            match c {
                '\n' if last == '\r' => {}
                '\n' | '\r' => tap(x, &[28]),
                '\t' => tap(x, &[15]),
                c if c.is_control() => {}
                c => {
                    if let Err(err) = s.typing.char(x, c) {
                        tracing::warn!("typing text: {err}");
                    }
                }
            }
            last = c;
        }
        if caps {
            set_caps_lock(x, true);
        }
        let _ = x.conn.flush();
    }

    pub fn lock_screen(&self) {
        super::presence::lock();
    }
}

fn set_caps_lock(x: &X, on: bool) {
    const CORE_KEYBOARD: u16 = 0x100;
    let lock = ModMask::LOCK;
    let _ = x.conn.xkb_use_extension(1, 0).map(|c| c.reply());
    let _ = x.conn.xkb_latch_lock_state(
        CORE_KEYBOARD, lock, if on { lock } else { ModMask::default() }, false, xkb::Group::M1, ModMask::default(), false, 0u16,
    );
}

fn keysym(c: char) -> u32 {
    match c as u32 {
        cp @ (0x20..=0x7E | 0xA0..=0xFF) => cp,
        cp => 0x0100_0000 | cp,
    }
}

impl Typing {
    fn char(&mut self, x: &X, c: char) -> anyhow::Result<()> {
        let sym = keysym(c);
        // Simple characters on their own keys, as some games and terminals expect.
        if let Some((code, shift)) = on_layout(x, sym)? {
            if shift {
                fake(x, KEY_PRESS, SHIFT + 8, 0, 0);
            }
            fake(x, KEY_PRESS, code, 0, 0);
            fake(x, KEY_RELEASE, code, 0, 0);
            if shift {
                fake(x, KEY_RELEASE, SHIFT + 8, 0, 0);
            }
            return Ok(());
        }
        let code = self.lend(x, sym)?;
        fake(x, KEY_PRESS, code, 0, 0);
        fake(x, KEY_RELEASE, code, 0, 0);
        Ok(())
    }

    /// The keycode for a character: the one it already has, or the least recently used.
    fn lend(&mut self, x: &X, sym: u32) -> anyhow::Result<u8> {
        if self.spare.is_empty() {
            self.spare = unused_keycodes(x)?.into_iter().map(|c| (c, None)).collect();
            anyhow::ensure!(!self.spare.is_empty(), "the keyboard layout has no free keycodes");
        }
        let i = match self.chars.get(&sym).and_then(|code| self.spare.iter().position(|s| s.0 == *code)) {
            Some(i) => i,
            None => {
                if let Some(wait) = self.spare[0].1.and_then(|t| REUSE_AFTER.checked_sub(t.elapsed())) {
                    x.conn.flush()?;
                    std::thread::sleep(wait);
                }
                let code = self.spare[0].0;
                self.chars.retain(|_, c| *c != code);
                // Twice: the same with Shift, and Caps Lock leaves it alone.
                x.conn.change_keyboard_mapping(1, code, 2, &[sym, sym])?.check()?;
                self.chars.insert(sym, code);
                0
            }
        };
        let mut used = self.spare.remove(i);
        used.1 = Some(Instant::now());
        self.spare.push(used);
        Ok(used.0)
    }

    fn give_back(&mut self, x: &X) {
        if self.chars.is_empty() {
            return;
        }
        // What was typed last may not have been read yet.
        if let Some(wait) = self.spare.last().and_then(|s| s.1).and_then(|t| REUSE_AFTER.checked_sub(t.elapsed())) {
            let _ = x.conn.flush();
            std::thread::sleep(wait);
        }
        for code in std::mem::take(&mut self.chars).into_values() {
            let _ = x.conn.change_keyboard_mapping(1, code, 1, &[0]);
        }
        self.spare.clear();
    }
}

fn unused_keycodes(x: &X) -> anyhow::Result<Vec<u8>> {
    let setup = x.conn.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let map = x.conn.get_keyboard_mapping(first, last - first + 1)?.reply()?;
    Ok(map
        .keysyms
        .chunks(map.keysyms_per_keycode as usize)
        .enumerate()
        .filter(|(_, syms)| syms.iter().all(|&s| s == 0))
        .map(|(i, _)| first + i as u8)
        .collect())
}

/// The key that types `sym` alone or with Shift in the current layout, if there is one and
/// nothing (Caps Lock, another layout, a held modifier) would make it type something else.
fn on_layout(x: &X, sym: u32) -> anyhow::Result<Option<(u8, bool)>> {
    if sym > 0x7E {
        return Ok(None);
    }
    let state = x.conn.query_pointer(x.root)?.reply()?.mask;
    let layout2 = 1 << 13 | 1 << 14;
    let altering = u16::from(KeyButMask::LOCK | KeyButMask::SHIFT | KeyButMask::MOD5) | layout2;
    if u16::from(state) & altering != 0 {
        return Ok(None);
    }
    let setup = x.conn.setup();
    let first = setup.min_keycode;
    let map = x.conn.get_keyboard_mapping(first, setup.max_keycode - first + 1)?.reply()?;
    let per = map.keysyms_per_keycode as usize;
    if per < 2 {
        return Ok(None);
    }
    let is_letter = |s: u32| (0x61..=0x7A).contains(&s);
    for (i, syms) in map.keysyms.chunks(per).enumerate() {
        let code = first + i as u8;
        // Only the main block: a digit from the keypad depends on Num Lock.
        if code > 66 && code != 94 {
            break;
        }
        // A letter key may list only its small letter.
        let shifted = if syms[1] == 0 && is_letter(syms[0]) { syms[0] - 0x20 } else { syms[1] };
        if syms[0] == sym {
            return Ok(Some((code, false)));
        }
        if shifted == sym {
            return Ok(Some((code, true)));
        }
    }
    Ok(None)
}

/// "GNOME", "KDE", "X-Cinnamon", ...
fn desktop_name() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase()
}

/// Mac system keys (consumer usages) as the desktop's own default shortcut, in evdev codes.
fn system_shortcut(usage: u16, desktop: &str) -> Option<&'static [u8]> {
    const F1: u8 = 59;
    const F2: u8 = 60;
    const F10: u8 = 68;
    const A: u8 = 30;
    const DOWN: u8 = 108;
    let is = |name: &str| desktop.contains(name);
    Some(match usage {
        // Mission Control: every window.
        0x29F if is("KDE") => &[CTRL, F10],
        0x29F if is("CINNAMON") => &[CTRL, ALT, DOWN],
        // Launchpad: the apps.
        0x2A2 if is("GNOME") => &[SUPER, A],
        0x2A2 if is("XFCE") || is("MATE") => &[ALT, F1],
        // Spotlight.
        0x221 if is("KDE") || is("XFCE") || is("MATE") => &[ALT, F2],
        0x29F | 0x2A2 | 0x221 => &[SUPER],
        _ => return None,
    })
}

/// Asks the window manager for the workspace `by` away (EWMH), staying at the ends.
fn switch_workspace(x: &X, by: i32) {
    let atom = |name: &str| Some(x.conn.intern_atom(true, name.as_bytes()).ok()?.reply().ok()?.atom).filter(|a| *a != 0);
    let number = |atom: u32| {
        let reply = x.conn.get_property(false, x.root, atom, 6u32, 0, 1).ok()?.reply().ok()?; // 6: CARDINAL
        reply.value32().and_then(|mut v| v.next())
    };
    let Some(current_atom) = atom("_NET_CURRENT_DESKTOP") else { return };
    let (Some(current), Some(count)) = (number(current_atom), atom("_NET_NUMBER_OF_DESKTOPS").and_then(number)) else {
        return;
    };
    let next = (current as i32 + by).clamp(0, count as i32 - 1) as u32;
    if next != current {
        let event = ClientMessageEvent::new(32, x.root, current_atom, [next, x11rb::CURRENT_TIME, 0, 0, 0]);
        let _ = x.conn.send_event(false, x.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, event);
    }
}
