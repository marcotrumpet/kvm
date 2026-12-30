//! The Settings window (Linux). It runs as a process of its own, this same executable with
//! [`ARGUMENT`], so nothing that goes wrong in it touches the connection: the app writes what
//! to show to its standard input, a JSON [`Message`] a line, and reads the entries chosen
//! from its standard output, each a JSON string for [`App::chosen`].

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use kvm_core::EndpointId;
use kvm_platform::edges::{Rect, Side, placed, snap};
use kvm_platform::egui::{self, Align, Color32, Layout, RichText, Sense, Stroke, StrokeKind, Ui, vec2};
use kvm_platform::window::{self, ACCENT, Content, Next};
use kvm_platform::{Hotkey, dialog, microphone, qr, updater, viewer};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::config::{COPIED_FILES_LIMITS, Config, HotkeyConfig, PeerConfig, Quality};

/// Makes the executable the Settings window.
pub const ARGUMENT: &str = "--settings";

#[derive(Serialize, Deserialize)]
enum Message {
    Show(Box<Snapshot>),
    Raise,
}

/// Everything the window shows.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Snapshot {
    version: String,
    /// This computer's.
    id: String,
    name: String,
    link: String,
    config: Config,
    received_dir: String,
    peers: Vec<PeerView>,
    /// KVM computers on this network that aren't paired, with their ids.
    discovered: Vec<(String, String)>,
    /// Waiting for this one to allow pairing.
    asking: Option<String>,
    /// Others can pair for this many seconds more.
    pairing: Option<u64>,
    /// The iPhone or iPad connected now.
    remote: Option<String>,
    /// This desktop's displays: x, y, width, height.
    displays: Vec<[f64; 4]>,
    hevc: bool,
    viewer: bool,
    microphone: bool,
    updates: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct PeerView {
    id: String,
    name: String,
    status: String,
    connected: bool,
    displays: Vec<[f64; 4]>,
}

/// The way to the window, while it is open.
#[derive(Default)]
pub struct Window(Mutex<Option<Open>>);

struct Open {
    process: u32,
    lines: Sender<Message>,
    last: Snapshot,
}

impl App {
    /// Opens the Settings window, or brings it to the front.
    pub(crate) fn open_settings(&self) {
        let first = self.snapshot();
        let mut window = self.settings.0.lock().unwrap();
        if let Some(open) = window.as_ref()
            && open.lines.send(Message::Raise).is_ok()
        {
            return;
        }
        match self.start_settings(first) {
            Ok(open) => *window = Some(open),
            Err(err) => tracing::warn!("no Settings window: {err:#}"),
        }
    }

    fn start_settings(&self, first: Snapshot) -> Result<Open> {
        let app = self.me.upgrade().context("ending")?;
        // (Also right when an update has replaced the file.)
        let mut child = Command::new("/proc/self/exe")
            .arg0("kvm-settings")
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut to = child.stdin.take().context("no pipe")?;
        let from = child.stdout.take().context("no pipe")?;
        let process = child.id();
        // From a thread of its own: a window that hangs doesn't hold up the app.
        let (lines, queue) = channel::<Message>();
        std::thread::spawn(move || {
            for message in queue {
                let Ok(mut line) = serde_json::to_vec(&message) else { continue };
                line.push(b'\n');
                if to.write_all(&line).is_err() {
                    return; // closed
                }
            }
        });
        lines.send(Message::Show(Box::new(first.clone())))?;
        std::thread::spawn(move || {
            for line in BufReader::new(from).lines().map_while(Result::ok) {
                if let Ok(id) = serde_json::from_str::<String>(&line) {
                    app.chosen(&id);
                }
            }
            let _ = child.wait();
            app.settings.0.lock().unwrap().take_if(|open| open.process == process);
        });
        Ok(Open { process, lines, last: first })
    }

    /// Shows how things are now, if the window is open.
    pub(crate) fn update_settings(&self) {
        if self.settings.0.lock().unwrap().is_none() {
            return;
        }
        let now = self.snapshot();
        if let Some(open) = self.settings.0.lock().unwrap().as_mut().filter(|open| open.last != now) {
            open.last = now.clone();
            let _ = open.lines.send(Message::Show(Box::new(now)));
        }
    }

    fn snapshot(&self) -> Snapshot {
        let config = self.config.lock().unwrap().clone();
        let paired = self.peers();
        let peers = paired.iter().map(|peer| {
            let state = peer.state();
            PeerView {
                id: peer.id.to_string(),
                status: match (state.connected, state.stalled, state.latency_ms) {
                    (false, ..) => "Connecting…".into(),
                    (true, true, _) => "Connection lost, waiting…".into(),
                    (true, false, Some(ms)) => format!("Connected ({ms:.0} ms)"),
                    (true, false, None) => "Connected".into(),
                },
                name: state.name,
                connected: state.connected,
                displays: state.displays.iter().filter_map(|d| d.frame).collect(),
            }
        });
        let peers = peers.collect();
        let remote = self.connected_remote().and_then(|l| l.session()).map(|s| s.peer().to_string());
        let id = self.node.id().to_string();
        let name = crate::config::computer_name();
        let displays = kvm_platform::screen::displays();
        let s = self.state.lock().unwrap();
        let new = s.discovered.iter().filter(|(id, _)| paired.iter().all(|p| p.id != **id));
        Snapshot {
            version: crate::VERSION.into(),
            link: crate::menu::pairing_link(&id, &name),
            id,
            name,
            received_dir: config.received_dir().display().to_string(),
            config,
            peers,
            discovered: new.map(|(id, name)| (id.to_string(), name.clone())).collect(),
            asking: s.asking.map(|id| id.to_string()),
            pairing: s.pairing_until.map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
            remote,
            displays: displays.iter().map(|d| [d.left as f64, d.top as f64, d.width as f64, d.height as f64]).collect(),
            hevc: viewer::decodes_hevc(),
            viewer: viewer::supported(),
            microphone: microphone::supported(),
            updates: updater::available(),
        }
    }
}

// MARK: The window's process

#[derive(Default)]
struct Inbox {
    show: Option<Box<Snapshot>>,
    raise: bool,
    /// The app has ended.
    closed: bool,
}

/// What the process does with [`ARGUMENT`]: shows the window until it is closed.
pub fn show() {
    // Not "kvm", which is what ends the app by name.
    let _ = std::fs::write("/proc/self/comm", "kvm-settings");
    if let Err(err) = run() {
        tracing::error!("Settings window: {err:#}");
        dialog::tell("KVM", &format!("The Settings window can't be shown: {err:#}"));
    }
}

fn run() -> Result<()> {
    let mut lines = BufReader::new(std::io::stdin()).lines();
    let first = lines.next().context("KVM opens this itself: choose Settings in its tray menu")??;
    let Message::Show(first) = serde_json::from_str(&first)? else { return Ok(()) };
    let (waker, wake) = window::waker()?;
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let shared = inbox.clone();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(Message::Show(now)) => shared.lock().unwrap().show = Some(now),
                Ok(Message::Raise) => shared.lock().unwrap().raise = true,
                Err(err) => tracing::warn!("Settings window: {err}"),
            }
            waker.wake();
        }
        shared.lock().unwrap().closed = true;
        waker.wake();
    });
    let mut view = View { s: *first, inbox, page: Page::Computers, other_id: String::new(), recording: None, sure: None, drag: None };
    window::run("KVM Settings", (780.0, 640.0), (640.0, 420.0), wake, &mut view)
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Computers,
    Phones,
    Sharing,
    Viewer,
    General,
}

struct View {
    s: Snapshot,
    inbox: Arc<Mutex<Inbox>>,
    page: Page,
    /// Typed or pasted, to pair with.
    other_id: String,
    /// The computer whose shortcut is being recorded.
    recording: Option<String>,
    /// What is being removed, until it is confirmed.
    sure: Option<String>,
    /// The computer being dragged in the arrangement, and how far (in the picture).
    drag: Option<(String, egui::Vec2)>,
}

impl Content for View {
    fn ui(&mut self, ui: &mut Ui) {
        let side = egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(12);
        egui::Panel::left("pages").resizable(false).exact_size(168.0).frame(side).show(ui, |ui| self.pages(ui));
        let body = egui::Frame::new().fill(ui.visuals().panel_fill);
        egui::CentralPanel::default().frame(body).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt(self.page as u8).auto_shrink(false).show(ui, |ui| {
                egui::Frame::new().inner_margin(20).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    match self.page {
                        Page::Computers => self.computers(ui),
                        Page::Phones => self.phones(ui),
                        Page::Sharing => self.sharing(ui),
                        Page::Viewer => self.viewer(ui),
                        Page::General => self.general(ui),
                    }
                });
            });
        });
    }

    fn recording(&self) -> bool {
        self.recording.is_some()
    }

    fn recorded(&mut self, shortcut: Option<Hotkey>) {
        if let (Some(id), Some(shortcut)) = (self.recording.take(), shortcut) {
            let keys = serde_json::to_string(&HotkeyConfig::from(shortcut)).unwrap_or_default();
            choose(format!("shortcut:{id}:{keys}"));
        }
    }

    fn copied(&mut self, text: String) {
        choose(format!("copy:{text}"));
    }

    fn woken(&mut self) -> Next {
        let mut inbox = self.inbox.lock().unwrap();
        if let Some(now) = inbox.show.take() {
            self.s = *now;
        }
        match (inbox.closed, std::mem::take(&mut inbox.raise)) {
            (true, _) => Next::Close,
            (_, true) => Next::Raise,
            _ => Next::Continue,
        }
    }
}

/// Has the app do this ([`App::chosen`]).
fn choose(id: String) {
    let line = serde_json::to_string(&id).unwrap_or_default();
    let _ = writeln!(std::io::stdout(), "{line}"); // the app gone: the window closes too
}

fn caption(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).small().color(quiet(ui)));
}

/// For what explains, not acts: easier to read than egui's weak text.
fn quiet(ui: &Ui) -> Color32 {
    ui.visuals().text_color().gamma_multiply(if ui.visuals().dark_mode { 0.9 } else { 0.75 })
}

/// A titled group.
fn group(ui: &mut Ui, title: &str, contents: impl FnOnce(&mut Ui)) {
    ui.label(RichText::new(title).strong());
    let frame = egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(8).inner_margin(14);
    frame.stroke(ui.visuals().widgets.noninteractive.bg_stroke).show(ui, |ui| {
        ui.set_width(ui.available_width());
        contents(ui);
    });
    ui.add_space(10.0);
}

/// A label with something at the other end of the line.
fn row(ui: &mut Ui, label: impl Into<egui::WidgetText>, end: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.with_layout(Layout::right_to_left(Align::Center), end);
    });
}

/// A setting that is on or off, changed by choosing `id`.
fn setting(ui: &mut Ui, on: bool, label: &str, id: &str, help: &str) {
    if tick(ui, on, label).clicked() {
        choose(id.into());
    }
    if !help.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(BOX + 8.0);
            ui.vertical(|ui| caption(ui, help));
        });
    }
}

/// How large the box to tick is.
const BOX: f32 = 17.0;

/// A checkbox that shows from afar whether it is on.
fn tick(ui: &mut Ui, on: bool, label: &str) -> egui::Response {
    let wrap = ui.available_width() - BOX - 8.0;
    let text = egui::WidgetText::from(label).into_galley(ui, Some(egui::TextWrapMode::Wrap), wrap, egui::TextStyle::Button);
    let size = vec2(BOX + 8.0 + text.size().x, text.size().y.max(BOX) + 4.0);
    let (area, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), on, label));
    let square = egui::Rect::from_center_size(egui::pos2(area.left() + BOX / 2.0, area.center().y), vec2(BOX, BOX));
    let look = ui.style().interact(&response);
    let (fill, line) = if on { (ACCENT, ACCENT) } else { (ui.visuals().extreme_bg_color, look.fg_stroke.color.gamma_multiply(0.6)) };
    ui.painter().rect(square, 4.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);
    if on {
        let at = |x: f32, y: f32| square.min + vec2(x, y) * BOX;
        ui.painter().line(vec![at(0.24, 0.52), at(0.43, 0.71), at(0.77, 0.31)], Stroke::new(2.0, Color32::WHITE));
    }
    if response.has_focus() {
        ui.painter().rect_stroke(area.expand(2.0), 4.0, Stroke::new(1.0, ACCENT), StrokeKind::Outside);
    }
    let start = egui::pos2(square.right() + 8.0, area.center().y - text.size().y / 2.0);
    ui.painter().galley(start, text, look.text_color());
    response
}

/// One of several choices; choosing the nth is `id` and n.
fn choice(ui: &mut Ui, label: &str, id: &str, current: &str, all: &[(usize, &str)]) {
    row(ui, label, |ui| {
        egui::ComboBox::from_id_salt(id).width(150.0).selected_text(current).show_ui(ui, |ui| {
            for (n, name) in all {
                if ui.selectable_label(*name == current, *name).clicked() {
                    choose(format!("{id}:{n}"));
                }
            }
        });
    });
}

fn rect(&[left, top, width, height]: &[f64; 4]) -> Rect {
    Rect { left, top, width, height }
}

fn bounds(rects: &[Rect]) -> Option<Rect> {
    rects.iter().copied().reduce(|all, r| all.union(&r))
}

impl View {
    fn pages(&mut self, ui: &mut Ui) {
        let pages = [
            (Page::Computers, "Computers"),
            (Page::Phones, "iPhone and iPad"),
            (Page::Sharing, "Sharing"),
            (Page::Viewer, "Screen Viewer"),
            (Page::General, "General"),
        ];
        ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
            for (page, name) in pages {
                if page == Page::Viewer && !self.s.viewer {
                    continue;
                }
                if ui.selectable_label(self.page == page, name).clicked() {
                    self.page = page;
                    (self.recording, self.sure) = (None, None);
                }
            }
        });
    }

    fn peer(&self, id: &str) -> Option<&PeerConfig> {
        self.s.config.peer(id)
    }

    /// A button that asks once more before it chooses `id`.
    fn remove(&mut self, ui: &mut Ui, label: &str, id: String) {
        if self.sure.as_ref() == Some(&id) {
            if ui.button("Cancel").clicked() {
                self.sure = None;
            }
            let button = egui::Button::new(RichText::new(format!("Really {label}")).color(Color32::WHITE));
            if ui.add(button.fill(Color32::from_rgb(200, 50, 45))).clicked() {
                self.sure = None;
                choose(id);
            }
        } else if ui.button(label).clicked() {
            self.sure = Some(id);
        }
    }

    // MARK: Computers

    fn computers(&mut self, ui: &mut Ui) {
        let peers = self.s.peers.clone();
        if !peers.is_empty() {
            caption(ui, "Press a computer's shortcut to control it from here, and again to come back. Another computer's shortcut switches straight to that one.");
            ui.add_space(6.0);
        }
        for peer in &peers {
            group(ui, &peer.name, |ui| self.computer(ui, peer));
        }
        if !peers.is_empty() {
            group(ui, "Where the screens are", |ui| self.arrangement(ui, &peers));
        }
        group(ui, "Pair another computer", |ui| {
            let asking = self.s.asking.clone();
            for (id, name) in &self.s.discovered {
                row(ui, name, |ui| {
                    if asking.as_ref() == Some(id) {
                        ui.label(RichText::new("Waiting for it to allow…").weak());
                    } else if ui.add_enabled(asking.is_none(), egui::Button::new("Pair")).clicked() {
                        choose(format!("pair:{id}"));
                    }
                });
            }
            if self.s.discovered.is_empty() {
                ui.label(RichText::new("Looking for computers running KVM on this network…").weak());
            }
            caption(ui, "Open KVM Settings on the other computer: it shows up here, and asks you to confirm.");
            ui.add_space(4.0);
            self.allow_pairing(ui);
        });
        group(ui, "Pair over the internet", |ui| {
            row(ui, "This computer's ID", |ui| {
                if ui.button("Copy").clicked() {
                    choose("copy-id".into());
                }
                let short = format!("{}…{}", &self.s.id[..8], &self.s.id[self.s.id.len() - 8..]);
                ui.label(RichText::new(short).monospace().weak()).on_hover_text(&self.s.id);
            });
            ui.with_layout(Layout::right_to_left(Align::Center).with_main_align(Align::Max), |ui| {
                let id = self.other_id.trim().to_lowercase();
                let valid = id.len() == 64 && id.parse::<EndpointId>().is_ok() && id != self.s.id;
                let ready = valid && self.s.asking.is_none();
                if ui.add_enabled(ready, egui::Button::new("Pair")).clicked() {
                    choose(format!("pair:{id}"));
                }
                let field = egui::TextEdit::singleline(&mut self.other_id).hint_text("The other computer's ID").background_color(ui.visuals().widgets.inactive.weak_bg_fill);
                ui.add(field.desired_width(f32::INFINITY).align(egui::Align2::LEFT_CENTER));
            });
            if self.s.asking.as_deref().is_some_and(|id| self.s.discovered.iter().all(|(d, _)| d != id)) {
                ui.label("Asked the other computer. Allow it there, and check that both show the same code.");
            }
            caption(ui, "For another network, or one where computers can't see each other. Enter each computer's ID on the other one.");
        });
    }

    fn allow_pairing(&self, ui: &mut Ui) {
        let label = match self.s.pairing {
            Some(left) => format!("Let others pair with this computer ({}:{:02} left)", left / 60, left % 60),
            None => "Let others pair with this computer for 2 minutes".into(),
        };
        setting(ui, self.s.pairing.is_some(), &label, "pairing", "");
    }

    fn computer(&mut self, ui: &mut Ui, peer: &PeerView) {
        let id = &peer.id;
        row(ui, RichText::new(&peer.status).color(quiet(ui)), |ui| self.remove(ui, "Unpair", format!("unpair:{id}")));
        let hotkey = self.peer(id).and_then(|p| p.hotkey);
        row(ui, "Shortcut", |ui| {
            if self.recording.as_ref() == Some(id) {
                if ui.button("Press a shortcut…").clicked() {
                    self.recording = None;
                }
                return;
            }
            if hotkey.is_some() && ui.button("Clear").clicked() {
                choose(format!("shortcut:{id}:none"));
            }
            let label = hotkey.map_or("Set…".into(), |h| Hotkey::from(h).label());
            if ui.button(label).clicked() {
                self.recording = Some(id.clone());
            }
        });
        if self.recording.as_ref() == Some(id) {
            caption(ui, "Use at least one of Ctrl, Alt and Super, or a function key. Esc leaves it as it was.");
        }
        ui.add_space(4.0);
        let side = self.peer(id).and_then(|p| p.side());
        let taken: Vec<Side> = self.s.config.peers.iter().filter_map(|p| p.side()).collect();
        // The first side nobody has.
        let free = [Side::Right, Side::Left, Side::Top, Side::Bottom].into_iter().find(|s| !taken.contains(s));
        let to = if side.is_some() { "none" } else { free.unwrap_or(Side::Right).name() };
        let label = "Switch by moving the pointer to its screen";
        setting(ui, side.is_some(), label, &format!("edge:{id}:{to}"), "");
    }

    /// This desktop and those the pointer moves across to, to drag where they are.
    fn arrangement(&mut self, ui: &mut Ui, peers: &[PeerView]) {
        let local: Vec<Rect> = self.s.displays.iter().map(rect).collect();
        let Some(here) = bounds(&local) else { return };
        // Those that haven't said (not connected yet, or Windows) get an ordinary one.
        let displays = |peer: &PeerView| -> Vec<Rect> {
            let known: Vec<Rect> = peer.displays.iter().map(rect).collect();
            if known.is_empty() { vec![Rect { left: 0.0, top: 0.0, width: 1440.0, height: 900.0 }] } else { known }
        };
        let shown: Vec<(&PeerView, Vec<Rect>, Rect, Side, Option<f64>)> = peers
            .iter()
            .filter_map(|peer| {
                let (saved, all) = (self.peer(&peer.id)?, displays(peer));
                Some((peer, all.clone(), bounds(&all)?, saved.side()?, saved.edge_offset.map(f64::from)))
            })
            .collect();
        if shown.is_empty() {
            caption(ui, "Turn on \"Switch by moving the pointer to its screen\" for a computer to arrange its screen here.");
            return;
        }
        // Room for the largest on every side: the scale stays the same while dragging.
        let widest = shown.iter().map(|p| p.2.width).fold(0.0, f64::max);
        let tallest = shown.iter().map(|p| p.2.height).fold(0.0, f64::max);
        let size = vec2(ui.available_width(), 250.0);
        let (area, _) = ui.allocate_exact_size(size, Sense::hover());
        let (across, down) = (here.width + 2.0 * widest, here.height + 2.0 * tallest);
        let scale = (area.width() as f64 / across).min(area.height() as f64 / down) as f32 * 0.98;
        let middle = (here.left + here.width / 2.0, here.top + here.height / 2.0);
        let to_view = |r: &Rect| {
            let at = area.center() + vec2((r.left - middle.0) as f32, (r.top - middle.1) as f32) * scale;
            egui::Rect::from_min_size(at, vec2(r.width as f32, r.height as f32) * scale)
        };
        let painter = ui.painter_at(area);
        let v = ui.visuals();
        painter.rect_filled(area, 6.0, v.extreme_bg_color);
        let (line, text) = (v.widgets.inactive.fg_stroke.color, v.strong_text_color());
        let font = egui::FontId::proportional(12.0);
        // The outlines of a desktop's displays, with its name on the largest.
        let draw = |rects: &[egui::Rect], fill: Color32, line: Color32, text: Color32, name: &str| {
            for r in rects {
                painter.rect(r.shrink(1.0), 3.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);
            }
            let Some(largest) = rects.iter().copied().max_by(|a, b| a.area().total_cmp(&b.area())) else { return };
            let mut job = egui::text::LayoutJob::simple(name.into(), font.clone(), text, largest.width() - 8.0);
            job.wrap.max_rows = 1;
            let galley = painter.layout_job(job);
            painter.galley(largest.center() - galley.size() / 2.0, galley, text);
        };
        let mine: Vec<egui::Rect> = local.iter().map(to_view).collect();
        draw(&mine, v.widgets.inactive.bg_fill, line, text, "This computer");

        let mut dropped = None;
        for (peer, displays, desktop, side, offset) in &shown {
            let place = placed(desktop, &here, *side, *offset);
            let mut whole = to_view(&place);
            let response = ui.interact(whole, ui.scope_id().with(&peer.id), Sense::drag());
            let response = response.on_hover_cursor(egui::CursorIcon::Grab);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::GenericContainer, true, format!("Screen of {}", peer.name)));
            if response.dragged() {
                ui.set_cursor_icon(egui::CursorIcon::Grabbing);
                let so_far = self.drag.take().filter(|(id, _)| *id == peer.id).map_or(egui::Vec2::ZERO, |d| d.1);
                self.drag = Some((peer.id.clone(), so_far + response.drag_delta()));
            }
            let moved = self.drag.as_ref().filter(|(id, _)| *id == peer.id).map(|d| d.1);
            if let Some(moved) = moved {
                let at = Rect { left: place.left + (moved.x / scale) as f64, top: place.top + (moved.y / scale) as f64, ..place };
                let (to, along) = snap(&at, &here);
                // Where it would go.
                let target = to_view(&placed(desktop, &here, to, Some(along)));
                painter.rect_stroke(target, 3.0, Stroke::new(1.5, ACCENT), StrokeKind::Inside);
                whole = whole.translate(moved);
                // Not out of the picture.
                let inside = area.shrink(2.0);
                whole = whole.translate((inside.min - whole.min).max(egui::Vec2::ZERO));
                whole = whole.translate((inside.max - whole.max).min(egui::Vec2::ZERO));
                if response.drag_stopped() {
                    dropped = Some((peer.id.clone(), *side, to, along));
                }
            }
            let shift = |r: &Rect| {
                let from = vec2((r.left - desktop.left) as f32, (r.top - desktop.top) as f32) * scale;
                egui::Rect::from_min_size(whole.min + from, vec2(r.width as f32, r.height as f32) * scale)
            };
            let rects: Vec<egui::Rect> = displays.iter().map(shift).collect();
            let fill = if peer.connected { ACCENT } else { ACCENT.gamma_multiply(0.6) };
            draw(&rects, fill, Color32::WHITE.gamma_multiply(0.6), Color32::WHITE, &peer.name);
        }
        if let Some((id, from, to, along)) = dropped {
            self.drag = None;
            // One that is there already changes places with it.
            let other = self.s.config.peers.iter().find(|p| p.id != id && p.side() == Some(to)).map(|p| p.id.clone());
            let along = along.round() as i32;
            for peer in &mut self.s.config.peers {
                if peer.id == id {
                    (peer.edge, peer.edge_offset) = (Some(to.name().into()), Some(along)); // until the app says so
                }
            }
            choose(format!("edge:{id}:{},{along}", to.name()));
            if let Some(other) = other {
                choose(format!("edge:{other}:{}", from.name()));
            }
        }
        let text = "Drag each screen to where it is next to this computer's. Push the pointer past that side to control it, and back to return. Hold Ctrl, Alt, Shift or Super to stay at the side.";
        caption(ui, text);
    }

    // MARK: iPhone and iPad

    fn phones(&mut self, ui: &mut Ui) {
        group(ui, "Pair an iPhone or iPad", |ui| {
            self.allow_pairing(ui);
            if self.s.pairing.is_none() {
                caption(ui, "Shows a code to scan with the Camera or the KVM app on your iPhone or iPad, to control this computer from it.");
                return;
            }
            let Some((side, dark)) = qr::code(&self.s.link) else { return };
            const QUIET: usize = 4; // modules of white around it, which scanners need
            let pixel = 1.0 / ui.pixels_per_point();
            let module = (5.0 / pixel).round() * pixel;
            let size = vec2(1.0, 1.0) * (side + 2 * QUIET) as f32 * module;
            ui.vertical_centered(|ui| {
                let (area, response) = ui.allocate_exact_size(size, Sense::hover());
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, "Pairing code"));
                ui.painter().rect_filled(area, 0.0, Color32::WHITE);
                for (i, _) in dark.iter().enumerate().filter(|(_, dark)| **dark) {
                    let at = area.min + vec2((i % side + QUIET) as f32, (i / side + QUIET) as f32) * module;
                    ui.painter().rect_filled(egui::Rect::from_min_size(at, vec2(module, module)), 0.0, Color32::BLACK);
                }
            });
            caption(ui, "Scan this with the Camera, or in the KVM app tap + and Scan Pairing Code. Then allow it on this computer.");
            caption(ui, "Without a camera: tap + and Enter Computer ID, with the ID from Computers > Pair over the internet.");
        });
        let remotes = self.s.config.remotes.clone();
        if !remotes.is_empty() {
            group(ui, "Paired", |ui| {
                for (id, name) in &remotes {
                    row(ui, name, |ui| {
                        self.remove(ui, "Remove", format!("remove-remote:{id}"));
                        if self.s.remote.as_ref() == Some(id) {
                            ui.label(RichText::new("Connected").weak());
                        }
                    });
                }
            });
        }
    }

    // MARK: Sharing

    fn sharing(&mut self, ui: &mut Ui) {
        let c = &self.s.config;
        group(ui, "Clipboard", |ui| {
            let help = "Copy on one computer, paste on the other: text, rich text and images. Passwords copied from password managers are never shared.";
            setting(ui, c.share_clipboard, "Share clipboard", "clipboard", help);
            ui.add_space(4.0);
            let limits: Vec<(usize, &str)> = COPIED_FILES_LIMITS.iter().map(|l| l.0).enumerate().collect();
            let current = COPIED_FILES_LIMITS.iter().find(|l| l.1 == c.copied_files_limit).map_or("Custom", |l| l.0);
            choice(ui, "Send copied files", "copied-files", current, &limits);
            caption(ui, "Files you copy in the file manager are sent right away, so they can be pasted on the other computer. Bigger copies are left to Send Files in the tray menu.");
        });
        group(ui, "Received files", |ui| {
            ui.add(egui::Label::new(&self.s.received_dir).truncate());
            ui.horizontal(|ui| {
                if ui.button("Show").clicked() {
                    choose("received".into());
                }
                if ui.button("Change…").clicked() {
                    choose("receive-in".into());
                }
                if c.download_dir.is_some() && ui.button("Use Downloads").clicked() {
                    choose("receive-in-downloads".into());
                }
            });
        });
        if self.s.microphone {
            group(ui, "Microphone", |ui| {
                let help = "Calls on the other computer can then use it: choose \"KVM Microphone\" there.";
                setting(ui, c.send_microphone, "Send this computer's microphone while controlling another", "microphone", help);
            });
        }
    }

    // MARK: Screen viewer

    fn viewer(&mut self, ui: &mut Ui) {
        let (c, v) = (&self.s.config, self.s.config.viewer);
        group(ui, "Picture", |ui| {
            let all: Vec<(usize, &str)> = Quality::ALL.iter().map(|q| q.1).enumerate().collect();
            let current = Quality::ALL.iter().find(|q| q.0 == v.quality).map_or("", |q| q.1);
            choice(ui, "Quality", "viewer:quality", current, &all);
            caption(ui, "What to keep when the network is slow. Data Saver always uses less.");
            ui.add_space(4.0);
            let help = "Asks for no more pixels than the window shows.";
            setting(ui, v.match_window, "Match the window's size", "viewer:match", help);
            if self.s.hevc {
                let help = "Sharper at the same speed, and more work for this computer.";
                setting(ui, v.hevc, "HEVC", "viewer:hevc", help);
            }
            setting(ui, v.sound, "Play the other computer's sound here", "viewer:sound", "");
        });
        group(ui, "The other desktop, while you view it", |ui| {
            let help = "Its resolution changes to the window's shape, and back afterwards.";
            setting(ui, v.fit_host, "Resize it to fit", "viewer:fit", help);
            let sizes = [(1, "More Space"), (0, "Default"), (2, "Larger"), (3, "Largest")];
            let current = sizes.iter().find(|s| s.0 == v.text_size as usize).map_or("Default", |s| s.1);
            choice(ui, "Text size", "viewer:text", current, &sizes);
        });
        group(ui, "Control", |ui| {
            let help = "Without a click in it. Push the pointer out of the picture to come back.";
            setting(ui, v.hover, "Take control when the pointer comes in", "viewer:hover", help);
            setting(ui, c.view_only, "View only", "view-only", "Clicking in the picture doesn't take control.");
        });
    }

    // MARK: General

    fn general(&mut self, ui: &mut Ui) {
        let c = &self.s.config;
        group(ui, "Switching", |ui| {
            let help = "On a Mac, Command then does what Ctrl does here, and the other way round: copy and paste stay under the same fingers.";
            setting(ui, c.swap_ctrl_cmd, "Mac's Command key is Ctrl", "swap", help);
            let help = "If it's asleep when you switch to it, send it a Wake-on-LAN packet (same network only; it has to be turned on there).";
            setting(ui, c.wake_peer, "Wake the other computer", "wake", help);
            let help = "Locking any of the computers locks the others too. Unlock each with its own password.";
            setting(ui, c.lock_together, "Lock the screens together", "lock", help);
            let help = "A panel at the top right while another computer or a phone controls or views this one, with a button to take it back.";
            setting(ui, c.show_indicator, "Show when this computer is in use from elsewhere", "indicator", help);
        });
        group(ui, "KVM", |ui| {
            row(ui, format!("Version {}", self.s.version), |ui| {
                if self.s.updates && ui.button("Check for Updates…").clicked() {
                    choose("update".into());
                }
                if ui.button("Show Log").clicked() {
                    choose("log".into());
                }
            });
            if self.s.updates {
                let help = "When nobody is using this computer. Otherwise KVM asks first.";
                setting(ui, c.auto_update, "Install updates automatically", "auto-update", help);
            }
        });
    }
}
