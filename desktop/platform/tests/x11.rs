//! Replaying input on a real X server and reading it back: run in the test desktop
//! (desktop/linux/test/run.sh), which sets KVM_X11_TESTS. Skipped elsewhere.
#![cfg(target_os = "linux")]

use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kvm_platform::cursor::CursorChange;
use kvm_platform::screen::ScreenHost;
use kvm_platform::video::ScreenParams;
use kvm_platform::{Copied, CursorSource, Injector};

/// One test at a time: they share the pointer and the keyboard.
fn desktop() -> Option<MutexGuard<'static, ()>> {
    static ONE: Mutex<()> = Mutex::new(());
    std::env::var_os("KVM_X11_TESTS")?;
    Some(ONE.lock().unwrap_or_else(|e| e.into_inner()))
}

fn sh(script: &str) -> String {
    let out = Command::new("sh").args(["-c", script]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(8), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pointer() -> (i32, i32) {
    let out = sh("xdotool getmouselocation --shell");
    let get = |k: &str| out.lines().find_map(|l| l.strip_prefix(k)).unwrap().parse().unwrap();
    (get("X="), get("Y="))
}

fn display(name: &str) -> kvm_platform::video::Display {
    kvm_platform::screen::displays().into_iter().find(|d| d.name == name).unwrap()
}

/// What a terminal (a real Xlib program) receives while `type_it` runs.
fn typed(type_it: impl FnOnce(&Injector)) -> String {
    let file = "/tmp/kvm-typed";
    let _ = std::fs::remove_file(file);
    let mut term = Command::new("xterm")
        .env("LC_ALL", "C.UTF-8")
        .args(["-u8", "-T", "kvm-typing", "-e", "sh", "-c"])
        .arg("stty -echo -icanon min 1; touch /tmp/kvm-typed; exec cat > /tmp/kvm-typed")
        .spawn()
        .unwrap();
    wait_for("the terminal", || {
        std::path::Path::new(file).exists() && !sh("xdotool search --name kvm-typing").is_empty()
    });
    sh("xdotool search --name kvm-typing windowactivate --sync windowfocus --sync");
    let injector = Injector::default();
    injector.begin();
    type_it(&injector);
    injector.end();
    // Until the terminal has caught up, however busy the machine is.
    let size = || std::fs::metadata(file).unwrap().len();
    let mut last = (size(), Instant::now());
    while last.1.elapsed() < Duration::from_millis(700) {
        std::thread::sleep(Duration::from_millis(50));
        if size() != last.0 {
            last = (size(), Instant::now());
        }
    }
    let _ = term.kill();
    let _ = term.wait();
    std::fs::read_to_string(file).unwrap()
}

#[test]
fn types_any_text() {
    let Some(_one) = desktop() else { return };
    let text = "Password: Perché No?! {[~#@]} àèìòù ß € Ω Жук 日本語 😀 the quick brown fox ABCxyz 0123456789";
    assert_eq!(typed(|i| i.text(text)), text);
}

#[test]
fn types_many_different_characters() {
    let Some(_one) = desktop() else { return };
    let text: String = (0x400u32..0x4A0).filter_map(char::from_u32).collect(); // more than there are spare keys
    assert_eq!(typed(|i| i.text(&text)), text);
}

#[test]
fn types_with_caps_lock_or_shift_on() {
    let Some(_one) = desktop() else { return };
    let caps = 0x39;
    let got = typed(|i| {
        i.key(caps, true);
        i.key(caps, false);
        i.text("abC é1");
        i.key(caps, true);
        i.key(caps, false);
        i.key(0xE1, true);
        i.text("xyZ,");
        i.key(0xE1, false);
        i.text("\tend\r\n");
    });
    assert_eq!(got, "abC é1xyZ,\tend\n");
}

#[test]
fn spare_keys_are_given_back() {
    let Some(_one) = desktop() else { return };
    let map = "xmodmap -pke | md5sum";
    let before = sh(map);
    typed(|i| i.text("日本語"));
    assert_eq!(sh(map), before);
}

#[test]
fn held_keys_are_released_at_the_end() {
    let Some(_one) = desktop() else { return };
    let injector = Injector::default();
    injector.begin();
    injector.warp(60000, 60000, 0);
    injector.key(0xE1, true);
    injector.button(0, true);
    let down = |device: &str| sh(&format!("xinput query-state '{device}' | grep -c '=down'"));
    let both = || (down("Virtual core XTEST keyboard"), down("Virtual core XTEST pointer"));
    assert_eq!(both(), ("1".into(), "1".into()));
    injector.end();
    assert_eq!(both(), ("0".into(), "0".into()));
}

#[test]
fn points_at_the_right_monitor() {
    let Some(_one) = desktop() else { return };
    let injector = Injector::default();
    injector.begin();
    let second = display("DUMMY1");
    injector.warp(0, 0, second.id);
    assert_eq!(pointer(), (1920, 56));
    injector.warp(32768, 32768, second.id);
    assert_eq!(pointer(), (1920 + 639, 56 + 511));
    injector.warp(65535, 0, 0);
    assert_eq!(pointer(), (1919, 0));
    // The gap above the second monitor can't be entered.
    assert_eq!(injector.motion(30, 0), None);
    assert_eq!(pointer(), (1919, 0));
}

#[test]
fn reports_leaving_past_an_edge() {
    let Some(_one) = desktop() else { return };
    let injector = Injector::default();
    injector.begin();
    injector.warp(0, 32768, 0);
    injector.confine(u32::MAX, 1);
    assert_eq!(injector.motion(-20, 0), None);
    let exit = injector.motion(-30, 0).unwrap();
    assert_eq!((exit.edge, exit.display), (0, display("DUMMY0").id));
    injector.end();
}

#[test]
fn switches_workspaces() {
    let Some(_one) = desktop() else { return };
    let current = || sh("xprop -root _NET_CURRENT_DESKTOP | grep -o '[0-9]*$'");
    let injector = Injector::default();
    injector.begin();
    injector.space_shortcut(0x4F);
    wait_for("the next workspace", || current() == "1");
    injector.space_shortcut(0x50);
    wait_for("the first workspace", || current() == "0");
}

#[test]
fn scrolls_and_zooms_in_notches() {
    let Some(_one) = desktop() else { return };
    let log = "/tmp/kvm-xev";
    let xev = format!("exec xev -name kvm-xev -geometry 600x600+100+100 > {log}");
    let mut xev = Command::new("sh").args(["-c", &xev]).spawn().unwrap();
    wait_for("xev", || !sh("xdotool search --name kvm-xev").is_empty());
    sh("xdotool search --name kvm-xev windowactivate --sync");
    let injector = Injector::default();
    injector.begin();
    injector.warp(13000, 25000, 0);
    std::thread::sleep(Duration::from_millis(200));
    injector.scroll(0, 45);
    injector.scroll(0, 45); // 90 pixels: 3 notches up
    injector.gesture(0, 1, 500);
    injector.gesture(0, 2, -2600); // zoom out 2, with Ctrl
    std::thread::sleep(Duration::from_millis(500));
    let _ = xev.kill();
    let _ = xev.wait();
    let events = std::fs::read_to_string(log).unwrap();
    let count = |state: &str, button: u8| {
        let what = format!("state {state}, button {button}");
        events.split("\n\n").filter(|e| e.contains("ButtonPress") && e.contains(&what)).count()
    };
    assert_eq!((count("0x0", 4), count("0x4", 5)), (3, 2), "{events}");
}

// MARK: Sharing the screen

type Payloads = std::sync::Arc<Mutex<Vec<Vec<u8>>>>;

fn view(change: impl FnOnce(&mut ScreenParams)) -> (ScreenHost, Payloads) {
    let mut params = ScreenParams {
        max_width: 1920, max_height: 1080, fps: 30, bitrate_kbps: 8000, display: 0, fit_host: 0, text_size: 0, draw_cursor: false,
    };
    change(&mut params);
    let payloads = Payloads::default();
    let to = payloads.clone();
    let sink = Box::new(move |payload, _| {
        to.lock().unwrap().push(payload);
        true
    });
    (ScreenHost::start(params, sink, Box::new(|| true)), payloads)
}

/// The picture last sent, as ffmpeg decodes it: (width, height, gray average 0..=255).
fn shown(payloads: &Payloads) -> (u32, u32, f64) {
    let mut stream = Vec::new();
    for payload in payloads.lock().unwrap().iter() {
        stream.extend(kvm_platform::video::unpack(payload).unwrap().2);
    }
    std::fs::write("/tmp/kvm-shown.h264", stream).unwrap();
    sh("rm -f /tmp/kvm-shown.png; ffmpeg -v error -i /tmp/kvm-shown.h264 -update 1 /tmp/kvm-shown.png");
    let out = sh("convert /tmp/kvm-shown.png -format '%w %h %[fx:mean*255]' info:");
    let v: Vec<f64> = out.split(' ').map(|v| v.parse().unwrap()).collect();
    (v[0] as u32, v[1] as u32, v[2])
}

/// Every monitor's name and place.
fn arrangement() -> Vec<(String, i32, i32, u32, u32, bool)> {
    let all = kvm_platform::screen::displays();
    all.into_iter().map(|d| (d.name, d.left, d.top, d.width, d.height, d.main)).collect()
}

#[test]
fn shares_what_is_drawn() {
    let Some(_one) = desktop() else { return };
    sh("xsetroot -solid '#202020'");
    let (host, payloads) = view(|_| {});
    wait_for("a frame", || !payloads.lock().unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(500));
    let (w, h, gray) = shown(&payloads);
    assert!((w, h) == (1920, 1080) && (gray - 32.0).abs() < 4.0, "{w}x{h} {gray}");
    // Nothing drawn: nothing sent.
    let before = payloads.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(payloads.lock().unwrap().len(), before);
    sh("xsetroot -solid '#c0c0c0'");
    std::thread::sleep(Duration::from_millis(500));
    let (_, _, gray) = shown(&payloads);
    assert!((gray - 192.0).abs() < 4.0, "{gray}");
    drop(host);
}

#[test]
fn lays_out_the_desktop_for_the_viewer_and_puts_it_back() {
    let Some(_one) = desktop() else { return };
    let before = arrangement();
    let (host, payloads) = view(|p| (p.fit_host, p.max_width, p.max_height) = (2, 1194, 834));
    let main = || arrangement().into_iter().find(|d| d.5).unwrap();
    wait_for("the viewer's shape", || main() != before[0]);
    let (_, _, _, w, h, _) = main();
    assert!((w as f64 / h as f64 - 1194.0 / 834.0).abs() < 0.02, "{w}x{h}");
    // The second monitor still touches the first.
    assert_eq!(arrangement().iter().find(|d| d.0 == "DUMMY1").unwrap().1, w as i32);
    wait_for("a frame", || !payloads.lock().unwrap().is_empty());
    let (sw, sh, _) = shown(&payloads);
    assert!(sw <= 1194 && sh <= 834 && (sw as f64 / sh as f64 - 1194.0 / 834.0).abs() < 0.02, "{sw}x{sh}");
    drop(host);
    assert_eq!(arrangement(), before);

    let (host, _payloads) = view(|p| (p.fit_host, p.max_width, p.max_height) = (3, 1194, 834));
    wait_for("an extra screen", || arrangement().len() == before.len() + 1);
    let extra = main();
    assert_eq!(extra.1, 3200, "past the others: {extra:?}");
    drop(host);
    assert_eq!(arrangement(), before);
}

#[test]
fn follows_the_pointer_for_the_viewer() {
    let Some(_one) = desktop() else { return };
    let changes = std::sync::Arc::new(Mutex::new(Vec::new()));
    let to = changes.clone();
    let source = CursorSource::start(0, Box::new(move |c| {
        to.lock().unwrap().push(c);
        true
    }));
    assert!(source.is_some());
    sh("xdotool mousemove 960 540");
    let last = || changes.lock().unwrap().iter().rev().find(|c| matches!(c, CursorChange::Position { .. })).cloned();
    wait_for("the middle", || {
        matches!(last(), Some(CursorChange::Position { x: 32000..=33500, y: 32000..=33500, visible: true, shape: 1.. }))
    });
    sh("xdotool mousemove 2000 500");
    wait_for("leaving the display", || matches!(last(), Some(CursorChange::Position { visible: false, .. })));
    let changes = changes.lock().unwrap();
    let look = changes.iter().find_map(|c| if let CursorChange::Look(l) = c { Some(l) } else { None }).unwrap();
    assert!(look.png.starts_with(b"\x89PNG") && look.width > 0 && look.display_width == 1920);
}

#[test]
fn sends_what_is_played() {
    let Some(_one) = desktop() else { return };
    let payloads = Payloads::default();
    let to = payloads.clone();
    let sound = kvm_platform::sound::SystemSound::start(std::sync::Arc::new(move |p| to.lock().unwrap().push(p)));
    assert!(sound.is_some());
    let mut tone = Command::new("sh")
        .args(["-c", "exec ffmpeg -v error -re -f lavfi -i sine=frequency=440:duration=6 -ac 2 -f pulse kvm-test"])
        .spawn()
        .unwrap();
    wait_for("sound", || payloads.lock().unwrap().iter().filter(|p| p.len() > 100).count() > 50);
    let _ = tone.kill();
    let _ = tone.wait();
    let payloads = payloads.lock().unwrap();
    assert!(payloads.iter().all(|p| p[0] == 2), "Opus packets"); // see docs/protocol.md, Sound
}

// MARK: Clipboard, presence

#[test]
fn reads_every_form_of_a_copy() {
    let Some(_one) = desktop() else { return };
    let mut board = kvm_platform::clipboard::Clipboard::new().unwrap();
    let copied = |board: &mut kvm_platform::clipboard::Clipboard| {
        wait_for("the copy", || board.changed());
        board.read()
    };
    sh("printf 'perché 😀' | xclip -selection clipboard -t UTF8_STRING >/dev/null 2>&1");
    assert_eq!(copied(&mut board), Some(Copied { text: Some("perché 😀".into()), ..Default::default() }));
    // Bigger than one go: in pieces.
    sh("convert -size 1500x1000 plasma:fractal -depth 8 PNG32:/tmp/big.png; exec xclip -selection clipboard -t image/png /tmp/big.png >/dev/null 2>&1");
    let png = std::fs::read("/tmp/big.png").unwrap();
    assert!(png.len() > 1_000_000);
    assert!(copied(&mut board).unwrap().png.as_deref() == Some(&png[..]));

    // What a peer copied: pasteable, and not taken for a copy made here.
    let pasted = |target: &str| sh(&format!("xclip -o -selection clipboard -t {target}"));
    board.set(&Copied { text: Some("ciao".into()), html: Some("<b>ciao</b>".into()), ..Default::default() });
    assert_eq!(pasted("UTF8_STRING"), "ciao");
    assert!(pasted("text/html").contains("<b>ciao</b>"));
    board.set(&Copied { png: Some(png), ..Default::default() });
    sh("xclip -o -selection clipboard -t image/png > /tmp/pasted.png");
    assert_eq!(sh("compare -metric AE /tmp/big.png /tmp/pasted.png null: 2>&1"), "0");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!board.changed());
    sh("printf again | xclip -selection clipboard >/dev/null 2>&1");
    assert_eq!(copied(&mut board).unwrap().text.as_deref(), Some("again"));
}

/// Offers a password the way KeePassXC and others do.
#[test]
fn copied_passwords_stay_here() {
    let Some(_one) = desktop() else { return };
    let mut board = kvm_platform::clipboard::Clipboard::new().unwrap();
    // xclip answers every target alike, so its content is both the secret and the mark.
    sh("printf secret | xclip -selection clipboard -t x-kde-passwordManagerHint >/dev/null 2>&1");
    wait_for("the copy", || board.changed());
    assert_eq!(board.read(), None);
}

#[test]
fn says_who_is_using_the_computer() {
    let Some(_one) = desktop() else { return };
    let clicked = std::sync::Arc::new(Mutex::new(Vec::new()));
    let to = clicked.clone();
    let act: kvm_platform::indicator::OnTakeBack = std::sync::Arc::new(move |id: &str| to.lock().unwrap().push(id.to_string()));
    let notice = |id: &str, text: &str| kvm_platform::indicator::Notice { id: id.into(), text: text.into() };
    kvm_platform::indicator::show(
        vec![notice("mac", "MacBook di Zoë is controlling this computer"), notice("phone", "iPhone is viewing this screen")],
        act.clone(),
    );
    let windows = || sh("xdotool search --name 'KVM indicator'").lines().count();
    wait_for("both panels", || windows() == 2);
    std::thread::sleep(Duration::from_millis(300));
    if let Ok(dir) = std::env::var("KVM_PICTURES") {
        sh(&format!("import -window root -crop 640x140+1280+0 {dir}/indicator.png"));
    }
    // The second one's button, near its right end.
    sh("xdotool mousemove 1870 79 click 1");
    wait_for("the click", || !clicked.lock().unwrap().is_empty());
    assert_eq!(*clicked.lock().unwrap(), ["phone"]);
    kvm_platform::indicator::show(Vec::new(), act);
    wait_for("no panels", || windows() == 0);
}

/// A stand-in for logind, on the test desktop's bus.
mod logind {
    use zbus::zvariant::{ObjectPath, OwnedObjectPath};

    pub struct Manager;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        fn get_session(&self, _id: &str) -> OwnedObjectPath {
            ObjectPath::try_from("/org/freedesktop/login1/session/_31").unwrap().into()
        }
    }

    pub struct Session {
        pub locked: bool,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl Session {
        async fn lock(&mut self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
            self.locked = true;
            let _ = self.locked_hint_changed(&emitter).await;
        }

        #[zbus(property)]
        fn locked_hint(&self) -> bool {
            self.locked
        }
    }
}

#[test]
fn notices_the_screen_locking() {
    let Some(_one) = desktop() else { return };
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    // SAFETY: the other tests, which might read the environment, wait their turn.
    unsafe {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", address);
        std::env::set_var("XDG_SESSION_ID", "1");
    }
    let _logind = zbus::blocking::connection::Builder::session()
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at("/org/freedesktop/login1", logind::Manager)
        .unwrap()
        .serve_at("/org/freedesktop/login1/session/_31", logind::Session { locked: false })
        .unwrap()
        .build()
        .unwrap();
    let locks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let count = locks.clone();
    kvm_platform::presence::watch_lock(std::sync::Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    std::thread::sleep(Duration::from_millis(500));
    Injector::default().lock_screen();
    wait_for("the lock", || locks.load(std::sync::atomic::Ordering::SeqCst) == 1);
    // A screensaver that only says so on the session bus.
    sh("dbus-send --session --type=signal /org/cinnamon/ScreenSaver org.cinnamon.ScreenSaver.ActiveChanged boolean:true");
    wait_for("the other lock", || locks.load(std::sync::atomic::Ordering::SeqCst) == 2);
}

#[test]
fn wakes_the_display() {
    let Some(_one) = desktop() else { return };
    let on = || sh("xset q | grep -c 'Monitor is On'") == "1";
    kvm_platform::presence::wake_display(); // harmless in any case
    if sh("xset q | grep -c 'not have the DPMS'") == "1" {
        eprintln!("not tested: this X server can't turn the display off");
        return;
    }
    sh("xset +dpms dpms 600 600 600; xset dpms force off");
    assert!(!on());
    kvm_platform::presence::wake_display();
    assert!(on());
}
