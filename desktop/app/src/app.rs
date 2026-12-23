//! The app: the link to the paired computer, switching control, replaying the peer's input,
//! clipboard sharing, pairing and the tray menu. Mirrors the Mac app's Controller, and its
//! RemoteHost for iPhones and iPads, which control this computer on a link of their own.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use kvm_core::{EndpointId, Event, Link, Node, NodeEvent};
use kvm_platform::cursor::CursorChange;
use kvm_platform::screen::ScreenHost;
use kvm_platform::sound::SystemSound;
use kvm_platform::video::{ScreenParams, display_list_json};
use kvm_platform::mic_feed::MicFeed;
use kvm_platform::microphone::{self, Microphone};
use kvm_platform::viewer::{self, ViewerEvent};
use kvm_platform::{
    Copied, CursorSource, Delegate, Injector, Input, MenuEntry, capture, dialog, indicator, presence, screen, ui, updater,
};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::clipboard;
use crate::config::Config;

/// How long "Allow Pairing" stays on.
const PAIRING_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    /// This machine's input goes to the peer.
    Controlling,
    /// The peer's input is replayed here.
    Controlled,
}

pub struct App {
    /// Itself, for callbacks that only get `&self` but start background work.
    me: Weak<App>,
    rt: Handle,
    node: Node,
    config_dir: PathBuf,
    config: Mutex<Config>,
    link: Mutex<Option<Arc<Link>>>,
    /// Sessions from paired remote controls, while there are any.
    remotes: Mutex<Option<Arc<Link>>>,
    /// This screen, shared with a viewer: the paired computer's (false) or a remote's (true).
    screen: Mutex<Option<Share>>,
    /// This computer's microphone, going to the peer while controlling it (if wanted).
    microphone: Mutex<Option<Microphone>>,
    /// The controlling Mac's (or iPhone's) microphone, as this computer's "KVM Microphone"
    /// (Linux, with FFmpeg and pactl).
    mic_feed: Mutex<Option<MicFeed>>,
    state: Mutex<State>,
    injector: Injector,
    /// When the peer last had this screen locked: that isn't passed back.
    locked_by_peer: Mutex<Option<Instant>>,
    /// What was received from the peer, to set on the clipboard thread.
    clipboard_in: std::sync::mpsc::Sender<ClipboardIn>,
    clipboard_rx: Mutex<Option<std::sync::mpsc::Receiver<ClipboardIn>>>,
    mac_keys: Mutex<MacKeys>,
    /// Counts display changes, to tell the peers once they settle.
    display_changes: AtomicU32,
    /// When a file last went or came.
    last_transfer: Mutex<Option<Instant>>,
}

/// This screen, going to a viewer, with what goes along with the picture.
struct Share {
    host: ScreenHost,
    /// To a remote control, rather than the paired computer.
    remote: bool,
    /// The pointer, for a viewer that draws it itself.
    cursor: Option<CursorSource>,
    sound: Option<SystemSound>,
}

/// What the peer holds, for [`App::replay_key`].
#[derive(Default)]
struct MacKeys {
    /// Bit n is usage 0xE0 + n.
    modifiers: u8,
    /// The arrow taken as a shortcut, whose release isn't passed on.
    arrow: Option<u16>,
}

/// For the clipboard thread.
enum ClipboardIn {
    /// Not files.
    Contents(Copied),
    /// Files copied on the peer, coming into the clipboard cache as `transfer`.
    Files { transfer: u64, names: Vec<String> },
    /// All of a clipboard transfer's files are in the cache.
    Arrived(u64),
}

/// This screen locking so soon after the peer had it locked is that lock.
const LOCK_ECHO: Duration = Duration::from_secs(10);

/// Copied files above this aren't sent ahead (the Mac's default limit).
const CLIPBOARD_FILE_LIMIT: u64 = 500 * 1024 * 1024;

/// Menu entries, and the panel's button.
const TAKE_BACK: &str = "take-back";
const TAKE_BACK_REMOTE: &str = "take-back-remote";

struct State {
    mode: Mode,
    connected: bool,
    stalled: bool,
    peer_name: Option<String>,
    latency_ms: Option<f64>,
    /// KVM machines seen on this network.
    discovered: BTreeMap<EndpointId, String>,
    pairing_until: Option<Instant>,
    /// Pairing requested by us and waiting for the other machine's answer.
    asking: Option<EndpointId>,
    /// A remote control (named) is controlling this computer.
    remote_controlling: Option<String>,
    /// The picture size last asked of the peer for the viewer.
    viewer_size: Option<(u32, u32)>,
}

impl App {
    pub fn new(rt: Handle, node: Node, config_dir: PathBuf) -> Arc<App> {
        let config = Config::load(&config_dir);
        let (clipboard_in, clipboard_rx) = std::sync::mpsc::channel();
        Arc::new_cyclic(|me| App {
            me: me.clone(),
            rt,
            node,
            config_dir,
            state: Mutex::new(State {
                mode: Mode::Local,
                connected: false,
                stalled: false,
                peer_name: config.peer_name.clone(),
                latency_ms: None,
                discovered: BTreeMap::new(),
                pairing_until: None,
                asking: None,
                remote_controlling: None,
                viewer_size: None,
            }),
            config: Mutex::new(config),
            link: Mutex::new(None),
            remotes: Mutex::new(None),
            screen: Mutex::new(None),
            microphone: Mutex::new(None),
            mic_feed: Mutex::new(MicFeed::new()),
            injector: Injector::default(),
            locked_by_peer: Mutex::new(None),
            clipboard_in,
            clipboard_rx: Mutex::new(Some(clipboard_rx)),
            mac_keys: Mutex::default(),
            display_changes: AtomicU32::new(0),
            last_transfer: Mutex::new(None),
        })
    }

    pub fn hotkey(&self) -> kvm_platform::Hotkey {
        self.config.lock().unwrap().hotkey.into()
    }

    /// Connects to the paired computer and starts the background work.
    pub fn start(self: &Arc<Self>) {
        if let Some(peer) = self.peer_id() {
            self.connect(peer);
        }
        self.listen_remotes();
        let app = self.clone();
        if let Some(mut events) = self.node.events() {
            self.rt.spawn(async move {
                while let Some(event) = events.recv().await {
                    app.node_event(event);
                }
            });
        }
        let app = self.clone();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || app.clipboard_loop())
            .expect("clipboard thread");
        let app = self.clone();
        self.rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                app.second();
            }
        });
        self.refresh();
    }

    fn peer_id(&self) -> Option<EndpointId> {
        self.config.lock().unwrap().peer_id.as_deref().and_then(|s| s.parse().ok())
    }

    fn connect(self: &Arc<Self>, peer: EndpointId) {
        let _rt = self.rt.enter();
        let (link, mut events) = self.node.link(peer);
        let link = Arc::new(link);
        *self.link.lock().unwrap() = Some(link);
        let app = self.clone();
        self.rt.spawn(async move {
            while let Some(event) = events.recv().await {
                app.event(event);
            }
        });
        info!("linking with {peer}");
    }

    /// Accepts the paired remote controls (replacing the previous listener), or stops.
    fn listen_remotes(self: &Arc<Self>) {
        let allowed: std::collections::HashSet<EndpointId> =
            self.config.lock().unwrap().remotes.keys().filter_map(|id| id.parse().ok()).collect();
        if allowed.is_empty() {
            *self.remotes.lock().unwrap() = None;
            self.release_remote();
            return;
        }
        let _rt = self.rt.enter();
        let (link, mut events) = self.node.accept_remotes(allowed);
        *self.remotes.lock().unwrap() = Some(Arc::new(link));
        let app = self.clone();
        self.rt.spawn(async move {
            while let Some(event) = events.recv().await {
                app.remote_event(event);
            }
        });
    }

    fn release_remote(&self) {
        let was = self.state.lock().unwrap().remote_controlling.take();
        if was.is_some() {
            self.injector.end();
            self.refresh();
        }
    }

    /// A remote control's session: it only ever controls this computer.
    fn remote_event(&self, event: Event) {
        self.note_transfer(&event);
        if self.screen_event(&event, true) {
            return;
        }
        let controlling = || self.state.lock().unwrap().remote_controlling.is_some();
        match event {
            Event::Connected { peer, name } => {
                info!("remote control {name} connected");
                let link = self.remotes.lock().unwrap().clone();
                self.send_wake_address(&link);
                self.send_displays(link);
                let mut config = self.config.lock().unwrap();
                let id = peer.to_string();
                if config.remotes.get(&id).is_some_and(|n| *n != name) && !name.is_empty() {
                    config.remotes.insert(id, name);
                    config.save(&self.config_dir);
                }
            }
            Event::Entered => {
                let name = self.remote_name();
                info!("{name} took control");
                self.return_to_local(true);
                self.state.lock().unwrap().remote_controlling = Some(name);
                *self.mac_keys.lock().unwrap() = MacKeys::default();
                presence::wake_display();
                self.injector.begin();
                self.refresh();
            }
            Event::Left => self.release_remote(),
            Event::Stalled | Event::Disconnected { .. } | Event::TakenBack => {
                self.release_remote();
                self.stop_screen(true);
            }
            Event::Move { dx, dy } if controlling() => {
                if let Some(exit) = self.injector.motion(dx, dy)
                    && let Some(link) = self.remotes.lock().unwrap().as_ref()
                {
                    link.edge_exit(exit.edge, exit.along, exit.display);
                }
            }
            Event::Confine { display, edges } if controlling() => self.injector.confine(display, edges),
            Event::Gesture { kind, phase, value } if controlling() => self.injector.gesture(kind, phase, value),
            Event::Scroll { dx, dy } if controlling() => self.injector.scroll(dx, dy),
            Event::Wheel { dx, dy } if controlling() => self.injector.wheel(dx, dy),
            Event::Key { code, down } if controlling() => self.replay_key(code, down),
            Event::Button { button, down } if controlling() => self.injector.button(button, down),
            Event::Consumer { usage, down } if controlling() => self.injector.consumer(usage, down),
            Event::Text(text) if controlling() => self.injector.text(&text),
            Event::PointerAbs { x, y, display } if controlling() => self.injector.warp(x, y, display),
            Event::Microphone(payload) if controlling() => self.feed_microphone(&payload),
            Event::Clipboard(payload) if self.config.lock().unwrap().share_clipboard => {
                if let Some(copied) = clipboard::decode_contents(&payload) {
                    let _ = self.clipboard_in.send(ClipboardIn::Contents(copied));
                }
            }
            _ => {}
        }
    }

    /// The connected remote control's name.
    fn remote_name(&self) -> String {
        let peer = self.remotes.lock().unwrap().as_ref().and_then(|l| l.session()).map(|s| s.peer().to_string());
        let config = self.config.lock().unwrap();
        peer.and_then(|id| config.remotes.get(&id).cloned()).unwrap_or_else(|| "A remote control".into())
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().unwrap().clone()
    }

    // MARK: Sharing this screen

    /// A viewer's request on the paired computer's link (`remote` false) or a remote
    /// control's. Returns false for events that aren't about the screen.
    fn screen_event(&self, event: &Event, remote: bool) -> bool {
        match event {
            Event::VideoRequested(p) => {
                let link = if remote { self.remotes.lock().unwrap().clone() } else { self.link() };
                let Some(link) = link else { return true };
                if !screen::supported() {
                    warn!("the peer asked to view this screen: not supported here yet");
                    return true;
                }
                let mut current = self.screen.lock().unwrap();
                if current.as_ref().is_some_and(|share| share.remote != remote) {
                    *current = None; // stop another viewer's share first
                }
                // Asked again: from the start, so the viewer gets the pointer's look again.
                if let Some(share) = current.as_mut() {
                    share.cursor = None;
                }
                let cursor = if link.cursor_supported() { self.send_cursor(&link, p.display) } else { None };
                let sound = match current.as_mut().and_then(|share| share.sound.take()) {
                    _ if !p.audio => None,
                    Some(sound) => Some(sound),
                    None => self.send_sound(&link),
                };
                let params = ScreenParams {
                    max_width: p.max_width,
                    max_height: p.max_height,
                    fps: p.fps,
                    bitrate_kbps: p.bitrate_kbps,
                    display: p.display,
                    fit_host: p.fit_host,
                    text_size: p.text_size,
                    draw_cursor: cursor.is_none(),
                };
                self.send_displays(Some(link.clone()));
                match current.as_mut() {
                    Some(share) => {
                        share.host.update(params);
                        share.cursor = cursor;
                        share.sound = sound;
                    }
                    None => {
                        let ready = {
                            let link = link.clone();
                            Box::new(move || link.video_can_send())
                        };
                        let rt = self.rt.clone();
                        let sink = Box::new(move |payload: Vec<u8>, keyframe: bool| {
                            let _rt = rt.enter();
                            link.send_video_frame(payload, keyframe)
                        });
                        *current = Some(Share { host: ScreenHost::start(params, sink, ready), remote, cursor, sound });
                        info!("sharing this screen");
                    }
                }
                drop(current);
                self.refresh();
            }
            Event::VideoStopped => self.stop_screen(remote),
            Event::KeyframeRequested => {
                if let Some(share) = self.screen.lock().unwrap().as_ref()
                    && share.remote == remote
                {
                    share.host.request_keyframe();
                }
            }
            Event::VideoBitrate(kbps) => {
                if let Some(share) = self.screen.lock().unwrap().as_ref()
                    && share.remote == remote
                {
                    share.host.set_bitrate(*kbps);
                }
            }
            _ => return false,
        }
        true
    }

    /// The pointer over `display`, for the viewer at the other end of `link` to draw.
    fn send_cursor(&self, link: &Arc<Link>, display: u32) -> Option<CursorSource> {
        let (link, rt) = (link.clone(), self.rt.clone());
        CursorSource::start(display, Box::new(move |change| match change {
            CursorChange::Position { x, y, visible, shape } => link.send_cursor(x, y, visible, shape),
            CursorChange::Look(look) => {
                let _rt = rt.enter();
                link.send_cursor_image(kvm_core::protocol::CursorImage {
                    shape: look.shape,
                    hot_x: look.hot_x,
                    hot_y: look.hot_y,
                    width: look.width,
                    height: look.height,
                    display_width: look.display_width,
                    display_height: look.display_height,
                    png: look.png,
                });
                true
            }
        }))
    }

    /// What this computer plays, to the viewer at the other end of `link`.
    fn send_sound(&self, link: &Arc<Link>) -> Option<SystemSound> {
        let link = link.clone();
        SystemSound::start(Arc::new(move |payload| link.send_audio(payload)))
    }

    // MARK: Viewing the peer's screen

    fn open_viewer(&self) {
        let Some(app) = self.me.upgrade() else { return };
        let peer = self.state.lock().unwrap().peer_name.clone().unwrap_or_else(|| "The other computer".into());
        let handler: viewer::ViewerHandler = Arc::new(move |event| app.viewer_event(event));
        if let Some(size) = viewer::open(&format!("{peer}'s Screen"), handler) {
            self.request_view(size, true);
        }
        self.refresh();
    }

    /// Asks the peer for a picture of `size` (the window's), unless it barely changed.
    fn request_view(&self, size: (u32, u32), force: bool) {
        let previous = self.state.lock().unwrap().viewer_size;
        let close = |a: u32, b: u32| (a as f64 / b.max(1) as f64 - 1.0).abs() < 0.1;
        if !force && previous.is_some_and(|(w, h)| close(size.0, w) && close(size.1, h)) {
            return;
        }
        self.state.lock().unwrap().viewer_size = Some(size);
        let Some(link) = self.link() else { return };
        let params = kvm_core::VideoParams {
            max_width: size.0.min(3840) as u16,
            max_height: size.1.min(2400) as u16,
            fps: 60,
            bitrate_kbps: 40_000,
            prefer: 0,
            display: 0,
            fit_host: 0,
            codecs: 0, // H.264 only
            audio: false,
            text_size: 0,
        };
        let _rt = self.rt.enter();
        link.request_video(params);
    }

    fn viewer_event(&self, event: ViewerEvent) {
        match event {
            ViewerEvent::Closed => {
                self.state.lock().unwrap().viewer_size = None;
                if let Some(link) = self.link() {
                    let _rt = self.rt.enter();
                    link.stop_video();
                }
                self.refresh();
            }
            ViewerEvent::Resized { width, height } => self.request_view((width, height), false),
            ViewerEvent::Clicked { x, y } => {
                // Clicking the picture takes control, with the peer's pointer where it was clicked.
                if self.config.lock().unwrap().view_only {
                    return;
                }
                if self.mode() == Mode::Local {
                    self.control_peer();
                }
                if self.mode() == Mode::Controlling
                    && let Some(link) = self.link()
                {
                    let _rt = self.rt.enter();
                    link.pointer_abs(x, y, 0);
                }
            }
        }
    }

    fn stop_screen(&self, remote: bool) {
        let stopped = {
            let mut current = self.screen.lock().unwrap();
            if current.as_ref().is_some_and(|share| share.remote == remote) { current.take() } else { None }
        };
        if stopped.is_some() {
            drop(stopped); // joins the capture thread, outside the lock
            self.refresh();
        }
    }

    fn note_transfer(&self, event: &Event) {
        if matches!(event, Event::FileSendProgress { .. } | Event::FileReceiveProgress { .. } | Event::FileReceived { .. }) {
            *self.last_transfer.lock().unwrap() = Some(Instant::now());
        }
    }

    /// Someone would notice the app restarting for an update.
    #[cfg(target_os = "linux")]
    pub fn in_use(&self) -> bool {
        let transferring = self.last_transfer.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        let s = self.state.lock().unwrap();
        let busy = s.mode != Mode::Local || s.remote_controlling.is_some() || s.pairing_until.is_some() || s.asking.is_some();
        drop(s);
        busy || transferring || self.sharing() || viewer::is_open()
    }

    #[cfg(target_os = "linux")]
    pub fn auto_update(&self) -> bool {
        self.config.lock().unwrap().auto_update
    }

    fn sharing(&self) -> bool {
        self.screen.lock().unwrap().is_some()
    }

    fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    // MARK: Control

    fn toggle(&self) {
        match self.mode() {
            Mode::Local => self.control_peer(),
            Mode::Controlling => self.return_to_local(true),
            Mode::Controlled => {}
        }
    }

    fn control_peer(&self) {
        let Some(link) = self.link() else { return };
        if !link.is_connected() {
            link.retry_now();
            warn!("can't control the peer: not connected");
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            if s.mode != Mode::Local {
                return;
            }
            s.mode = Mode::Controlling;
        }
        link.enter();
        capture::set_remote(true);
        info!("controlling the peer");
        self.refresh();
    }

    fn return_to_local(&self, notify_peer: bool) {
        {
            let mut s = self.state.lock().unwrap();
            if s.mode != Mode::Controlling {
                return;
            }
            s.mode = Mode::Local;
        }
        capture::set_remote(false);
        if notify_peer && let Some(link) = self.link() {
            link.leave();
        }
        info!("back to this computer");
        self.refresh();
    }

    fn release_control(&self) {
        let was = {
            let mut s = self.state.lock().unwrap();
            let was = s.mode == Mode::Controlled;
            if was {
                s.mode = Mode::Local;
            }
            was
        };
        if was {
            self.injector.end();
            self.refresh();
        }
    }

    /// A key from the peer. Ctrl with an arrow is the Mac's shortcut for its overview and
    /// for moving between Spaces: done here as this desktop does it, where that's possible.
    fn replay_key(&self, code: u16, down: bool) {
        if !cfg!(target_os = "linux") || !self.config.lock().unwrap().swap_ctrl_cmd {
            return self.injector.key(self.swapped(code), down);
        }
        let mut mac = self.mac_keys.lock().unwrap();
        if (0xE0..=0xE7).contains(&code) {
            let bit = 1u8 << (code - 0xE0);
            if down { mac.modifiers |= bit } else { mac.modifiers &= !bit }
        }
        const CTRL: u8 = 1 << 0 | 1 << 4;
        let only_ctrl = mac.modifiers & CTRL != 0 && mac.modifiers & !CTRL == 0;
        if (0x4F..=0x52).contains(&code) {
            if down && only_ctrl {
                mac.arrow = Some(code);
                drop(mac);
                return self.injector.space_shortcut(code);
            }
            if !down && mac.arrow == Some(code) {
                mac.arrow = None;
                return;
            }
        }
        drop(mac);
        self.injector.key(self.swapped(code), down);
    }

    /// How to wake this computer over the network.
    fn send_wake_address(&self, link: &Option<Arc<Link>>) {
        if let (Some(link), Some(mac)) = (link, presence::mac_address()) {
            link.send_wake_address(mac);
        }
    }

    /// Where this computer's displays are, for the peer and the remote controls.
    fn send_displays(&self, link: Option<Arc<Link>>) {
        let Some(link) = link.filter(|l| l.is_connected()) else { return };
        let list = screen::displays();
        if !list.is_empty() {
            let _rt = self.rt.enter();
            link.send_display_list(display_list_json(&list, cfg!(target_os = "linux")));
        }
    }

    /// The Mac's Command keys act as Ctrl here and the other way round, if wanted.
    fn swapped(&self, hid: u16) -> u16 {
        if !self.config.lock().unwrap().swap_ctrl_cmd {
            return hid;
        }
        match hid {
            0xE0 => 0xE3,
            0xE3 => 0xE0,
            0xE4 => 0xE7,
            0xE7 => 0xE4,
            other => other,
        }
    }

    // MARK: Core events

    fn event(&self, event: Event) {
        self.note_transfer(&event);
        if self.screen_event(&event, false) {
            return;
        }
        let controlled = || self.mode() == Mode::Controlled;
        match event {
            Event::Connected { name, .. } => {
                info!("connected to {name}");
                self.send_wake_address(&self.link());
                self.send_displays(self.link());
                {
                    let mut s = self.state.lock().unwrap();
                    s.connected = true;
                    s.stalled = false;
                    s.peer_name = Some(name.clone());
                }
                let mut config = self.config.lock().unwrap();
                if config.peer_name.as_deref() != Some(&name) {
                    config.peer_name = Some(name);
                    config.save(&self.config_dir);
                }
                drop(config);
                if let Some(size) = viewer::size() {
                    self.request_view(size, true); // the viewer was open: resume the picture
                }
                self.refresh();
            }
            Event::Disconnected { reason } => {
                info!("disconnected: {reason}");
                self.return_to_local(false);
                self.release_control();
                self.stop_screen(false);
                {
                    let mut s = self.state.lock().unwrap();
                    s.connected = false;
                    s.latency_ms = None;
                }
                self.refresh();
            }
            Event::Stalled => {
                self.return_to_local(false);
                self.release_control();
                self.stop_screen(false);
                self.state.lock().unwrap().stalled = true;
                self.refresh();
            }
            Event::Recovered => {
                self.state.lock().unwrap().stalled = false;
                self.refresh();
            }
            Event::Latency(rtt) => {
                let ms = rtt.as_secs_f64() * 1000.0;
                let mut s = self.state.lock().unwrap();
                s.latency_ms = Some(s.latency_ms.map_or(ms, |e| e * 0.9 + ms * 0.1));
            }
            Event::Entered => {
                info!("the peer took control");
                self.return_to_local(true);
                self.state.lock().unwrap().mode = Mode::Controlled;
                *self.mac_keys.lock().unwrap() = MacKeys::default();
                presence::wake_display();
                self.injector.begin();
                self.refresh();
            }
            Event::Left => {
                info!("the peer released control");
                self.release_control();
            }
            Event::TakenBack => {
                info!("the peer took their computer back");
                self.return_to_local(false);
            }
            Event::Move { dx, dy } if controlled() => {
                if let Some(exit) = self.injector.motion(dx, dy)
                    && let Some(link) = self.link()
                {
                    link.edge_exit(exit.edge, exit.along, exit.display);
                }
            }
            Event::Confine { display, edges } if controlled() => self.injector.confine(display, edges),
            Event::Gesture { kind, phase, value } if controlled() => self.injector.gesture(kind, phase, value),
            Event::Scroll { dx, dy } if controlled() => self.injector.scroll(dx, dy),
            Event::Wheel { dx, dy } if controlled() => self.injector.wheel(dx, dy),
            Event::Key { code, down } if controlled() => self.replay_key(code, down),
            Event::Button { button, down } if controlled() => self.injector.button(button, down),
            Event::Consumer { usage, down } if controlled() => self.injector.consumer(usage, down),
            Event::Text(text) if controlled() => self.injector.text(&text),
            Event::PointerAbs { x, y, display } if controlled() => self.injector.warp(x, y, display),
            Event::Microphone(payload) if controlled() => self.feed_microphone(&payload),
            Event::VideoFrame { payload, .. } => viewer::frame(payload),
            Event::Clipboard(payload) => {
                if self.config.lock().unwrap().share_clipboard {
                    if let Some(notice) = clipboard::decode_files_too_large(&payload) {
                        dialog::note("KVM", &notice);
                    }
                    let message = match clipboard::decode_files(&payload) {
                        Some((transfer, names)) => Some(ClipboardIn::Files { transfer, names }),
                        None => clipboard::decode_contents(&payload).map(ClipboardIn::Contents),
                    };
                    if let Some(message) = message {
                        let _ = self.clipboard_in.send(message);
                    }
                }
            }
            Event::FileReceived { transfer, index, count, clipboard: true, .. } if index + 1 == count => {
                let _ = self.clipboard_in.send(ClipboardIn::Arrived(transfer));
            }
            Event::LockRequested => {
                if self.config.lock().unwrap().lock_together {
                    self.return_to_local(true); // nothing to control on a locked screen
                    *self.locked_by_peer.lock().unwrap() = Some(Instant::now());
                    self.injector.lock_screen();
                }
            }
            // Files copied on a Mac arrive for its clipboard (clipboard = true): not offered
            // for pasting here yet, so only files sent on purpose are announced.
            Event::FileReceived { path, index, count, clipboard: false, .. } if index + 1 == count => {
                let peer = self.state.lock().unwrap().peer_name.clone().unwrap_or_else(|| "The other computer".into());
                std::thread::spawn(move || {
                    let what = if count == 1 { "a file".to_string() } else { format!("{count} files") };
                    if dialog::ask("KVM", &format!("{peer} sent {what} to your Downloads folder. Show it?")) {
                        reveal(&path);
                    }
                });
            }
            Event::FileReceiveFailed { name, error, clipboard: false, .. } => {
                std::thread::spawn(move || dialog::tell("KVM", &format!("Receiving {name} failed: {error}")));
            }
            Event::FileSendDone { error: Some(error), .. } => {
                std::thread::spawn(move || dialog::tell("KVM", &format!("Sending failed: {error}")));
            }
            _ => {}
        }
    }

    fn node_event(self: &Arc<Self>, event: NodeEvent) {
        match event {
            NodeEvent::Discovered { id, name } => {
                self.state.lock().unwrap().discovered.insert(id, name);
                self.refresh();
            }
            NodeEvent::Expired { id } => {
                self.state.lock().unwrap().discovered.remove(&id);
                self.refresh();
            }
            NodeEvent::PairRequest { id, name, code, remote } => {
                #[cfg(target_os = "linux")]
                kvm_platform::qr::close(); // scanned: the question comes instead
                if remote {
                    let app = self.clone();
                    std::thread::spawn(move || {
                        let text = format!(
                            "{name} wants to control this computer as a remote (mouse, keyboard).\n\n\
                             Check that it shows this code: {}\n\nAllow it?",
                            spaced(&code)
                        );
                        let accepted = dialog::ask("KVM", &text);
                        let _rt = app.rt.enter();
                        if app.node.respond_pairing(id, accepted) && accepted {
                            info!("remote control {name} paired");
                            let mut config = app.config.lock().unwrap();
                            config.remotes.insert(id.to_string(), name);
                            config.save(&app.config_dir);
                            drop(config);
                            app.set_pairing_mode(false);
                            app.listen_remotes();
                            app.refresh();
                        }
                    });
                    return;
                }
                let app = self.clone();
                std::thread::spawn(move || {
                    let text = format!(
                        "{name} wants to pair with this computer, to share mouse, keyboard and clipboard.\n\n\
                         Check that it shows this code: {}\n\nAllow it?",
                        spaced(&code)
                    );
                    let accepted = dialog::ask("KVM", &text);
                    let _rt = app.rt.enter();
                    if app.node.respond_pairing(id, accepted) && accepted {
                        app.paired(id, name);
                    }
                });
            }
            NodeEvent::PairCode { id, code } => {
                if self.state.lock().unwrap().asking == Some(id) {
                    let text = format!("Check that the other computer shows this code: {}", spaced(&code));
                    std::thread::spawn(move || dialog::tell("KVM", &text));
                }
            }
            NodeEvent::PairResult { id, name, accepted, error } => {
                self.state.lock().unwrap().asking = None;
                if accepted {
                    self.paired(id, name);
                } else {
                    let text = match error {
                        Some(err) => format!("Couldn't pair: {err}"),
                        None => format!("{name} declined. Open KVM Settings on it and try again."),
                    };
                    std::thread::spawn(move || dialog::tell("KVM", &text));
                }
                self.refresh();
            }
        }
    }

    fn paired(self: &Arc<Self>, id: EndpointId, name: String) {
        info!("paired with {name} ({id})");
        {
            let mut config = self.config.lock().unwrap();
            config.peer_id = Some(id.to_string());
            config.peer_name = Some(name.clone());
            config.save(&self.config_dir);
        }
        self.state.lock().unwrap().peer_name = Some(name);
        self.set_pairing_mode(false);
        self.connect(id);
        self.refresh();
    }

    fn unpair(&self) {
        self.return_to_local(true);
        self.release_control();
        *self.link.lock().unwrap() = None; // dropping the link closes the session
        {
            let mut config = self.config.lock().unwrap();
            config.peer_id = None;
            config.peer_name = None;
            config.save(&self.config_dir);
        }
        let mut s = self.state.lock().unwrap();
        s.connected = false;
        s.peer_name = None;
        drop(s);
        self.refresh();
    }

    fn set_pairing_mode(&self, on: bool) {
        let _rt = self.rt.enter();
        self.node.set_discoverable(on);
        self.state.lock().unwrap().pairing_until = on.then(|| Instant::now() + PAIRING_WINDOW);
        #[cfg(target_os = "linux")]
        if !on {
            kvm_platform::qr::close();
        }
        self.refresh();
    }

    /// Once a second: pairing mode times out; the tooltip shows the latency.
    fn second(&self) {
        let expired = self.state.lock().unwrap().pairing_until.is_some_and(|t| Instant::now() >= t);
        if expired {
            self.set_pairing_mode(false);
        }
        ui::set_tooltip(&self.status());
    }

    // MARK: Clipboard

    /// Sends what is copied here to the connected peer and remote controls, and sets what
    /// arrives from them (which isn't passed on).
    fn clipboard_loop(&self) {
        let Some(incoming) = self.clipboard_rx.lock().unwrap().take() else { return };
        let mut board = match kvm_platform::clipboard::Clipboard::new() {
            Ok(board) => board,
            Err(err) => {
                warn!("no clipboard: {err}");
                return;
            }
        };
        let cache = crate::config::clipboard_dir();
        // Files copied on the peer: announced, and the transfers whose files are all here.
        let mut offered: Option<(u64, Vec<String>)> = None;
        let mut arrived = std::collections::HashSet::new();
        loop {
            while let Ok(message) = incoming.try_recv() {
                match message {
                    ClipboardIn::Contents(copied) => {
                        offered = None; // copied later than those files
                        board.set(&copied);
                    }
                    ClipboardIn::Files { transfer, names } => {
                        remove_cached_except(&cache, transfer);
                        offered = Some((transfer, names));
                    }
                    ClipboardIn::Arrived(transfer) => {
                        arrived.insert(transfer);
                    }
                }
                if let Some((transfer, names)) = &offered
                    && arrived.contains(transfer)
                {
                    let files: Vec<PathBuf> = names.iter().map(|n| cache.join(transfer.to_string()).join(n)).collect();
                    info!("{} copied item(s) from the peer ready to paste", files.len());
                    board.set(&Copied { files, ..Default::default() });
                    offered = None;
                }
            }
            std::thread::sleep(Duration::from_millis(300));
            if !board.changed() || !self.config.lock().unwrap().share_clipboard {
                continue;
            }
            let peer = self.link().filter(|l| l.is_connected());
            let remotes = self.remotes.lock().unwrap().clone().filter(|l| l.is_connected());
            if peer.is_none() && remotes.is_none() {
                continue;
            }
            let Some(copied) = board.read() else { continue };
            if !copied.files.is_empty() {
                if let Some(link) = peer {
                    self.share_copied_files(&link, copied.files);
                }
            } else if let Some(payload) = clipboard::encode_contents(&copied) {
                let _rt = self.rt.enter();
                for link in [peer, remotes].into_iter().flatten() {
                    link.send_clipboard(payload.clone());
                }
            }
        }
    }

    /// Files copied here: sent ahead into the peer's clipboard cache (up to a limit), then
    /// announced, so pasting there finds them.
    fn share_copied_files(&self, link: &Link, files: Vec<PathBuf>) {
        let names: Vec<String> =
            files.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let bytes: u64 = files.iter().map(|p| size_of(p)).sum();
        let _rt = self.rt.enter();
        if bytes > CLIPBOARD_FILE_LIMIT {
            info!("copied files not shared: {bytes} bytes is over the limit");
            link.send_clipboard(clipboard::encode_files_too_large(&names, bytes));
            return;
        }
        if let Some(transfer) = link.send_files(files, true) {
            info!("sharing {} copied item(s), {bytes} bytes", names.len());
            link.send_clipboard(clipboard::encode_files(transfer, &names));
        }
    }

    // MARK: Tray

    fn status(&self) -> String {
        if self.peer_id().is_none() && self.config.lock().unwrap().remotes.is_empty() {
            return "KVM: not paired".into();
        }
        let sharing = if self.sharing() { ", sharing this screen" } else { "" };
        let s = self.state.lock().unwrap();
        if let Some(remote) = &s.remote_controlling {
            return format!("KVM: {remote} is controlling this computer{sharing}");
        }
        if self.peer_id().is_none() {
            return format!("KVM: ready for your iPhone or iPad{sharing}");
        }
        let peer = s.peer_name.clone().unwrap_or_else(|| "the other computer".into());
        match (s.connected, s.stalled, s.mode) {
            (false, _, _) => format!("KVM: connecting to {peer}…"),
            (true, true, _) => format!("KVM: connection to {peer} lost, waiting…"),
            (true, false, Mode::Controlling) => format!("KVM: controlling {peer}"),
            (true, false, Mode::Controlled) => format!("KVM: {peer} is controlling this computer{sharing}"),
            (true, false, Mode::Local) => match s.latency_ms {
                Some(ms) => format!("KVM: connected to {peer} ({ms:.0} ms){sharing}"),
                None => format!("KVM: connected to {peer}{sharing}"),
            },
        }
    }

    /// The controller's microphone, while it controls this computer.
    fn feed_microphone(&self, payload: &[u8]) {
        if let Some(feed) = self.mic_feed.lock().unwrap().as_ref() {
            feed.handle(payload);
        }
    }

    /// Starts or stops sending the microphone (on while controlling the peer, if wanted),
    /// and silences the received one once nothing controls this computer.
    fn update_microphone(&self) {
        let controlled = self.mode() == Mode::Controlled || self.state.lock().unwrap().remote_controlling.is_some();
        if !controlled && let Some(feed) = self.mic_feed.lock().unwrap().as_ref() {
            feed.stop();
        }
        let want = self.config.lock().unwrap().send_microphone && self.mode() == Mode::Controlling;
        let mut current = self.microphone.lock().unwrap();
        if !want {
            if current.take().is_some() {
                info!("microphone off");
            }
            return;
        }
        if current.is_some() {
            return;
        }
        let me = self.me.clone();
        *current = Microphone::start(Box::new(move |payload| {
            if let Some(app) = me.upgrade()
                && let Some(link) = app.link()
            {
                let _rt = app.rt.enter();
                link.send_microphone(payload);
            }
        }));
        if current.is_some() {
            info!("microphone on");
        }
    }

    /// Who uses this computer, on screen with a way to end it.
    fn update_indicator(&self) {
        let viewed_by_remote = self.screen.lock().unwrap().as_ref().map(|share| share.remote);
        let remote_name = self.remote_name();
        let s = self.state.lock().unwrap();
        let what = |controlling: bool, viewing: bool| match (controlling, viewing) {
            (true, true) => Some("is controlling and viewing this computer"),
            (true, false) => Some("is controlling this computer"),
            (false, true) => Some("is viewing this screen"),
            (false, false) => None,
        };
        let peer = s.peer_name.clone().unwrap_or_else(|| "The other computer".into());
        let notices = if self.config.lock().unwrap().show_indicator {
            [
                (TAKE_BACK, peer, what(s.mode == Mode::Controlled, viewed_by_remote == Some(false))),
                (TAKE_BACK_REMOTE, remote_name, what(s.remote_controlling.is_some(), viewed_by_remote == Some(true))),
            ]
            .into_iter()
            .filter_map(|(id, name, what)| Some(indicator::Notice { id: id.into(), text: format!("{name} {}", what?) }))
            .collect()
        } else {
            Vec::new()
        };
        drop(s);
        let me = self.me.clone();
        indicator::show(notices, Arc::new(move |id| {
            if let Some(app) = me.upgrade() {
                app.menu(id);
            }
        }));
    }

    /// The user here wants this computer back from the peer, or from a remote control.
    fn take_back(&self, remote: bool) {
        let link = if remote { self.remotes.lock().unwrap().clone() } else { self.link() };
        let _rt = self.rt.enter();
        if link.is_some_and(|l| l.take_back()) {
            info!("took this computer back");
        }
    }

    /// Rebuilds the tray menu from the current state (and follows it with the microphone).
    pub fn refresh(&self) {
        self.update_microphone();
        self.update_indicator();
        let config = self.config.lock().unwrap().clone();
        let status = self.status();
        let hotkey = kvm_platform::Hotkey::from(config.hotkey).label();
        let s = self.state.lock().unwrap();
        let peer = s.peer_name.clone().unwrap_or_else(|| "the other computer".into());
        let mut menu = vec![MenuEntry::disabled(status.trim_start_matches("KVM: ").to_string())];
        if config.peer_id.is_some() {
            menu.push(match s.mode {
                Mode::Controlling => MenuEntry::item("control", format!("Return to This Computer\t{hotkey}")),
                Mode::Controlled => MenuEntry::item(TAKE_BACK, format!("Take This Computer Back From {peer}")),
                Mode::Local => MenuEntry::Item {
                    id: "control".into(),
                    label: format!("Control {peer}\t{hotkey}"),
                    enabled: s.connected && !s.stalled,
                    checked: None,
                },
            });
        }
        if let Some(remote) = &s.remote_controlling {
            menu.push(MenuEntry::item(TAKE_BACK_REMOTE, format!("Take This Computer Back From {remote}")));
        }
        menu.push(MenuEntry::Separator);

        let mut machines: Vec<MenuEntry> = s
            .discovered
            .iter()
            .filter(|(id, _)| Some(id.to_string()) != config.peer_id)
            .map(|(id, name)| {
                let asking = s.asking == Some(*id);
                MenuEntry::Item {
                    id: format!("pair:{id}"),
                    label: if asking { format!("{name} (waiting for it to allow…)") } else { name.clone() },
                    enabled: s.asking.is_none(),
                    checked: None,
                }
            })
            .collect();
        if machines.is_empty() {
            machines.push(MenuEntry::disabled("None found: open KVM Settings on the Mac"));
        }
        menu.push(MenuEntry::Submenu { label: "Pair With".into(), children: machines });
        // Where mDNS is blocked (guest and office networks): pair by ID, through the clipboard.
        menu.push(MenuEntry::Submenu {
            label: "Pair Over the Internet".into(),
            children: vec![
                MenuEntry::item("copy-id", "Copy This Computer's ID"),
                MenuEntry::Item {
                    id: "pair-clipboard".into(),
                    label: "Pair With the ID on the Clipboard".into(),
                    enabled: s.asking.is_none(),
                    checked: None,
                },
            ],
        });
        menu.push(MenuEntry::check("pairing", "Allow Pairing (2 minutes)", s.pairing_until.is_some()));
        if config.peer_id.is_some() {
            menu.push(MenuEntry::item("unpair", format!("Unpair {peer}")));
        }
        let mut remotes = Vec::new();
        if cfg!(target_os = "linux") {
            remotes.push(MenuEntry::item("show-code", "Pair With a Code to Scan…"));
        }
        for (id, name) in &config.remotes {
            remotes.push(MenuEntry::item(&format!("remove-remote:{id}"), format!("Remove {name}")));
        }
        if config.remotes.is_empty() && !cfg!(target_os = "linux") {
            remotes.push(MenuEntry::disabled("None: Allow Pairing here, then on the iPhone or iPad"));
            remotes.push(MenuEntry::disabled("tap + > Enter Computer ID (Copy This Computer's ID)"));
        }
        menu.push(MenuEntry::Submenu { label: "iPhone and iPad".into(), children: remotes });
        drop(s);
        menu.push(MenuEntry::Separator);
        if config.peer_id.is_some() {
            let connected = self.state.lock().unwrap().connected;
            menu.push(MenuEntry::Item {
                id: "send-files".into(),
                label: format!("Send Files to {peer}…"),
                enabled: connected,
                checked: None,
            });
        }
        if config.peer_id.is_some() && viewer::supported() {
            let connected = self.state.lock().unwrap().connected;
            menu.push(if viewer::is_open() {
                MenuEntry::item("view", format!("Close {peer}'s Screen"))
            } else {
                MenuEntry::Item { id: "view".into(), label: format!("View {peer}'s Screen"), enabled: connected, checked: None }
            });
            menu.push(MenuEntry::check("view-only", "View Only (Clicking Doesn't Take Control)", config.view_only));
        }
        menu.push(MenuEntry::item("received", "Show Received Files"));
        if self.sharing() {
            menu.push(MenuEntry::item("stop-sharing", "Stop Sharing This Screen"));
        }
        menu.push(MenuEntry::check("clipboard", "Share Clipboard", config.share_clipboard));
        menu.push(MenuEntry::check("swap", "Mac's Command Key Is Ctrl", config.swap_ctrl_cmd));
        menu.push(MenuEntry::check("lock", "Lock Both Screens Together", config.lock_together));
        if cfg!(target_os = "linux") {
            menu.push(MenuEntry::check("indicator", "Show Who Is Using This Computer", config.show_indicator));
        }
        if microphone::supported() {
            menu.push(MenuEntry::check("microphone", "Send Microphone While Controlling", config.send_microphone));
        }
        if updater::available() {
            menu.push(MenuEntry::item("update", "Check for Updates…"));
            if cfg!(target_os = "linux") {
                menu.push(MenuEntry::check("auto-update", "Install Updates Automatically", config.auto_update));
            }
        }
        menu.push(MenuEntry::item("log", "Show Log"));
        menu.push(MenuEntry::Separator);
        menu.push(MenuEntry::item("quit", "Quit KVM"));
        ui::set_menu(menu);
        ui::set_tooltip(&status);
    }

    pub fn shutdown(&self) {
        self.return_to_local(true);
        self.release_control();
        self.release_remote();
        self.screen.lock().unwrap().take();
        self.microphone.lock().unwrap().take();
        self.mic_feed.lock().unwrap().take(); // removes the KVM Microphone devices
        updater::stop();
    }
}

/// What the code to scan holds (docs/protocol.md), as the Mac shows it.
#[cfg(any(target_os = "linux", test))]
fn pairing_link(id: &str, name: &str) -> String {
    let mut link = format!("kvm://pair?id={id}&name=");
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            link.push(b as char);
        } else {
            link.push_str(&format!("%{b:02X}"));
        }
    }
    link
}

impl Delegate for App {
    fn input(&self, input: Input) {
        if self.mode() != Mode::Controlling {
            return;
        }
        let Some(link) = self.link() else { return };
        match input {
            Input::Motion { dx, dy } => link.send_motion(dx, dy, 0, 0),
            Input::Scroll { dx, dy } => link.send_motion(0, 0, dx, dy),
            Input::Wheel { dx, dy } => link.send_wheel(dx, dy),
            Input::Key { hid, down } => link.send_key(self.swapped(hid), down),
            Input::Button { button, down } => link.send_button(button, down),
            Input::Consumer { usage, down } => link.send_consumer(usage, down),
        }
    }

    fn hotkey(&self) {
        self.toggle();
    }

    fn displays_changed(&self) {
        // One change makes several events: act once it settles.
        let change = self.display_changes.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(app) = self.me.upgrade() else { return };
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if app.display_changes.load(Ordering::Acquire) != change {
                return;
            }
            app.injector.displays_changed();
            app.send_displays(app.link());
            let remotes = app.remotes.lock().unwrap().clone();
            app.send_displays(remotes);
        });
    }

    fn screen_locked(&self) {
        if self.locked_by_peer.lock().unwrap().is_some_and(|t| t.elapsed() < LOCK_ECHO) {
            return;
        }
        let connected = self.state.lock().unwrap().connected;
        if connected && self.config.lock().unwrap().lock_together && let Some(link) = self.link() {
            info!("screen locked: locking the peer too");
            self.return_to_local(true);
            link.send_lock();
        }
    }

    fn menu(&self, id: &str) {
        match id {
            "control" => self.toggle(),
            "pairing" => {
                let on = self.state.lock().unwrap().pairing_until.is_none();
                self.set_pairing_mode(on);
            }
            #[cfg(target_os = "linux")]
            "show-code" => {
                self.set_pairing_mode(true);
                let name = crate::config::computer_name();
                kvm_platform::qr::show(&pairing_link(&self.node.id().to_string(), &name), "Pair an iPhone or iPad", &[
                    "Scan this with the Camera, or in the KVM app tap +",
                    "and Scan Pairing Code. Then allow it on this computer.",
                    "The code works for 2 minutes.",
                ]);
            }
            "unpair" => self.unpair(),
            "clipboard" | "swap" | "lock" | "view-only" | "microphone" | "indicator" | "auto-update" => {
                let mut config = self.config.lock().unwrap();
                let setting = match id {
                    "clipboard" => &mut config.share_clipboard,
                    "swap" => &mut config.swap_ctrl_cmd,
                    "view-only" => &mut config.view_only,
                    "microphone" => &mut config.send_microphone,
                    "indicator" => &mut config.show_indicator,
                    "auto-update" => &mut config.auto_update,
                    _ => &mut config.lock_together,
                };
                *setting = !*setting;
                config.save(&self.config_dir);
                #[cfg(target_os = "linux")]
                updater::set_automatic(config.auto_update);
                drop(config);
                self.refresh();
            }
            TAKE_BACK => self.take_back(false),
            TAKE_BACK_REMOTE => self.take_back(true),
            "update" => updater::check_now(),
            "send-files" => {
                if let Some(app) = self.me.upgrade() {
                    std::thread::spawn(move || {
                        let paths = dialog::choose_files("Send Files");
                        if paths.is_empty() {
                            return;
                        }
                        let _rt = app.rt.enter();
                        match app.link().and_then(|l| l.send_files(paths.clone(), false)) {
                            Some(transfer) => info!("sending {} item(s), transfer {transfer}", paths.len()),
                            None => dialog::tell("KVM", "Not connected to the other computer."),
                        }
                    });
                }
            }
            "received" => open(&crate::config::downloads_dir()),
            "view" => {
                if viewer::is_open() {
                    viewer::close();
                } else {
                    self.open_viewer();
                }
            }
            "stop-sharing" => {
                // Tells the viewer, which would otherwise wait for more.
                let remote = self.screen.lock().unwrap().as_ref().map(|share| share.remote);
                if let Some(remote) = remote {
                    self.take_back(remote);
                }
            }
            "copy-id" => {
                let _ = self.clipboard_in.send(ClipboardIn::Contents(Copied { text: Some(self.node.id().to_string()), ..Default::default() }));
            }
            "pair-clipboard" => {
                let text = kvm_platform::clipboard::Clipboard::new().ok().and_then(|mut c| c.text()).unwrap_or_default();
                let id = text.trim().to_lowercase();
                match id.parse::<EndpointId>() {
                    Ok(peer) if id.len() == 64 && peer != self.node.id() => {
                        let _rt = self.rt.enter();
                        self.state.lock().unwrap().asking = Some(peer);
                        self.node.request_pairing(peer, false);
                        self.refresh();
                        std::thread::spawn(|| {
                            dialog::tell("KVM", "Asked the other computer to pair. Allow it there (its KVM Settings must be open) and check that both show the same code.")
                        });
                    }
                    _ => {
                        std::thread::spawn(|| {
                            dialog::tell("KVM", "Copy the other computer's ID first: on a Mac, KVM Settings > Pair over the internet; here, Copy This Computer's ID.")
                        });
                    }
                }
            }
            "log" => open(&crate::config::log_dir().join("kvm.log")),
            "quit" => {
                #[cfg(target_os = "linux")]
                updater::dont_relaunch();
                ui::quit()
            }
            _ if id.starts_with("remove-remote:") => {
                let removed = id.trim_start_matches("remove-remote:");
                let mut config = self.config.lock().unwrap();
                config.remotes.remove(removed);
                config.save(&self.config_dir);
                drop(config);
                if let Some(app) = self.me.upgrade() {
                    app.listen_remotes(); // drops a session it had
                }
                self.refresh();
            }
            _ => {
                if let Some(peer) = id.strip_prefix("pair:").and_then(|s| s.parse::<EndpointId>().ok()) {
                    let _rt = self.rt.enter();
                    self.state.lock().unwrap().asking = Some(peer);
                    self.node.request_pairing(peer, false);
                    self.refresh();
                }
            }
        }
    }
}

fn spaced(code: &str) -> String {
    if code.len() == 6 { format!("{} {}", &code[..3], &code[3..]) } else { code.to_string() }
}

/// A file's size, or a folder's contents' (links not followed).
fn size_of(path: &std::path::Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if meta.is_dir() {
        std::fs::read_dir(path).map(|dir| dir.flatten().map(|e| size_of(&e.path())).sum()).unwrap_or(0)
    } else {
        meta.len()
    }
}

/// Drops cached files from earlier clipboard transfers.
fn remove_cached_except(cache: &std::path::Path, keep: u64) {
    let Ok(dir) = std::fs::read_dir(cache) else { return };
    for entry in dir.flatten() {
        if entry.file_name().to_string_lossy() != keep.to_string() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Shows a file in its folder.
fn reveal(path: &std::path::Path) {
    let result = if cfg!(windows) {
        std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()
    };
    if let Err(err) = result {
        warn!("showing {}: {err}", path.display());
    }
}

/// Opens a file with its default app.
fn open(path: &std::path::Path) {
    let result = if cfg!(windows) {
        std::process::Command::new("explorer").arg(path).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(path).spawn()
    };
    if let Err(err) = result {
        warn!("opening {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_code_to_scan_survives_any_name() {
        assert_eq!(super::pairing_link("ab12", "Studio di Zoë & co"), "kvm://pair?id=ab12&name=Studio%20di%20Zo%C3%AB%20%26%20co");
    }
}
