//! The tray menu: what it shows, and what its entries do.

use std::path::PathBuf;
use std::sync::Arc;

use kvm_core::EndpointId;
use kvm_platform::edges::Side;
use kvm_platform::viewer;
use kvm_platform::{Copied, Hotkey, MenuEntry, capture, dialog, microphone, ui, updater};
use tracing::info;

use crate::app::{App, ClipboardIn, Mode, Peer, PeerState, TAKE_BACK, TAKE_BACK_REMOTE, Viewer, open};
use crate::config::{COPIED_FILES_LIMITS, Config, Quality, shortcuts};

/// An entry that may not be possible now.
fn item(id: String, label: String, enabled: bool) -> MenuEntry {
    MenuEntry::Item { id, label, enabled, checked: None }
}

impl App {
    /// How it is going, for the tooltip.
    pub(crate) fn status(&self) -> String {
        format!("KVM: {}", self.state_lines().join("; "))
    }

    /// What this computer is doing, then each paired computer that isn't part of that.
    fn state_lines(&self) -> Vec<String> {
        let peers = self.peers();
        let sharing = if self.sharing() { ", sharing this screen" } else { "" };
        let mut lines = Vec::new();
        if let Some(remote) = self.state.lock().unwrap().remote_controlling.clone() {
            lines.push(format!("{remote} is controlling this computer{sharing}"));
        }
        if peers.is_empty() && lines.is_empty() {
            let ready = !self.config.lock().unwrap().remotes.is_empty();
            return vec![if ready { format!("ready for your iPhone or iPad{sharing}") } else { "not paired".into() }];
        }
        let mode = self.mode();
        for peer in &peers {
            let PeerState { name, connected, stalled, latency_ms, .. } = peer.state();
            lines.push(match (connected, stalled) {
                (false, _) => format!("connecting to {name}…"),
                (true, true) => format!("connection to {name} lost, waiting…"),
                _ if mode == Mode::Controlling(peer.id) => format!("controlling {name}"),
                _ if mode == Mode::Controlled(peer.id) => format!("{name} is controlling this computer{sharing}"),
                _ => {
                    let sharing = if self.shared_with() == Some(Viewer::Peer(peer.id)) { sharing } else { "" };
                    match latency_ms {
                        Some(ms) => format!("connected to {name} ({ms:.0} ms){sharing}"),
                        None => format!("connected to {name}{sharing}"),
                    }
                }
            });
        }
        lines
    }

    /// Rebuilds the tray menu from the current state.
    pub(crate) fn update_menu(&self) {
        let config = self.config.lock().unwrap().clone();
        let peers = self.peers();
        let mode = self.mode();
        let mut menu: Vec<MenuEntry> = self.state_lines().into_iter().map(MenuEntry::disabled).collect();
        for peer in &peers {
            let PeerState { name, connected, stalled, .. } = peer.state();
            let hotkey = config.peer(&peer.id.to_string()).and_then(|p| p.hotkey);
            let hotkey = hotkey.map_or(String::new(), |h| format!("\t{}", Hotkey::from(h).label()));
            menu.push(match mode {
                Mode::Controlling(id) if id == peer.id => {
                    MenuEntry::item(&format!("control:{id}"), format!("Return to This Computer{hotkey}"))
                }
                Mode::Controlled(id) if id == peer.id => {
                    MenuEntry::item(&format!("{TAKE_BACK}{id}"), format!("Take This Computer Back From {name}"))
                }
                _ => {
                    let possible = connected && !stalled && !matches!(mode, Mode::Controlled(_));
                    item(format!("control:{}", peer.id), format!("Control {name}{hotkey}"), possible)
                }
            });
        }
        if let Some(remote) = &self.state.lock().unwrap().remote_controlling {
            menu.push(MenuEntry::item(TAKE_BACK_REMOTE, format!("Take This Computer Back From {remote}")));
        }
        menu.push(MenuEntry::Separator);
        for peer in &peers {
            menu.push(MenuEntry::Submenu { label: peer.state().name, children: self.peer_menu(peer, &config) });
        }
        if !peers.is_empty() {
            menu.push(MenuEntry::Separator);
        }

        let s = self.state.lock().unwrap();
        let mut machines: Vec<MenuEntry> = s
            .discovered
            .iter()
            .filter(|(id, _)| peers.iter().all(|p| p.id != **id))
            .map(|(id, name)| {
                let label = if s.asking == Some(*id) { format!("{name} (waiting for it to allow…)") } else { name.clone() };
                item(format!("pair:{id}"), label, s.asking.is_none())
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
                item("pair-clipboard".into(), "Pair With the ID on the Clipboard".into(), s.asking.is_none()),
            ],
        });
        menu.push(MenuEntry::check("pairing", "Allow Pairing (2 minutes)", s.pairing_until.is_some()));
        drop(s);
        let mut remotes = Vec::new();
        if cfg!(target_os = "linux") {
            remotes.push(MenuEntry::item("show-code", "Pair With a Code to Scan…"));
        }
        let connected = self.connected_remote().and_then(|l| l.session()).map(|s| s.peer().to_string());
        if let Some(name) = connected.and_then(|id| config.remotes.get(&id)) {
            remotes.push(MenuEntry::item("send-files-remote", format!("Send Files to {name}…")));
        }
        for (id, name) in &config.remotes {
            remotes.push(MenuEntry::item(&format!("remove-remote:{id}"), format!("Remove {name}")));
        }
        if remotes.is_empty() {
            remotes.push(MenuEntry::disabled("None: Allow Pairing here, then on the iPhone or iPad"));
            remotes.push(MenuEntry::disabled("tap + > Enter Computer ID (Copy This Computer's ID)"));
        }
        menu.push(MenuEntry::Submenu { label: "iPhone and iPad".into(), children: remotes });
        menu.push(MenuEntry::Separator);
        let mut received = vec![MenuEntry::item("received", "Show Received Files")];
        if cfg!(target_os = "linux") {
            received.push(MenuEntry::Separator);
            received.push(MenuEntry::disabled(format!("Saved in {}", config.received_dir().display())));
            received.push(MenuEntry::item("receive-in", "Save in Another Folder…"));
            if config.download_dir.is_some() {
                received.push(MenuEntry::item("receive-in-downloads", "Save in Downloads"));
            }
            menu.push(MenuEntry::Submenu { label: "Received Files".into(), children: received });
        } else {
            menu.append(&mut received);
        }
        if self.sharing() {
            menu.push(MenuEntry::item("stop-sharing", "Stop Sharing This Screen"));
        }
        menu.push(MenuEntry::check("clipboard", "Share Clipboard", config.share_clipboard));
        let limits = COPIED_FILES_LIMITS.iter().enumerate();
        let limits = limits.map(|(n, (label, bytes))| {
            MenuEntry::check(&format!("copied-files:{n}"), *label, config.copied_files_limit == *bytes)
        });
        menu.push(MenuEntry::Submenu { label: "Send Copied Files".into(), children: limits.collect() });
        menu.push(MenuEntry::check("swap", "Mac's Command Key Is Ctrl", config.swap_ctrl_cmd));
        menu.push(MenuEntry::check("wake", "Wake a Computer When Switching to It", config.wake_peer));
        menu.push(MenuEntry::check("lock", "Lock All Screens Together", config.lock_together));
        if viewer::supported() && viewer::EXTRAS {
            menu.push(MenuEntry::Submenu { label: "Screen Viewer".into(), children: self.viewer_menu(&config) });
        } else if viewer::supported() {
            menu.push(MenuEntry::check("view-only", "View Only (Clicking Doesn't Take Control)", config.view_only));
        }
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
        ui::set_tooltip(&self.status());
    }

    /// How other computers' screens are shown here.
    fn viewer_menu(&self, config: &Config) -> Vec<MenuEntry> {
        let v = config.viewer;
        let quality = Quality::ALL.iter().enumerate();
        let quality = quality.map(|(n, (q, label))| MenuEntry::check(&format!("viewer:quality:{n}"), *label, v.quality == *q));
        let text = [(1, "More Space"), (0, "Default"), (2, "Larger"), (3, "Largest")];
        let text = text.map(|(n, label)| MenuEntry::check(&format!("viewer:text:{n}"), label, v.text_size == n));
        let mut menu = vec![
            item("viewer:full-screen".into(), "Full Screen\tF11".into(), viewer::is_open()),
            MenuEntry::Separator,
            MenuEntry::Submenu { label: "Quality".into(), children: quality.collect() },
            MenuEntry::check("viewer:match", "Match the Window's Size", v.match_window),
            MenuEntry::check("viewer:fit", "Resize the Other Desktop to Fit", v.fit_host),
            MenuEntry::Submenu { label: "Text Size There".into(), children: text.into() },
        ];
        if viewer::decodes_hevc() {
            menu.push(MenuEntry::check("viewer:hevc", "HEVC (Sharper, More Work for This Computer)", v.hevc));
        }
        menu.push(MenuEntry::check("viewer:sound", "Play Its Sound", v.sound));
        menu.push(MenuEntry::Separator);
        menu.push(MenuEntry::check("viewer:hover", "Take Control When the Pointer Comes In", v.hover));
        menu.push(MenuEntry::check("view-only", "View Only (Clicking Doesn't Take Control)", config.view_only));
        menu
    }

    fn receive_in(&self, folder: Option<std::path::PathBuf>) {
        let mut config = self.config.lock().unwrap();
        config.download_dir = folder;
        config.save(&self.config_dir);
        kvm_core::set_download_dir(config.received_dir());
        drop(config);
        self.refresh();
    }

    fn viewer_chosen(&self, what: &str, choice: &str) {
        if what == "full-screen" {
            return viewer::toggle_full_screen();
        }
        {
            let mut config = self.config.lock().unwrap();
            let v = &mut config.viewer;
            match (what, choice.parse::<usize>()) {
                ("quality", Ok(n)) if n < Quality::ALL.len() => v.quality = Quality::ALL[n].0,
                ("text", Ok(n)) => v.text_size = n.min(3) as u8,
                ("match", _) => v.match_window = !v.match_window,
                ("fit", _) => v.fit_host = !v.fit_host,
                ("hevc", _) => v.hevc = !v.hevc,
                ("sound", _) => v.sound = !v.sound,
                ("hover", _) => v.hover = !v.hover,
                _ => return,
            }
            config.save(&self.config_dir);
        }
        self.viewer_settings_changed();
    }

    /// What can be done with a paired computer, and its settings.
    fn peer_menu(&self, peer: &Peer, config: &Config) -> Vec<MenuEntry> {
        let id = peer.id;
        let PeerState { name, connected, .. } = peer.state();
        let mut menu = Vec::new();
        if viewer::supported() {
            let shown = self.viewing().is_some_and(|p| p.id == id);
            let label = if shown { "Close Its Screen" } else { "View Its Screen" };
            menu.push(item(format!("view:{id}"), label.into(), connected || shown));
            let displays = peer.state().displays;
            if shown && viewer::EXTRAS && displays.len() > 1 {
                let current = self.state.lock().unwrap().viewer_display;
                let children = displays.iter().map(|d| {
                    let wire = if d.main { 0 } else { d.id };
                    let label = if d.main { format!("{} (Main)", d.name) } else { d.name.clone() };
                    MenuEntry::check(&format!("display:{id}:{wire}"), label, wire == current)
                });
                menu.push(MenuEntry::Submenu { label: "Display".into(), children: children.collect() });
            }
        }
        if !connected && config.peer(&id.to_string()).is_some_and(|p| p.wake_address.is_some()) {
            menu.push(MenuEntry::item(&format!("wake-up:{id}"), "Wake It Up"));
        }
        menu.push(item(format!("send-files:{id}"), "Send Files…".into(), connected));
        menu.push(MenuEntry::Separator);
        let current = config.peer(&id.to_string()).and_then(|p| p.hotkey);
        let mut keys: Vec<MenuEntry> = shortcuts()
            .into_iter()
            .enumerate()
            .map(|(n, h)| MenuEntry::check(&format!("shortcut:{id}:{n}"), Hotkey::from(h).label(), current == Some(h)))
            .collect();
        if let Some(own) = current.filter(|h| !shortcuts().contains(h)) {
            keys.push(MenuEntry::Item { id: String::new(), label: Hotkey::from(own).label(), enabled: false, checked: Some(true) });
        }
        keys.push(MenuEntry::check(&format!("shortcut:{id}:none"), "None", current.is_none()));
        menu.push(MenuEntry::Submenu { label: "Shortcut".into(), children: keys });
        if capture::EDGES {
            let current = config.peer(&id.to_string()).and_then(|p| p.side());
            let side = |name: &str, label: &str, on| MenuEntry::check(&format!("edge:{id}:{name}"), label, on);
            let mut sides = vec![side("none", "Off", current.is_none())];
            for (s, label) in [
                (Side::Left, "On the Left"),
                (Side::Right, "On the Right"),
                (Side::Top, "Above"),
                (Side::Bottom, "Below"),
            ] {
                sides.push(side(s.name(), label, current == Some(s)));
            }
            menu.push(MenuEntry::Submenu { label: "Move the Pointer Across".into(), children: sides });
        }
        menu.push(MenuEntry::Separator);
        menu.push(MenuEntry::item(&format!("unpair:{id}"), format!("Unpair {name}")));
        menu
    }

    /// A menu entry (or the panel's button) was chosen.
    pub(crate) fn chosen(&self, id: &str) {
        match id {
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
            "clipboard" | "swap" | "lock" | "wake" | "view-only" | "microphone" | "indicator" | "auto-update" => {
                let mut config = self.config.lock().unwrap();
                let setting = match id {
                    "clipboard" => &mut config.share_clipboard,
                    "swap" => &mut config.swap_ctrl_cmd,
                    "wake" => &mut config.wake_peer,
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
            TAKE_BACK_REMOTE => self.take_back(Viewer::Remote),
            "update" => updater::check_now(),
            "received" => open(&self.config.lock().unwrap().received_dir()),
            "receive-in-downloads" => self.receive_in(None),
            #[cfg(target_os = "linux")]
            "receive-in" => {
                let Some(app) = self.me.upgrade() else { return };
                std::thread::spawn(move || {
                    if let Some(folder) = dialog::choose_folder("Save received files in") {
                        app.receive_in(Some(folder));
                    }
                });
            }
            "stop-sharing" => {
                // Tells the viewer, which would otherwise wait for more.
                if let Some(viewer) = self.shared_with() {
                    self.take_back(viewer);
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
            "send-files-remote" => {
                if let Some(link) = self.connected_remote() {
                    self.choose_and_send(move |paths| link.send_files(paths, false));
                }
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
                let Some((what, id)) = id.split_once(':') else { return };
                if what == "pair" {
                    let Ok(peer) = id.parse::<EndpointId>() else { return };
                    let _rt = self.rt.enter();
                    self.state.lock().unwrap().asking = Some(peer);
                    self.node.request_pairing(peer, false);
                    return self.refresh();
                }
                let (id, choice) = id.split_once(':').unwrap_or((id, ""));
                if what == "copied-files" {
                    if let Some((_, bytes)) = id.parse().ok().and_then(|n: usize| COPIED_FILES_LIMITS.get(n)) {
                        let mut config = self.config.lock().unwrap();
                        config.copied_files_limit = *bytes;
                        config.save(&self.config_dir);
                    }
                    return self.refresh();
                }
                if what == "viewer" {
                    return self.viewer_chosen(id, choice);
                }
                if let Some(peer) = self.peer_named(id) {
                    self.chosen_for(&peer, what, choice);
                }
            }
        }
    }

    /// Asks for files, then sends them.
    fn choose_and_send(&self, send: impl FnOnce(Vec<PathBuf>) -> Option<u64> + Send + 'static) {
        let rt = self.rt.clone();
        std::thread::spawn(move || {
            let paths = dialog::choose_files("Send Files");
            if paths.is_empty() {
                return;
            }
            let _rt = rt.enter();
            let count = paths.len();
            match send(paths) {
                Some(transfer) => info!("sending {count} item(s), transfer {transfer}"),
                None => dialog::tell("KVM", "Not connected any more: the files weren't sent."),
            }
        });
    }

    /// An entry of a paired computer's.
    fn chosen_for(&self, peer: &Arc<Peer>, what: &str, choice: &str) {
        match what {
            "control" => self.toggle(peer),
            "take-back" => self.take_back(Viewer::Peer(peer.id)),
            "view" => self.toggle_viewer(peer),
            "unpair" => self.unpair(peer),
            "send-files" => {
                let peer = peer.clone();
                self.choose_and_send(move |paths| peer.link.send_files(paths, false));
            }
            "shortcut" => {
                let hotkey = choice.parse::<usize>().ok().and_then(|n| shortcuts().get(n).copied());
                let mut config = self.config.lock().unwrap();
                config.set_hotkey(&peer.id.to_string(), hotkey);
                config.save(&self.config_dir);
                drop(config);
                self.update_hotkeys();
                self.refresh();
            }
            "wake-up" => {
                self.wake(peer);
            }
            "display" => {
                if let Ok(display) = choice.parse() {
                    self.view_display(display);
                }
            }
            "edge" => {
                let mut config = self.config.lock().unwrap();
                config.set_edge(&peer.id.to_string(), Side::named(choice));
                config.save(&self.config_dir);
                drop(config);
                self.update_edges();
                self.refresh();
            }
            _ => {}
        }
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

#[cfg(test)]
mod tests {
    #[test]
    fn the_code_to_scan_survives_any_name() {
        assert_eq!(super::pairing_link("ab12", "Studio di Zoë & co"), "kvm://pair?id=ab12&name=Studio%20di%20Zo%C3%AB%20%26%20co");
    }
}
