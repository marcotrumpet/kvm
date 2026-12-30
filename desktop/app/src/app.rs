//! The app: the links to the paired computers, switching control between them, replaying
//! their input, clipboard sharing and pairing (the tray menu is in [`crate::menu`]). Mirrors
//! the Mac app's Controller, and its RemoteHost for iPhones and iPads, which control this
//! computer on a link of their own.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use kvm_core::{EndpointId, Event, Link, Node, NodeEvent};
use kvm_platform::cursor::{CursorChange, CursorLook};
use kvm_platform::edges::{Arrangement, Rect};
use kvm_platform::screen::ScreenHost;
use kvm_platform::sound::{SoundPlayer, SystemSound};
use kvm_platform::video::{ScreenParams, display_list_json};
use kvm_platform::mic_feed::MicFeed;
use kvm_platform::microphone::Microphone;
use kvm_platform::viewer::{self, ViewerEvent};
use kvm_platform::{
    ClickWatch, Copied, CursorSource, Delegate, Injector, Input, capture, dialog, indicator, presence, screen, ui, updater,
};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::clipboard;
use crate::config::Config;

/// How long "Allow Pairing" stays on.
const PAIRING_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Local,
    /// This machine's input goes to that peer.
    Controlling(EndpointId),
    /// That peer's input is replayed here.
    Controlled(EndpointId),
}

/// A paired computer, and the link to it.
pub(crate) struct Peer {
    pub id: EndpointId,
    pub link: Link,
    state: Mutex<PeerState>,
}

/// How a paired computer is doing.
#[derive(Clone)]
pub(crate) struct PeerState {
    pub name: String,
    pub connected: bool,
    pub stalled: bool,
    pub latency_ms: Option<f64>,
    /// Its displays, as it last said.
    pub displays: Vec<PeerDisplay>,
    /// How control of it began this time.
    entry: Entry,
    /// It was being controlled when the link stalled: to go on once it recovers.
    resume: Option<Entry>,
}

/// How control of a peer began, which decides how it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Entry {
    /// With the shortcut or the menu: until it is used again.
    #[default]
    Hotkey,
    /// Past the side of this desktop: until the pointer comes back past the peer's.
    Edge,
    /// From its picture in the viewer: until the pointer is pushed out of it.
    Viewer,
}

/// One of a peer's displays, from its list.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub(crate) struct PeerDisplay {
    pub id: u32,
    pub name: String,
    pub main: bool,
    /// Where it is on the peer's desktop: x, y, width, height. Windows doesn't say.
    #[serde(default)]
    pub frame: Option<[f64; 4]>,
}

impl Peer {
    pub fn state(&self) -> PeerState {
        self.state.lock().unwrap().clone()
    }

    fn name(&self) -> String {
        self.state().name
    }

    fn set(&self, change: impl FnOnce(&mut PeerState)) {
        change(&mut self.state.lock().unwrap())
    }
}

/// Where a session comes from: a paired computer, or a remote control (iPhone, iPad).
#[derive(Clone)]
enum Source {
    Peer(Arc<Peer>),
    Remote,
}

/// Who this screen goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Viewer {
    Peer(EndpointId),
    Remote,
}

impl Source {
    fn viewer(&self) -> Viewer {
        match self {
            Source::Peer(peer) => Viewer::Peer(peer.id),
            Source::Remote => Viewer::Remote,
        }
    }
}

pub struct App {
    /// Itself, for callbacks that only get `&self` but start background work.
    pub(crate) me: Weak<App>,
    pub(crate) rt: Handle,
    pub(crate) node: Node,
    pub(crate) config_dir: PathBuf,
    pub(crate) config: Mutex<Config>,
    /// The paired computers, in the order they were paired.
    peers: Mutex<Vec<Arc<Peer>>>,
    /// Sessions from paired remote controls, while there are any.
    remotes: Mutex<Option<Arc<Link>>>,
    /// This screen, shared with a viewer: one at a time.
    screen: Mutex<Option<Share>>,
    /// This computer's microphone, going to the peer while controlling it (if wanted).
    microphone: Mutex<Option<Microphone>>,
    /// The controlling Mac's (or iPhone's) microphone, as this computer's "KVM Microphone"
    /// (Linux, with FFmpeg and pactl).
    mic_feed: Mutex<Option<MicFeed>>,
    pub(crate) state: Mutex<State>,
    injector: Injector,
    /// The remote control's clicks, to tell it about the ones into text fields.
    clicks: ClickWatch,
    /// When the peer last had this screen locked: that isn't passed back.
    locked_by_peer: Mutex<Option<Instant>>,
    /// What was received from the peer, to set on the clipboard thread.
    pub(crate) clipboard_in: std::sync::mpsc::Sender<ClipboardIn>,
    clipboard_rx: Mutex<Option<std::sync::mpsc::Receiver<ClipboardIn>>>,
    mac_keys: Mutex<MacKeys>,
    /// Counts display changes, to tell the peers once they settle.
    display_changes: AtomicU32,
    /// Counts changes of the viewer's size, the same way.
    viewer_changes: AtomicU32,
    /// Plays the viewed peer's sound, while there is any.
    sound: Mutex<Option<SoundPlayer>>,
    /// When a file last went or came.
    last_transfer: Mutex<Option<Instant>>,
    #[cfg(target_os = "linux")]
    pub(crate) settings: crate::settings::Window,
}

/// The link a viewer of this screen is at the other end of.
#[derive(Clone)]
enum ViewerLink {
    Peer(Arc<Peer>),
    Remote(Arc<Link>),
}

impl std::ops::Deref for ViewerLink {
    type Target = Link;

    fn deref(&self) -> &Link {
        match self {
            ViewerLink::Peer(peer) => &peer.link,
            ViewerLink::Remote(link) => link,
        }
    }
}

/// This screen, going to a viewer, with what goes along with the picture.
struct Share {
    host: ScreenHost,
    to: Viewer,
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
pub(crate) enum ClipboardIn {
    /// Not files.
    Contents(Copied),
    /// Files copied on the peer, coming into the clipboard cache as `transfer`.
    Files { transfer: u64, names: Vec<String> },
    /// All of a clipboard transfer's files are in the cache.
    Arrived(u64),
}

/// This screen locking so soon after the peer had it locked is that lock.
const LOCK_ECHO: Duration = Duration::from_secs(10);


/// `Confine`'s edges: every one.
const ALL_EDGES: u8 = 0x0F;
/// `Confine`'s display for all of them.
const WHOLE_DESKTOP: u32 = u32::MAX;

/// Menu entries, and the panel's button.
pub(crate) const TAKE_BACK: &str = "take-back:"; // and the peer's id
pub(crate) const TAKE_BACK_REMOTE: &str = "take-back-remote";

pub(crate) struct State {
    pub mode: Mode,
    /// KVM machines seen on this network.
    pub discovered: BTreeMap<EndpointId, String>,
    pub pairing_until: Option<Instant>,
    /// Pairing requested by us and waiting for the other machine's answer.
    pub asking: Option<EndpointId>,
    /// A remote control (named) is controlling this computer.
    pub remote_controlling: Option<String>,
    /// The peer whose screen is shown in the viewer.
    pub viewing: Option<EndpointId>,
    /// The picture size last asked of it.
    viewer_size: Option<(u32, u32)>,
    /// Which of its displays (0: the main one).
    pub viewer_display: u32,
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
                discovered: BTreeMap::new(),
                pairing_until: None,
                asking: None,
                remote_controlling: None,
                viewing: None,
                viewer_size: None,
                viewer_display: 0,
            }),
            config: Mutex::new(config),
            peers: Mutex::default(),
            remotes: Mutex::new(None),
            screen: Mutex::new(None),
            microphone: Mutex::new(None),
            mic_feed: Mutex::new(MicFeed::new()),
            injector: Injector::default(),
            clicks: ClickWatch::default(),
            locked_by_peer: Mutex::new(None),
            clipboard_in,
            clipboard_rx: Mutex::new(Some(clipboard_rx)),
            mac_keys: Mutex::default(),
            display_changes: AtomicU32::new(0),
            viewer_changes: AtomicU32::new(0),
            sound: Mutex::new(None),
            last_transfer: Mutex::new(None),
            #[cfg(target_os = "linux")]
            settings: Default::default(),
        })
    }

    /// Tells the input capture the paired computers' shortcuts.
    pub(crate) fn update_hotkeys(&self) {
        let config = self.config.lock().unwrap();
        capture::set_hotkeys(config.peers.iter().filter_map(|p| Some((p.hotkey?.into(), p.id.clone()))).collect());
    }

    /// Tells the input capture which connected computers are past the sides of this desktop.
    pub(crate) fn update_edges(&self) {
        let config = self.config.lock().unwrap().clone();
        let connected = |id: &str| self.peer_named(id).is_some_and(|p| p.state().connected);
        let sides = config.peers.iter().filter(|p| connected(&p.id)).filter_map(|p| Some((p.side()?, p.id.clone())));
        capture::set_edges(sides.collect());
    }

    /// How this desktop and the peer's are side by side, if they are.
    fn arrangement(&self, peer: &Peer) -> Option<Arrangement> {
        let (side, offset) = {
            let config = self.config.lock().unwrap();
            let saved = config.peer(&peer.id.to_string())?;
            (saved.side()?, saved.edge_offset.map(f64::from))
        };
        let rect = |[left, top, width, height]: [f64; 4]| Rect { left, top, width, height };
        let displays: Vec<_> = peer.state().displays.iter().filter_map(|d| Some((d.id, rect(d.frame?)))).collect();
        if displays.is_empty() {
            return None;
        }
        Some(Arrangement { side, offset, local: screen::displays().iter().map(Rect::from).collect(), peer: displays })
    }

    /// Connects to the paired computers and starts the background work.
    pub fn start(self: &Arc<Self>) {
        let paired = self.config.lock().unwrap().peers.clone();
        for peer in paired {
            match peer.id.parse() {
                Ok(id) => self.connect(id, peer.name.unwrap_or_else(|| "The other computer".into())),
                Err(_) => warn!("not a computer's id: {}", peer.id),
            }
        }
        self.update_hotkeys();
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

    pub(crate) fn peers(&self) -> Vec<Arc<Peer>> {
        self.peers.lock().unwrap().clone()
    }

    pub(crate) fn peer(&self, id: EndpointId) -> Option<Arc<Peer>> {
        self.peers.lock().unwrap().iter().find(|p| p.id == id).cloned()
    }

    /// The peer a menu entry or shortcut names.
    pub(crate) fn peer_named(&self, id: &str) -> Option<Arc<Peer>> {
        self.peer(id.parse().ok()?)
    }

    fn connect(self: &Arc<Self>, id: EndpointId, name: String) {
        if self.peer(id).is_some() {
            return;
        }
        let _rt = self.rt.enter();
        let (link, mut events) = self.node.link(id);
        let state = Mutex::new(PeerState {
            name,
            connected: false,
            stalled: false,
            latency_ms: None,
            displays: Vec::new(),
            entry: Entry::Hotkey,
            resume: None,
        });
        let peer = Arc::new(Peer { id, link, state });
        self.peers.lock().unwrap().push(peer.clone());
        let (app, peer) = (self.clone(), Arc::downgrade(&peer));
        self.rt.spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(peer) = peer.upgrade() else { return }; // unpaired
                app.event(&peer, event);
            }
        });
        info!("linking with {id}");
    }

    /// Accepts the paired remote controls (replacing the previous listener), or stops.
    pub(crate) fn listen_remotes(self: &Arc<Self>) {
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
        if self.screen_event(&event, &Source::Remote) {
            return;
        }
        let controlling = || self.state.lock().unwrap().remote_controlling.is_some();
        match event {
            Event::Connected { peer, name } => {
                info!("remote control {name} connected");
                if let Some(link) = self.remotes.lock().unwrap().clone() {
                    self.send_wake_address(&link);
                    self.send_displays(&link);
                }
                let mut config = self.config.lock().unwrap();
                let id = peer.to_string();
                if config.remotes.get(&id).is_some_and(|n| *n != name) && !name.is_empty() {
                    config.remotes.insert(id, name);
                    config.save(&self.config_dir);
                }
                drop(config);
                self.refresh(); // files can be sent to it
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
                self.stop_screen(Viewer::Remote);
                self.refresh();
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
            Event::Button { button, down } if controlling() => {
                self.injector.button(button, down);
                let link = self.remotes.lock().unwrap().clone().filter(|l| button == 0 && l.text_focus_wanted());
                if let Some(link) = link {
                    self.clicks.button(down, move |text| link.send_text_focus(text, false));
                }
            }
            Event::Consumer { usage, down } if controlling() => self.injector.consumer(usage, down),
            Event::Text(text) if controlling() => self.injector.text(&text),
            Event::PointerAbs { x, y, display } if controlling() => self.injector.warp(x, y, display),
            Event::Microphone(payload) if controlling() => self.feed_microphone(&payload),
            Event::Clipboard(payload) if self.config.lock().unwrap().share_clipboard => {
                if let Some(copied) = clipboard::decode_contents(&payload) {
                    let _ = self.clipboard_in.send(ClipboardIn::Contents(copied));
                }
            }
            event => file_notice(event, || self.remote_name()),
        }
    }

    /// The link to the connected remote control.
    pub(crate) fn connected_remote(&self) -> Option<Arc<Link>> {
        self.remotes.lock().unwrap().clone().filter(|l| l.is_connected())
    }

    /// The connected remote control's name.
    fn remote_name(&self) -> String {
        let peer = self.remotes.lock().unwrap().as_ref().and_then(|l| l.session()).map(|s| s.peer().to_string());
        let config = self.config.lock().unwrap();
        peer.and_then(|id| config.remotes.get(&id).cloned()).unwrap_or_else(|| "A remote control".into())
    }

    // MARK: Sharing this screen

    /// A viewer's request on a paired computer's link or a remote control's. Returns false
    /// for events that aren't about the screen.
    fn screen_event(&self, event: &Event, from: &Source) -> bool {
        let viewer = from.viewer();
        match event {
            Event::VideoRequested(p) => {
                let link = match from {
                    Source::Peer(peer) => ViewerLink::Peer(peer.clone()),
                    Source::Remote => match self.remotes.lock().unwrap().clone() {
                        Some(link) => ViewerLink::Remote(link),
                        None => return true,
                    },
                };
                if !screen::supported() {
                    warn!("the peer asked to view this screen: not supported here yet");
                    return true;
                }
                let mut current = self.screen.lock().unwrap();
                if let Some(other) = current.take_if(|share| share.to != viewer) {
                    let to = other.to;
                    drop(other); // stop another viewer's share first
                    if let Viewer::Peer(id) = to
                        && self.mode() != Mode::Controlled(id)
                        && let Some(peer) = self.peer(id)
                    {
                        peer.link.take_back(); // so it doesn't wait for more
                    }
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
                self.send_displays(&link);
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
                        *current = Some(Share { host: ScreenHost::start(params, sink, ready), to: viewer, cursor, sound });
                        info!("sharing this screen");
                    }
                }
                drop(current);
                self.refresh();
            }
            Event::VideoStopped => self.stop_screen(viewer),
            Event::KeyframeRequested => {
                if let Some(share) = self.screen.lock().unwrap().as_ref()
                    && share.to == viewer
                {
                    share.host.request_keyframe();
                }
            }
            Event::VideoBitrate(kbps) => {
                if let Some(share) = self.screen.lock().unwrap().as_ref()
                    && share.to == viewer
                {
                    share.host.set_bitrate(*kbps);
                }
            }
            _ => return false,
        }
        true
    }

    /// The pointer over `display`, for the viewer at the other end of `link` to draw.
    fn send_cursor(&self, link: &ViewerLink, display: u32) -> Option<CursorSource> {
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
    fn send_sound(&self, link: &ViewerLink) -> Option<SystemSound> {
        let link = link.clone();
        SystemSound::start(Arc::new(move |payload| link.send_audio(payload)))
    }

    // MARK: Viewing a peer's screen

    pub(crate) fn viewing(&self) -> Option<Arc<Peer>> {
        let id = self.state.lock().unwrap().viewing?;
        self.peer(id)
    }

    fn is_viewing(&self, peer: &Peer) -> bool {
        self.state.lock().unwrap().viewing == Some(peer.id)
    }

    /// Shows this peer's screen, or closes it if it is shown. One at a time.
    pub(crate) fn toggle_viewer(&self, peer: &Arc<Peer>) {
        let before = self.viewing();
        if let Some(before) = &before
            && before.id == peer.id
        {
            return viewer::close();
        }
        if let Some(before) = before {
            viewer::close();
            // Its window tells once it is gone; the next one opens after that.
            let Some(app) = self.me.upgrade() else { return };
            let peer = peer.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    if app.viewing().is_none_or(|p| p.id != before.id) && !viewer::is_open() {
                        return app.open_viewer(&peer);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            return;
        }
        self.open_viewer(peer);
    }

    fn open_viewer(&self, peer: &Peer) {
        let Some(app) = self.me.upgrade() else { return };
        {
            let mut s = self.state.lock().unwrap();
            (s.viewing, s.viewer_display) = (Some(peer.id), 0);
        }
        self.update_viewer();
        let handler: viewer::ViewerHandler = Arc::new(move |event| app.viewer_event(event));
        if let Some(size) = viewer::open(&format!("{}'s Screen", peer.name()), handler) {
            self.request_view(size, true);
        } else {
            self.state.lock().unwrap().viewing = None;
        }
        self.refresh();
    }

    /// Tells the viewer the settings that concern it.
    fn update_viewer(&self) {
        let (settings, view_only) = {
            let config = self.config.lock().unwrap();
            (config.viewer, config.view_only)
        };
        viewer::set_options(viewer::Options { hover: settings.hover && !view_only, keep_shape: self.fits_host() });
    }

    /// Whether the peer changes its resolution to the viewer's: only its main display's.
    fn fits_host(&self) -> bool {
        let main = self.state.lock().unwrap().viewer_display == 0;
        main && self.config.lock().unwrap().viewer.fit_host
    }

    /// The viewer's settings changed: the stream follows.
    pub(crate) fn viewer_settings_changed(&self) {
        self.update_viewer();
        if self.viewing().is_some()
            && let Some(size) = viewer::size()
        {
            self.request_view(size, true);
        }
        self.sound.lock().unwrap().take(); // starts again with what comes, if anything does
        self.refresh();
    }

    /// Shows another of the peer's displays (0: the main one).
    pub(crate) fn view_display(&self, display: u32) {
        let before = std::mem::replace(&mut self.state.lock().unwrap().viewer_display, display);
        if before != display {
            viewer::new_shape();
            viewer::reset_cursor();
            self.viewer_settings_changed();
        }
    }

    /// Asks the peer for a picture of `size` (the window's), unless it barely changed.
    fn request_view(&self, size: (u32, u32), force: bool) {
        let previous = self.state.lock().unwrap().viewer_size;
        let fits = self.fits_host();
        let settings = self.config.lock().unwrap().viewer;
        // Without matching it, as large as the peer has it.
        let size = if settings.match_window || fits { size } else { (3840, 2400) };
        let slack = if fits { 0.02 } else { 0.1 };
        let close = |a: u32, b: u32| (a as f64 / b.max(1) as f64 - 1.0).abs() < slack;
        if !force && previous.is_some_and(|(w, h)| close(size.0, w) && close(size.1, h)) {
            return;
        }
        self.state.lock().unwrap().viewer_size = Some(size);
        let Some(peer) = self.viewing() else { return };
        let (fps, bitrate_kbps, prefer) = settings.quality.params();
        let mut codecs = 0; // H.264 it always is
        if viewer::EXTRAS {
            codecs |= kvm_core::video::DRAWS_CURSOR;
        }
        if settings.hevc && viewer::decodes_hevc() {
            codecs |= kvm_core::video::CODEC_HEVC;
        }
        let params = kvm_core::VideoParams {
            max_width: size.0.min(3840) as u16,
            max_height: size.1.min(2400) as u16,
            fps,
            bitrate_kbps,
            prefer,
            display: self.state.lock().unwrap().viewer_display,
            fit_host: fits as u8,
            codecs,
            audio: settings.sound && viewer::EXTRAS,
            text_size: settings.text_size,
        };
        let _rt = self.rt.enter();
        peer.link.request_video(params);
    }

    fn viewer_event(&self, event: ViewerEvent) {
        match event {
            ViewerEvent::Closed => {
                let peer = self.viewing();
                {
                    let mut s = self.state.lock().unwrap();
                    s.viewing = None;
                    s.viewer_size = None;
                    s.viewer_display = 0;
                }
                self.sound.lock().unwrap().take();
                if let Some(peer) = peer {
                    let _rt = self.rt.enter();
                    peer.link.stop_video();
                }
                self.refresh();
            }
            ViewerEvent::Resized { .. } => {
                // Once it settles: with a fitted host, each size lays out its desktop anew.
                let change = self.viewer_changes.fetch_add(1, Ordering::AcqRel) + 1;
                let Some(app) = self.me.upgrade() else { return };
                self.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    if app.viewer_changes.load(Ordering::Acquire) == change
                        && let Some(size) = viewer::size()
                    {
                        app.request_view(size, false);
                    }
                });
            }
            ViewerEvent::Dropped(files) => {
                let Some(peer) = self.viewing() else { return };
                let _rt = self.rt.enter();
                if let Some(transfer) = peer.link.send_files(files.clone(), false) {
                    info!("sending {} dropped item(s), transfer {transfer}", files.len());
                }
            }
            ViewerEvent::Clicked { x, y } | ViewerEvent::Hovered { x, y } => {
                // Either takes control, with the peer's pointer where this one was.
                if self.config.lock().unwrap().view_only {
                    return;
                }
                let Some(peer) = self.viewing() else { return };
                if self.mode() != Mode::Controlling(peer.id) {
                    self.control(&peer);
                }
                if self.mode() == Mode::Controlling(peer.id) {
                    let _rt = self.rt.enter();
                    let display = self.state.lock().unwrap().viewer_display;
                    peer.set(|p| p.entry = Entry::Viewer);
                    peer.link.pointer_abs(x, y, display);
                    if viewer::EXTRAS {
                        peer.link.confine(display, ALL_EDGES);
                    }
                    viewer::pointer_jumped(x, y);
                }
            }
        }
    }

    fn stop_screen(&self, viewer: Viewer) {
        let stopped = {
            let mut current = self.screen.lock().unwrap();
            current.take_if(|share| share.to == viewer)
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

    /// Who this screen goes to, if anyone.
    pub(crate) fn shared_with(&self) -> Option<Viewer> {
        self.screen.lock().unwrap().as_ref().map(|share| share.to)
    }

    pub(crate) fn sharing(&self) -> bool {
        self.shared_with().is_some()
    }

    pub(crate) fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    // MARK: Control

    /// A peer's shortcut: control it, come back from it, or switch to it from another.
    pub(crate) fn toggle(&self, peer: &Arc<Peer>) {
        match self.mode() {
            Mode::Controlling(id) if id == peer.id => self.return_to_local(true),
            Mode::Controlling(_) => {
                if !peer.link.is_connected() {
                    self.return_to_local(true); // rather than stay on the other one
                }
                self.control(peer);
            }
            Mode::Local => self.control(peer),
            Mode::Controlled(_) => {} // the shortcut belongs to the computer in control
        }
    }

    /// Takes control of `peer`, from this computer or straight from another peer.
    /// Whether there was a way to.
    pub(crate) fn wake(&self, peer: &Peer) -> bool {
        let address = self.config.lock().unwrap().peer(&peer.id.to_string()).and_then(|p| p.wake_address);
        let sent = address.is_some_and(kvm_core::wake);
        if sent {
            info!("{} not connected: sent it a wake-on-LAN packet", peer.name());
        }
        sent
    }

    fn control(&self, peer: &Arc<Peer>) {
        if !peer.link.is_connected() {
            peer.link.retry_now();
            // Asleep, perhaps: it connects back once it is up.
            if !self.config.lock().unwrap().wake_peer || !self.wake(peer) {
                warn!("can't control {}: not connected", peer.name());
            }
            return;
        }
        let previous = {
            let mut s = self.state.lock().unwrap();
            let previous = s.mode;
            if matches!(previous, Mode::Controlled(_)) || previous == Mode::Controlling(peer.id) {
                return;
            }
            s.mode = Mode::Controlling(peer.id);
            previous
        };
        if let Mode::Controlling(id) = previous
            && let Some(old) = self.peer(id)
        {
            old.link.leave();
        }
        peer.set(|p| (p.entry, p.resume) = (Entry::Hotkey, None));
        peer.link.enter();
        if previous == Mode::Local {
            capture::set_remote(true);
        }
        info!("controlling {}", peer.name());
        self.refresh();
    }

    /// The pointer was pushed past the side that leads to `peer`, at this point.
    fn cross_to(&self, peer: &Arc<Peer>, x: i32, y: i32) {
        // A remote control (iPhone, iPad) moves this pointer: it stays here.
        if self.mode() != Mode::Local || self.state.lock().unwrap().remote_controlling.is_some() {
            return;
        }
        let Some(arrangement) = self.arrangement(peer) else {
            warn!("can't move across to {}: it hasn't said where its displays are", peer.name());
            return;
        };
        let Some((display, fx, fy)) = arrangement.entry(x as f64, y as f64) else { return };
        self.control(peer);
        if self.mode() == Mode::Controlling(peer.id) {
            peer.set(|p| p.entry = Entry::Edge);
            peer.link.pointer_abs(fx, fy, display);
            peer.link.confine(WHOLE_DESKTOP, arrangement.side.opposite().mask());
        }
    }

    /// The peer's pointer was pushed past the side of its desktop asked about.
    fn left_past_edge(&self, peer: &Arc<Peer>, edge: u8, display: u32, along: u16) {
        if self.mode() != Mode::Controlling(peer.id) {
            return;
        }
        let back = match peer.state().entry {
            Entry::Hotkey => return,
            Entry::Edge => self.arrangement(peer).and_then(|a| a.return_point(display, along)),
            Entry::Viewer => viewer::outside(edge, along),
        };
        self.return_from(peer.id, true);
        if let Some((x, y)) = back {
            capture::place_pointer(x, y);
        }
    }

    /// Goes on controlling a peer whose link had stalled, unless something else goes on now.
    fn resume_control(&self, peer: &Arc<Peer>, entry: Entry) {
        if self.mode() != Mode::Local || self.state.lock().unwrap().remote_controlling.is_some() {
            return;
        }
        info!("the link is back: controlling {} again", peer.name());
        self.control(peer);
        if entry == Entry::Edge
            && self.mode() == Mode::Controlling(peer.id)
            && let Some(arrangement) = self.arrangement(peer)
        {
            peer.set(|p| p.entry = Entry::Edge);
            peer.link.confine(WHOLE_DESKTOP, arrangement.side.opposite().mask());
        }
        if entry == Entry::Viewer && viewer::EXTRAS && self.mode() == Mode::Controlling(peer.id) && self.is_viewing(peer) {
            peer.set(|p| p.entry = Entry::Viewer);
            peer.link.confine(self.state.lock().unwrap().viewer_display, ALL_EDGES);
        }
    }

    pub(crate) fn return_to_local(&self, notify_peer: bool) {
        let Mode::Controlling(id) = self.mode() else { return };
        self.return_from(id, notify_peer);
    }

    /// Back to this computer, if it controls that peer.
    fn return_from(&self, id: EndpointId, notify_peer: bool) {
        {
            let mut s = self.state.lock().unwrap();
            if s.mode != Mode::Controlling(id) {
                return;
            }
            s.mode = Mode::Local;
        }
        viewer::disarm_hover();
        capture::set_remote(false);
        if notify_peer && let Some(peer) = self.peer(id) {
            peer.link.leave();
        }
        info!("back to this computer");
        self.refresh();
    }

    /// That peer stopped controlling this computer (or went away).
    fn release_control(&self, id: EndpointId) {
        let was = {
            let mut s = self.state.lock().unwrap();
            let was = s.mode == Mode::Controlled(id);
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
    fn send_wake_address(&self, link: &Link) {
        if let Some(mac) = presence::mac_address() {
            link.send_wake_address(mac);
        }
    }

    /// Where this computer's displays are, for the peer and the remote controls.
    fn send_displays(&self, link: &Link) {
        if !link.is_connected() {
            return;
        }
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

    fn event(&self, peer: &Arc<Peer>, event: Event) {
        self.note_transfer(&event);
        if self.screen_event(&event, &Source::Peer(peer.clone())) {
            return;
        }
        let controlled = || self.mode() == Mode::Controlled(peer.id);
        match event {
            Event::Connected { name, .. } => {
                info!("connected to {name}");
                self.send_wake_address(&peer.link);
                self.send_displays(&peer.link);
                peer.set(|p| (p.connected, p.stalled, p.name) = (true, false, name.clone()));
                let mut config = self.config.lock().unwrap();
                if let Some(saved) = config.peer_mut(&peer.id.to_string())
                    && saved.name.as_deref() != Some(&name)
                {
                    saved.name = Some(name);
                    config.save(&self.config_dir);
                }
                drop(config);
                if self.viewing().is_some_and(|p| p.id == peer.id)
                    && let Some(size) = viewer::size()
                {
                    self.request_view(size, true); // the viewer was open: resume the picture
                }
                self.update_edges();
                self.refresh();
            }
            Event::DisplayList(list) => match serde_json::from_slice(&list) {
                Ok(displays) => {
                    peer.set(|p| p.displays = displays);
                    if self.is_viewing(peer) {
                        // One that is gone: the peer shows its main one instead.
                        let mut s = self.state.lock().unwrap();
                        if peer.state().displays.iter().all(|d| d.id != s.viewer_display) {
                            s.viewer_display = 0;
                        }
                    }
                    self.refresh();
                }
                Err(err) => warn!("{}'s displays: {err}", peer.name()),
            },
            Event::EdgeExit { edge, along, display } => self.left_past_edge(peer, edge, display, along),
            Event::WakeAddress(mac) => {
                let mut config = self.config.lock().unwrap();
                let address = mac.try_into().ok();
                if let Some(p) = config.peer_mut(&peer.id.to_string())
                    && p.wake_address != address
                {
                    p.wake_address = address;
                    config.save(&self.config_dir);
                }
            }
            Event::Audio(payload) if self.is_viewing(peer) => {
                self.sound.lock().unwrap().get_or_insert_with(SoundPlayer::default).handle(&payload);
            }
            Event::Cursor { x, y, visible, shape, pending_dx, pending_dy } if self.is_viewing(peer) => {
                let controlling = self.mode() == Mode::Controlling(peer.id);
                viewer::cursor(x, y, visible, shape, (pending_dx, pending_dy), controlling);
            }
            Event::CursorImage(image) if self.is_viewing(peer) => viewer::cursor_look(CursorLook {
                shape: image.shape,
                hot_x: image.hot_x,
                hot_y: image.hot_y,
                width: image.width,
                height: image.height,
                display_width: image.display_width,
                display_height: image.display_height,
                png: image.png,
            }),
            Event::Disconnected { reason } => {
                info!("disconnected from {}: {reason}", peer.name());
                self.return_from(peer.id, false);
                self.release_control(peer.id);
                self.stop_screen(Viewer::Peer(peer.id));
                if self.is_viewing(peer) {
                    viewer::reset_cursor(); // it may come back without sending it
                    self.sound.lock().unwrap().take();
                }
                peer.set(|p| {
                    (p.connected, p.stalled, p.latency_ms, p.resume) = (false, false, None, None);
                    p.displays.clear();
                });
                self.update_edges();
                self.refresh();
            }
            Event::Stalled => {
                let resume = (self.mode() == Mode::Controlling(peer.id)).then(|| peer.state().entry);
                self.return_from(peer.id, false);
                self.release_control(peer.id);
                self.stop_screen(Viewer::Peer(peer.id));
                peer.set(|p| (p.stalled, p.resume) = (true, resume));
                self.refresh();
            }
            Event::Recovered => {
                let resume = peer.state().resume;
                peer.set(|p| (p.stalled, p.resume) = (false, None));
                if let Some(entry) = resume {
                    self.resume_control(peer, entry);
                }
                self.refresh();
            }
            Event::Latency(rtt) => {
                let ms = rtt.as_secs_f64() * 1000.0;
                peer.set(|p| p.latency_ms = Some(p.latency_ms.map_or(ms, |e| e * 0.9 + ms * 0.1)));
            }
            Event::Entered => {
                info!("{} took control", peer.name());
                self.return_to_local(true);
                let previous = {
                    let mut s = self.state.lock().unwrap();
                    std::mem::replace(&mut s.mode, Mode::Controlled(peer.id))
                };
                // One at a time: another one is told that its turn is over.
                if let Mode::Controlled(other) = previous
                    && other != peer.id
                    && let Some(other) = self.peer(other)
                {
                    other.link.take_back();
                    self.injector.end();
                }
                *self.mac_keys.lock().unwrap() = MacKeys::default();
                presence::wake_display();
                self.injector.begin();
                self.refresh();
            }
            Event::Left => {
                info!("{} released control", peer.name());
                self.release_control(peer.id);
            }
            Event::TakenBack => {
                info!("{} was taken back", peer.name());
                self.return_from(peer.id, false);
            }
            Event::Move { dx, dy } if controlled() => {
                if let Some(exit) = self.injector.motion(dx, dy) {
                    peer.link.edge_exit(exit.edge, exit.along, exit.display);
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
            Event::VideoFrame { payload, .. } if self.is_viewing(peer) => viewer::frame(payload),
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
                    // Our own lock isn't passed on then: do it here.
                    for other in self.peers().iter().filter(|p| p.id != peer.id && p.link.is_connected()) {
                        other.link.send_lock();
                    }
                }
            }
            event => file_notice(event, || peer.name()),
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
            config.add_peer(&id.to_string(), &name);
            config.save(&self.config_dir);
        }
        self.set_pairing_mode(false);
        self.connect(id, name);
        self.update_hotkeys();
        self.refresh();
    }

    pub(crate) fn unpair(&self, peer: &Arc<Peer>) {
        self.return_from(peer.id, true);
        self.release_control(peer.id);
        self.stop_screen(Viewer::Peer(peer.id));
        if self.viewing().is_some_and(|p| p.id == peer.id) {
            viewer::close();
        }
        self.peers.lock().unwrap().retain(|p| p.id != peer.id); // dropping the link closes the session
        {
            let mut config = self.config.lock().unwrap();
            let id = peer.id.to_string();
            config.peers.retain(|p| p.id != id);
            config.save(&self.config_dir);
        }
        self.update_hotkeys();
        self.update_edges();
        self.refresh();
    }

    pub(crate) fn set_pairing_mode(&self, on: bool) {
        let _rt = self.rt.enter();
        self.node.set_discoverable(on);
        self.state.lock().unwrap().pairing_until = on.then(|| Instant::now() + PAIRING_WINDOW);
        self.refresh();
    }

    /// Once a second: pairing mode times out; the tooltip shows the latency.
    fn second(&self) {
        let expired = self.state.lock().unwrap().pairing_until.is_some_and(|t| Instant::now() >= t);
        if expired {
            self.set_pairing_mode(false);
        }
        ui::set_tooltip(&self.status());
        #[cfg(target_os = "linux")]
        self.update_settings();
    }

    // MARK: Clipboard

    /// Sends what is copied here to the connected peers and remote controls, and sets what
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
            let peers: Vec<Arc<Peer>> = self.peers().into_iter().filter(|p| p.link.is_connected()).collect();
            let remotes = self.remotes.lock().unwrap().clone().filter(|l| l.is_connected());
            if peers.is_empty() && remotes.is_none() {
                continue;
            }
            let Some(copied) = board.read() else { continue };
            if !copied.files.is_empty() {
                for peer in peers {
                    self.share_copied_files(&peer.link, copied.files.clone());
                }
            } else if let Some(payload) = clipboard::encode_contents(&copied) {
                let _rt = self.rt.enter();
                for link in peers.iter().map(|p| &p.link).chain(remotes.as_deref()) {
                    link.send_clipboard(payload.clone());
                }
            }
        }
    }

    /// Files copied here: sent ahead into the peer's clipboard cache (up to a limit), then
    /// announced, so pasting there finds them.
    fn share_copied_files(&self, link: &Link, files: Vec<PathBuf>) {
        let limit = self.config.lock().unwrap().copied_files_limit;
        if limit == 0 {
            return;
        }
        let names: Vec<String> =
            files.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let bytes: u64 = files.iter().map(|p| size_of(p)).sum();
        let _rt = self.rt.enter();
        if bytes > limit {
            info!("copied files not shared: {bytes} bytes is over the limit");
            link.send_clipboard(clipboard::encode_files_too_large(&names, bytes));
            return;
        }
        if let Some(transfer) = link.send_files(files, true) {
            info!("sharing {} copied item(s), {bytes} bytes", names.len());
            link.send_clipboard(clipboard::encode_files(transfer, &names));
        }
    }

    // MARK: Microphone and panel

    /// The controller's microphone, while it controls this computer.
    fn feed_microphone(&self, payload: &[u8]) {
        if let Some(feed) = self.mic_feed.lock().unwrap().as_ref() {
            feed.handle(payload);
        }
    }

    /// Starts or stops sending the microphone (on while controlling the peer, if wanted),
    /// and silences the received one once nothing controls this computer.
    fn update_microphone(&self) {
        let controlled = matches!(self.mode(), Mode::Controlled(_)) || self.state.lock().unwrap().remote_controlling.is_some();
        if !controlled && let Some(feed) = self.mic_feed.lock().unwrap().as_ref() {
            feed.stop();
        }
        let want = self.config.lock().unwrap().send_microphone && matches!(self.mode(), Mode::Controlling(_));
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
                && let Mode::Controlling(id) = app.mode()
                && let Some(peer) = app.peer(id)
            {
                let _rt = app.rt.enter();
                peer.link.send_microphone(payload);
            }
        }));
        if current.is_some() {
            info!("microphone on");
        }
    }

    /// Who uses this computer, on screen with a way to end it.
    fn update_indicator(&self) {
        let what = |controlling: bool, viewing: bool| match (controlling, viewing) {
            (true, true) => Some("is controlling and viewing this computer"),
            (true, false) => Some("is controlling this computer"),
            (false, true) => Some("is viewing this screen"),
            (false, false) => None,
        };
        let (mode, viewer) = (self.mode(), self.shared_with());
        let remote = self.state.lock().unwrap().remote_controlling.is_some();
        let mut users: Vec<(String, String, Option<&str>)> = self
            .peers()
            .iter()
            .map(|p| {
                let using = what(mode == Mode::Controlled(p.id), viewer == Some(Viewer::Peer(p.id)));
                (format!("{TAKE_BACK}{}", p.id), p.name(), using)
            })
            .collect();
        users.push((TAKE_BACK_REMOTE.into(), self.remote_name(), what(remote, viewer == Some(Viewer::Remote))));
        if !self.config.lock().unwrap().show_indicator {
            users.clear();
        }
        let notices = users
            .into_iter()
            .filter_map(|(id, name, what)| Some(indicator::Notice { id, text: format!("{name} {}", what?) }))
            .collect();
        let me = self.me.clone();
        indicator::show(notices, Arc::new(move |id| {
            if let Some(app) = me.upgrade() {
                app.menu(id);
            }
        }));
    }

    /// The user here wants this computer back from whoever uses it.
    pub(crate) fn take_back(&self, from: Viewer) {
        let _rt = self.rt.enter();
        let taken = match from {
            Viewer::Peer(id) => self.peer(id).is_some_and(|p| p.link.take_back()),
            Viewer::Remote => self.remotes.lock().unwrap().clone().is_some_and(|l| l.take_back()),
        };
        if taken {
            info!("took this computer back");
        }
    }

    /// Everything that shows the state follows it: the microphone, the panel, the menu.
    pub fn refresh(&self) {
        self.update_viewer();
        self.update_microphone();
        self.update_indicator();
        self.update_menu();
        #[cfg(target_os = "linux")]
        self.update_settings();
    }

    pub fn shutdown(&self) {
        self.return_to_local(true);
        if let Mode::Controlled(id) = self.mode() {
            self.release_control(id);
        }
        self.release_remote();
        self.screen.lock().unwrap().take();
        self.microphone.lock().unwrap().take();
        self.mic_feed.lock().unwrap().take(); // removes the KVM Microphone devices
        updater::stop();
    }
}

impl Delegate for App {
    fn input(&self, input: Input) {
        let Mode::Controlling(id) = self.mode() else { return };
        let Some(peer) = self.peer(id) else { return };
        let link = &peer.link;
        match input {
            Input::Motion { dx, dy } => {
                link.send_motion(dx, dy, 0, 0);
                if self.is_viewing(&peer) {
                    viewer::pointer_moved(dx, dy);
                }
            }
            Input::Scroll { dx, dy } => link.send_motion(0, 0, dx, dy),
            Input::Wheel { dx, dy } => link.send_wheel(dx, dy),
            Input::Key { hid, down } => link.send_key(self.swapped(hid), down),
            Input::Button { button, down } => link.send_button(button, down),
            Input::Consumer { usage, down } => link.send_consumer(usage, down),
        }
    }

    fn hotkey(&self, id: &str) {
        if let Some(peer) = self.peer_named(id) {
            self.toggle(&peer);
        }
    }

    fn crossed(&self, id: &str, x: i32, y: i32) {
        if let Some(peer) = self.peer_named(id) {
            self.cross_to(&peer, x, y);
        }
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
            app.update_edges();
            for peer in app.peers() {
                app.send_displays(&peer.link);
            }
            if let Some(link) = app.remotes.lock().unwrap().clone() {
                app.send_displays(&link);
            }
        });
    }

    fn screen_locked(&self) {
        if self.locked_by_peer.lock().unwrap().is_some_and(|t| t.elapsed() < LOCK_ECHO) {
            return;
        }
        if !self.config.lock().unwrap().lock_together {
            return;
        }
        let connected: Vec<Arc<Peer>> = self.peers().into_iter().filter(|p| p.link.is_connected()).collect();
        if !connected.is_empty() {
            info!("screen locked: locking the others too");
            self.return_to_local(true);
            for peer in connected {
                peer.link.send_lock();
            }
        }
    }

    fn menu(&self, id: &str) {
        self.chosen(id);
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

/// Tells of files sent on purpose (not those copied for pasting) that arrived, and of
/// transfers that failed. `from`: the sender's name.
fn file_notice(event: Event, from: impl FnOnce() -> String) {
    match event {
        Event::FileReceived { path, index, count, clipboard: false, .. } if index + 1 == count => {
            let from = from();
            std::thread::spawn(move || {
                let what = if count == 1 { "a file".to_string() } else { format!("{count} files") };
                if dialog::ask("KVM", &format!("{from} sent {what} to your Downloads folder. Show it?")) {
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
pub(crate) fn open(path: &std::path::Path) {
    let result = if cfg!(windows) {
        std::process::Command::new("explorer").arg(path).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(path).spawn()
    };
    if let Err(err) = result {
        warn!("opening {}: {err}", path.display());
    }
}
