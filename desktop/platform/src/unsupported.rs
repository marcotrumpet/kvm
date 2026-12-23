//! Stand-ins where there is no implementation yet (macOS has its own app), so the app
//! still builds and its logic can be checked anywhere.

#![allow(dead_code, unused_imports)]

#[derive(Default)]
pub struct Injector;

impl Injector {
    pub fn begin(&self) {}
    pub fn end(&self) {}
    pub fn motion(&self, _dx: i64, _dy: i64) -> Option<crate::pointer::EdgeExit> {
        None
    }
    pub fn confine(&self, _display: u32, _edges: u8) {}
    pub fn displays_changed(&self) {}
    pub fn gesture(&self, _kind: u8, _phase: u8, _value: i32) {}
    pub fn space_shortcut(&self, _hid: u16) {}
    pub fn warp(&self, _fx: u16, _fy: u16, _display: u32) {}
    pub fn button(&self, _button: u8, _down: bool) {}
    pub fn wheel(&self, _dx: i16, _dy: i16) {}
    pub fn scroll(&self, _dx: i64, _dy: i64) {}
    pub fn key(&self, _hid: u16, _down: bool) {}
    pub fn consumer(&self, _usage: u16, _down: bool) {}
    pub fn text(&self, _text: &str) {}
    pub fn lock_screen(&self) {}
}

/// Following the pointer for a viewer that draws it isn't done here: it is in the picture.
pub struct CursorSource;

impl CursorSource {
    pub fn start(_display: u32, _sink: crate::cursor::CursorSink) -> Option<CursorSource> {
        None
    }
}

/// Whether a click went into a text field isn't told here.
#[derive(Default)]
pub struct ClickWatch;

impl ClickWatch {
    pub fn button(&self, _down: bool, _tell: impl FnOnce(bool) + Send + 'static) {}
}

/// Saying who uses this computer is left to the tray.
pub mod indicator {
    use std::sync::Arc;

    pub struct Notice {
        pub id: String,
        pub text: String,
    }

    pub fn show(_notices: Vec<Notice>, _on_take_back: Arc<dyn Fn(&str) + Send + Sync>) {}
}

/// Waking the display, and over the network, isn't done here.
pub mod presence {
    pub fn wake_display() {}

    pub fn mac_address() -> Option<Vec<u8>> {
        None
    }
}

/// Sending this computer's sound isn't available here.
pub mod sound {
    use std::sync::Arc;

    pub fn supported() -> bool {
        false
    }

    pub struct SystemSound;

    impl SystemSound {
        pub fn start(_on_payload: Arc<dyn Fn(Vec<u8>) + Send + Sync>) -> Option<SystemSound> {
            None
        }
    }

    /// Nor playing the peer's.
    #[derive(Default)]
    pub struct SoundPlayer;

    impl SoundPlayer {
        pub fn handle(&mut self, _payload: &[u8]) {}
    }
}

pub fn system_proxy() -> Option<String> {
    None
}

/// Sharing this screen isn't available here yet.
pub mod screen {
    pub use crate::video::Display;
    use crate::video::ScreenParams;

    pub type FrameSink = Box<dyn FnMut(Vec<u8>, bool) -> bool + Send>;

    pub type ReadyCheck = Box<dyn Fn() -> bool + Send>;

    pub fn supported() -> bool {
        false
    }

    pub fn displays() -> Vec<Display> {
        Vec::new()
    }

    pub struct ScreenHost;

    impl ScreenHost {
        pub fn start(_params: ScreenParams, _sink: FrameSink, _ready: ReadyCheck) -> ScreenHost {
            ScreenHost
        }
        pub fn update(&self, _params: ScreenParams) {}
        pub fn set_bitrate(&self, _kbps: u32) {}
        pub fn request_keyframe(&self) {}
    }
}

/// Sending the microphone isn't available here.
pub mod microphone {
    pub fn supported() -> bool {
        false
    }

    pub struct Microphone;

    impl Microphone {
        pub fn start(_on_payload: Box<dyn FnMut(Vec<u8>) + Send>) -> Option<Microphone> {
            None
        }
    }
}

/// Receiving the Mac's microphone isn't available here.
pub mod mic_feed {
    pub struct MicFeed;

    impl MicFeed {
        pub fn new() -> Option<MicFeed> {
            None
        }
        pub fn handle(&self, _payload: &[u8]) {}
        pub fn stop(&self) {}
    }
}

/// Viewing the peer's screen isn't available here yet.
pub mod viewer {
    pub use super::viewer_extras::*;
    pub use crate::viewer_event::{Options, ViewerEvent, ViewerHandler};

    pub fn supported() -> bool {
        false
    }
    pub fn is_open() -> bool {
        false
    }
    pub fn open(_title: &str, _handler: ViewerHandler) -> Option<(u32, u32)> {
        None
    }
    pub fn size() -> Option<(u32, u32)> {
        None
    }
    pub fn frame(_payload: Vec<u8>) {}
    pub fn close() {}
}

/// What only the Linux viewer does so far: drawing the peer's pointer and playing its sound,
/// full screen, control on hover, dropping files.
pub mod viewer_extras {
    use crate::cursor::CursorLook;

    pub const EXTRAS: bool = false;
    pub fn decodes_hevc() -> bool {
        false
    }
    pub fn set_options(_options: crate::viewer_event::Options) {}
    pub fn new_shape() {}
    #[allow(clippy::too_many_arguments)]
    pub fn cursor(_x: u16, _y: u16, _visible: bool, _shape: u32, _pending: (i64, i64), _controlling: bool) {}
    pub fn cursor_look(_look: CursorLook) {}
    pub fn pointer_moved(_dx: i64, _dy: i64) {}
    pub fn pointer_jumped(_x: u16, _y: u16) {}
    pub fn reset_cursor() {}
    pub fn disarm_hover() {}
    pub fn toggle_full_screen() {}
    pub fn outside(_edge: u8, _along: u16) -> Option<(i32, i32)> {
        None
    }
}

pub mod capture {
    pub fn set_hotkeys(_hotkeys: Vec<(crate::Hotkey, String)>) {}
    pub fn set_remote(_on: bool) {}
    /// Moving the pointer across at the sides of the desktop isn't available here.
    pub const EDGES: bool = false;
    pub fn set_edges(_sides: Vec<(crate::edges::Side, String)>) {}
    pub fn place_pointer(_x: i32, _y: i32) {}
    pub fn is_remote() -> bool {
        false
    }
}

pub mod ui {
    use std::sync::Arc;

    pub fn set_menu(_entries: Vec<crate::MenuEntry>) {}
    pub fn set_tooltip(_text: &str) {}
    pub fn quit() {}
    pub fn run(_delegate: Arc<dyn crate::Delegate>) -> anyhow::Result<()> {
        anyhow::bail!("this platform has no desktop app here (use the Mac app on macOS)")
    }
}

pub mod clipboard {
    pub struct Clipboard;

    impl Clipboard {
        pub fn new() -> anyhow::Result<Self> {
            anyhow::bail!("no clipboard on this platform")
        }
        pub fn changed(&mut self) -> bool {
            false
        }
        pub fn read(&mut self) -> Option<crate::Copied> {
            None
        }
        pub fn text(&mut self) -> Option<String> {
            None
        }
        pub fn set(&mut self, _copied: &crate::Copied) {}
    }
}

pub mod dialog {
    pub fn ask(_title: &str, _text: &str) -> bool {
        false
    }
    pub fn tell(_title: &str, _text: &str) {}
    pub fn note(_title: &str, _text: &str) {}
    pub fn choose_files(_title: &str) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

pub mod updater {
    pub fn start(_feed_url: &str, _public_key: &str, _version: &str, _on_quit: extern "C" fn()) -> bool {
        false
    }
    pub fn available() -> bool {
        false
    }
    pub fn check_now() {}
    pub fn stop() {}
}
