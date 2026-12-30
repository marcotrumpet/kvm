//! Settings and where things live: %APPDATA%\KVM on Windows, $XDG_CONFIG_HOME/kvm elsewhere.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kvm_platform::Hotkey;
use kvm_platform::edges::Side;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The paired computers, in the order they were paired.
    pub peers: Vec<PeerConfig>,
    /// The first of them (with `hotkey`), where versions before 0.28 kept the only one: one
    /// put back after a failed update still finds it.
    peer_id: Option<String>,
    peer_name: Option<String>,
    /// Paired remote controls (iPhone, iPad): id -> name.
    pub remotes: BTreeMap<String, String>,
    pub share_clipboard: bool,
    /// The Mac's Command keys act as Ctrl here and Ctrl as Command there, so shortcuts
    /// (copy, paste, ...) work under the same fingers on both.
    pub swap_ctrl_cmd: bool,
    /// Locking either computer locks the other (like the Mac's setting).
    pub lock_together: bool,
    /// The viewer only shows the peer's screen: clicking it doesn't take control.
    pub view_only: bool,
    pub viewer: ViewerConfig,
    /// Wake a computer that can't be reached (Wake-on-LAN) when switching to it.
    pub wake_peer: bool,
    /// Copied files up to this many bytes in all are sent right away, to paste there. 0: none.
    pub copied_files_limit: u64,
    /// Where received files go (none: the Downloads folder).
    pub download_dir: Option<PathBuf>,
    /// This computer's microphone goes to the Mac while controlling it ("KVM Microphone"
    /// there, for calls).
    pub send_microphone: bool,
    /// A panel says who is using this computer, with a button to take it back (Linux).
    pub show_indicator: bool,
    /// New versions are installed without asking, when nobody is using this computer (Linux).
    pub auto_update: bool,
    hotkey: HotkeyConfig,
}

/// Choices for [`Config::copied_files_limit`].
pub const COPIED_FILES_LIMITS: [(&str, u64); 6] = [
    ("Off", 0),
    ("Up to 100 MB", 100 << 20),
    ("Up to 500 MB", 500 << 20),
    ("Up to 1 GB", 1 << 30),
    ("Up to 5 GB", 5 << 30),
    ("No Limit", u64::MAX),
];

/// How another computer's screen is shown here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerConfig {
    pub quality: Quality,
    /// Ask for the picture at the window's size, not always at the full one.
    pub match_window: bool,
    /// Change that computer's resolution to the window's, meanwhile.
    pub fit_host: bool,
    /// How big things are on its desktop, meanwhile (the core's `TEXT_SIZE_*`).
    pub text_size: u8,
    pub sound: bool,
    /// Take control when the pointer comes into the picture, without a click.
    pub hover: bool,
    /// Sharper at the same rate, and more work for this computer.
    pub hevc: bool,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        ViewerConfig {
            quality: Quality::Auto,
            match_window: true,
            fit_host: false,
            text_size: 0,
            sound: true,
            hover: false,
            hevc: false,
        }
    }
}

/// What to keep when the network is slow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Auto,
    Sharp,
    Smooth,
    Saver,
}

impl Quality {
    pub const ALL: [(Quality, &str); 4] = [
        (Quality::Auto, "Auto"),
        (Quality::Sharp, "Sharp Text"),
        (Quality::Smooth, "Smooth Motion"),
        (Quality::Saver, "Data Saver"),
    ];

    /// Frames per second, kbit/s, and the core's `VideoParams::prefer`.
    pub fn params(self) -> (u8, u32, u8) {
        match self {
            Quality::Auto => (60, 40_000, 0),
            Quality::Sharp => (30, 40_000, 1),
            Quality::Smooth => (60, 40_000, 2),
            Quality::Saver => (30, 10_000, 0),
        }
    }
}

/// A paired computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerConfig {
    pub id: String,
    pub name: Option<String>,
    /// Switches to it and back.
    pub hotkey: Option<HotkeyConfig>,
    /// The side of the desktop the pointer moves across to it: left, right, top or bottom.
    pub edge: Option<String>,
    /// Where along that side its desktop starts, in pixels (none: centered). Only here.
    pub edge_offset: Option<i32>,
    /// Its network card's address, as it last told, to wake it.
    pub wake_address: Option<[u8; 6]>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            peers: Vec::new(),
            peer_id: None,
            peer_name: None,
            remotes: BTreeMap::new(),
            share_clipboard: true,
            swap_ctrl_cmd: true,
            lock_together: true,
            view_only: false,
            viewer: ViewerConfig::default(),
            wake_peer: true,
            copied_files_limit: 500 << 20,
            download_dir: None,
            send_microphone: false,
            show_indicator: true,
            auto_update: true,
            hotkey: HotkeyConfig::from(Hotkey::DEFAULT),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    /// A USB HID keyboard usage.
    pub key: u16,
}

impl From<Hotkey> for HotkeyConfig {
    fn from(h: Hotkey) -> Self {
        HotkeyConfig { ctrl: h.ctrl, alt: h.alt, shift: h.shift, meta: h.meta, key: h.hid }
    }
}

impl From<HotkeyConfig> for Hotkey {
    fn from(h: HotkeyConfig) -> Self {
        Hotkey { ctrl: h.ctrl, alt: h.alt, shift: h.shift, meta: h.meta, hid: h.key }
    }
}

impl Config {
    pub fn load(dir: &Path) -> Config {
        let mut config: Config = std::fs::read(dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if config.peers.is_empty()
            && let Some(id) = config.peer_id.clone()
        {
            let (name, hotkey) = (config.peer_name.clone(), Some(config.hotkey));
            config.peers.push(PeerConfig { id, name, hotkey, ..Default::default() });
        }
        config
    }

    pub fn peer(&self, id: &str) -> Option<&PeerConfig> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub fn peer_mut(&mut self, id: &str) -> Option<&mut PeerConfig> {
        self.peers.iter_mut().find(|p| p.id == id)
    }

    /// Adds a computer (or renames it, if it is there), with the first shortcut left.
    pub fn add_peer(&mut self, id: &str, name: &str) {
        if let Some(peer) = self.peer_mut(id) {
            peer.name = Some(name.into());
            return;
        }
        let hotkey = shortcuts().into_iter().find(|h| self.peers.iter().all(|p| p.hotkey != Some(*h)));
        self.peers.push(PeerConfig { id: id.into(), name: Some(name.into()), hotkey, ..Default::default() });
    }

    /// Gives a computer this shortcut (or none). Another one with the same loses it.
    pub fn set_hotkey(&mut self, id: &str, hotkey: Option<HotkeyConfig>) {
        for peer in &mut self.peers {
            if peer.id == id {
                peer.hotkey = hotkey;
            } else if hotkey.is_some() && peer.hotkey == hotkey {
                peer.hotkey = None;
            }
        }
    }

    /// Puts a computer past this side (or none), its desktop starting `offset` along it (none:
    /// centered). Another one there loses it.
    pub fn set_edge(&mut self, id: &str, side: Option<Side>, offset: Option<i32>) {
        let side = side.map(|s| s.name().to_string());
        for peer in &mut self.peers {
            if peer.id == id {
                (peer.edge, peer.edge_offset) = (side.clone(), offset);
            } else if side.is_some() && peer.edge == side {
                peer.edge = None;
            }
        }
    }

    pub fn save(&mut self, dir: &Path) {
        let first = self.peers.first().cloned().unwrap_or_default();
        self.peer_id = Some(first.id).filter(|id| !id.is_empty());
        self.peer_name = first.name;
        self.hotkey = first.hotkey.unwrap_or(self.hotkey);
        let result = std::fs::create_dir_all(dir)
            .and_then(|_| std::fs::write(dir.join("config.json"), serde_json::to_vec_pretty(self).unwrap_or_default()));
        if let Err(err) = result {
            tracing::warn!("saving settings: {err}");
        }
    }
}

impl Config {
    pub fn received_dir(&self) -> PathBuf {
        self.download_dir.clone().unwrap_or_else(downloads_dir)
    }
}

impl PeerConfig {
    pub fn side(&self) -> Option<Side> {
        Side::named(self.edge.as_deref()?)
    }
}

/// The shortcuts to choose from: Ctrl+Alt with K, J, 1, 2, 3 and 4. (The Linux app's
/// Settings record any other.)
pub fn shortcuts() -> Vec<HotkeyConfig> {
    [0x0E, 0x0D, 0x1E, 0x1F, 0x20, 0x21].map(|hid| Hotkey { hid, ..Hotkey::DEFAULT }.into()).into()
}

/// Settings and this machine's identity.
pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("KVM")
    } else if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(xdg).join("kvm")
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/kvm")
    }
}

/// The log file's folder.
pub fn log_dir() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("KVM")
    } else {
        config_dir()
    }
}

/// Where files from the peer go: the user's Downloads folder.
pub fn downloads_dir() -> PathBuf {
    if cfg!(windows) {
        return PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Downloads");
    }
    let xdg = std::process::Command::new("xdg-user-dir").arg("DOWNLOAD").output().ok();
    match xdg.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Downloads"),
    }
}

/// Where files copied on the peer wait to be pasted, a folder per transfer.
pub fn clipboard_dir() -> PathBuf {
    std::env::temp_dir().join("kvm-clipboard")
}

/// How this machine introduces itself to the peer.
pub fn computer_name() -> String {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string())
    };
    name.filter(|n| !n.is_empty()).unwrap_or_else(|| "PC".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kvm-config-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_only_computer_of_older_versions_is_kept() {
        let dir = dir("old");
        std::fs::write(
            dir.join("config.json"),
            r#"{"peer_id":"ab","peer_name":"Mac","hotkey":{"ctrl":true,"alt":false,"shift":true,"meta":false,"key":9}}"#,
        )
        .unwrap();
        let mut config = Config::load(&dir);
        let first = PeerConfig {
            id: "ab".into(),
            name: Some("Mac".into()),
            hotkey: Some(HotkeyConfig { ctrl: true, alt: false, shift: true, meta: false, key: 9 }),
            ..Default::default()
        };
        assert_eq!(config.peers, [first.clone()]);
        config.add_peer("cd", "Mini");
        config.save(&dir);
        // An older version still finds the first; this one finds both.
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(text.contains(r#""peer_id": "ab""#), "{text}");
        let second = PeerConfig {
            id: "cd".into(),
            name: Some("Mini".into()),
            hotkey: Some(shortcuts()[0]),
            ..Default::default()
        };
        assert_eq!(Config::load(&dir).peers, [first, second]);
        // The last one unpaired: nobody comes back.
        config.peers.clear();
        config.save(&dir);
        assert!(Config::load(&dir).peers.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_computer_has_a_shortcut_of_its_own() {
        let mut config = Config::default();
        config.add_peer("a", "A");
        config.add_peer("b", "B");
        assert_eq!(config.peer("a").unwrap().hotkey, Some(Hotkey::DEFAULT.into()));
        assert_ne!(config.peer("b").unwrap().hotkey, config.peer("a").unwrap().hotkey);
        config.set_hotkey("b", Some(Hotkey::DEFAULT.into()));
        assert_eq!(config.peer("a").unwrap().hotkey, None);
        config.set_edge("a", Some(Side::Left), Some(40));
        config.set_edge("b", Some(Side::Left), None);
        assert_eq!((config.peer("a").unwrap().side(), config.peer("b").unwrap().side()), (None, Some(Side::Left)));
        config.add_peer("a", "A2");
        assert_eq!(config.peers.len(), 2);
    }
}
