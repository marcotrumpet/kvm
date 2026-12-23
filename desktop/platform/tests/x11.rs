//! Replaying input on a real X server and reading it back: run in the test desktop
//! (desktop/linux/test/run.sh), which sets KVM_X11_TESTS. Skipped elsewhere.
#![cfg(target_os = "linux")]

use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kvm_platform::Injector;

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
    std::thread::sleep(Duration::from_millis(500));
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
