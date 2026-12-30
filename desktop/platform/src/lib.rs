//! The OS layer of the Windows and Linux (X11) app, kept free of the core so it can be
//! checked for every target from any machine. The app (`kvm-desktop`) implements
//! [`Delegate`] and drives [`Injector`], [`ui`] and [`clipboard`].

/// Input captured here while this machine controls the peer, in wire terms: USB HID
/// keyboard usages (page 0x07), consumer usages (page 0x0C), buttons 0 left, 1 right,
/// 2 middle, 3/4 back/forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Motion { dx: i64, dy: i64 },
    /// Smooth scrolling (touchpads), in pixels; positive y scrolls up, positive x left.
    Scroll { dx: i64, dy: i64 },
    /// Mouse wheel notches, same directions.
    Wheel { dx: i16, dy: i16 },
    Key { hid: u16, down: bool },
    Button { button: u8, down: bool },
    Consumer { usage: u16, down: bool },
}

/// The switching shortcut: modifiers plus one key (a HID usage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub hid: u16,
}

impl Hotkey {
    /// Ctrl+Alt+K.
    pub const DEFAULT: Hotkey = Hotkey { ctrl: true, alt: true, shift: false, meta: false, hid: 0x0E };

    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        for (on, name) in [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.meta, if cfg!(windows) { "Win" } else { "Super" })] {
            if on {
                parts.push(name.to_string());
            }
        }
        parts.push(key_name(self.hid));
        parts.join("+")
    }
}

fn key_name(hid: u16) -> String {
    match hid {
        0x04..=0x1D => ((b'A' + (hid - 0x04) as u8) as char).to_string(),
        0x1E..=0x26 => ((b'1' + (hid - 0x1E) as u8) as char).to_string(),
        0x27 => "0".into(),
        0x3A..=0x45 => format!("F{}", hid - 0x39),
        0x28..=0x38 => {
            let names = ["Enter", "Esc", "Backspace", "Tab", "Space", "-", "=", "[", "]", "\\", "#", ";", "'", "`", ",", ".", "/"];
            names[(hid - 0x28) as usize].into()
        }
        0x46..=0x52 => {
            let names = [
                "Print Screen", "Scroll Lock", "Pause", "Insert", "Home", "Page Up", "Delete", "End", "Page Down", "Right", "Left",
                "Down", "Up",
            ];
            names[(hid - 0x46) as usize].into()
        }
        _ => format!("key {hid:#04x}"),
    }
}

/// A tray menu entry. `id` comes back through [`Delegate::menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Item { id: String, label: String, enabled: bool, checked: Option<bool> },
    Submenu { label: String, children: Vec<MenuEntry> },
    Separator,
}

impl MenuEntry {
    pub fn item(id: &str, label: impl Into<String>) -> Self {
        MenuEntry::Item { id: id.into(), label: label.into(), enabled: true, checked: None }
    }

    pub fn disabled(label: impl Into<String>) -> Self {
        MenuEntry::Item { id: String::new(), label: label.into(), enabled: false, checked: None }
    }

    pub fn check(id: &str, label: impl Into<String>, checked: bool) -> Self {
        MenuEntry::Item { id: id.into(), label: label.into(), enabled: true, checked: Some(checked) }
    }
}

/// The app, as the OS layer sees it. Called on the UI thread, except `input`, which comes
/// from the input hooks (keep it quick: the OS waits for it).
pub trait Delegate: Send + Sync + 'static {
    /// Captured input, while [`capture::set_remote`] is on.
    fn input(&self, input: Input);
    /// A switching shortcut was pressed (it never reaches either machine): the one set with
    /// this id ([`capture::set_hotkeys`]).
    fn hotkey(&self, id: &str);
    fn menu(&self, id: &str);
    /// The pointer was pushed past the side of the desktop that leads to `id`
    /// ([`capture::set_edges`]), at this point.
    fn crossed(&self, _id: &str, _x: i32, _y: i32) {}
    /// The user locked this computer's screen.
    fn screen_locked(&self) {}
    /// Monitors were added, removed, moved or resized (may come several times for one change).
    fn displays_changed(&self) {}
}

/// What was copied, in every form it is shared in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copied {
    /// In the file manager. Alone.
    pub files: Vec<std::path::PathBuf>,
    pub text: Option<String>,
    pub html: Option<String>,
    pub png: Option<Vec<u8>>,
}

pub mod cursor;
pub mod edges;
pub mod pointer;
#[cfg(any(target_os = "linux", test))]
mod remote_cursor;
pub mod video;
mod viewer_event;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod raster;
/// What the Settings window ([`window`]) is made with.
#[cfg(target_os = "linux")]
pub use egui;

#[cfg(any(target_os = "linux", test))]
mod avcodec;
#[cfg(any(all(target_os = "linux", feature = "h264"), test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod ff_encoder;

#[cfg(any(all(any(windows, target_os = "linux"), feature = "opus"), test))]
mod mic_encoder;
#[cfg(all(any(windows, target_os = "linux"), feature = "opus"))]
pub mod microphone;
#[cfg(not(all(any(windows, target_os = "linux"), feature = "opus")))]
pub use unsupported::microphone;
#[cfg(all(target_os = "linux", feature = "opus"))]
pub use linux::sound;
#[cfg(not(all(target_os = "linux", feature = "opus")))]
pub use unsupported::sound;
#[cfg(target_os = "linux")]
pub mod mic_feed;
#[cfg(not(target_os = "linux"))]
pub use unsupported::mic_feed;

#[cfg(any(all(target_os = "linux", feature = "h264"), test))]
pub mod h264;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use unsupported::{ClickWatch, CursorSource, indicator, presence};
#[cfg(windows)]
pub use windows::{Injector, capture, clipboard, dialog, screen, system_proxy, ui, updater, viewer};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Injector, capture, clipboard, cursor::CursorSource, dialog, indicator, presence, qr, system_proxy, text_focus::ClickWatch, ui, updater, viewer, window};
#[cfg(all(target_os = "linux", feature = "h264"))]
pub use linux::screen;
#[cfg(all(target_os = "linux", not(feature = "h264")))]
pub use unsupported::screen;

/// Stand-ins: everything on macOS (it has its own app); screen sharing on Linux without the
/// h264 feature, sending the microphone without the opus feature, receiving it on Windows.
mod unsupported;
#[cfg(not(any(windows, target_os = "linux")))]
pub use unsupported::{ClickWatch, CursorSource, Injector, capture, clipboard, dialog, indicator, presence, screen, system_proxy, ui, updater, viewer};
