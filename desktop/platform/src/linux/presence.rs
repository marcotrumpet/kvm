//! Locking the screen and noticing when it locks (logind, screensavers), waking the display,
//! and this computer's address for Wake-on-LAN.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use x11rb::protocol::dpms::{ConnectionExt as _, DPMSMode};
use x11rb::protocol::xproto::{ConnectionExt as _, ScreenSaver};
use x11rb::rust_connection::RustConnection;
use zbus::blocking::{Connection as Bus, MessageIterator, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const LOGIND: &str = "org.freedesktop.login1";
const SESSION: &str = "org.freedesktop.login1.Session";

/// Locks the screen now.
pub fn lock() {
    std::thread::spawn(|| {
        if let Err(err) = lock_session() {
            tracing::info!("locking through logind: {err}; trying xdg-screensaver");
            let _ = std::process::Command::new("xdg-screensaver").arg("lock").status();
        }
    });
}

fn lock_session() -> anyhow::Result<()> {
    let bus = Bus::system()?;
    let session = session(&bus)?;
    session.call::<_, _, ()>("Lock", &())?;
    // Nothing may be listening (a window manager without a locker).
    std::thread::sleep(Duration::from_secs(2));
    anyhow::ensure!(session.get_property::<bool>("LockedHint")?, "nothing locked the screen");
    Ok(())
}

/// The desktop session this runs in (or, started outside of it, the user's).
fn session(bus: &Bus) -> zbus::Result<Proxy<'static>> {
    let manager = Proxy::new(bus, LOGIND, "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    let own = std::env::var("XDG_SESSION_ID")
        .ok()
        .and_then(|id| manager.call::<_, _, OwnedObjectPath>("GetSession", &(id,)).ok());
    let path = match own {
        Some(path) => path,
        None => {
            let user = Proxy::new(bus, LOGIND, "/org/freedesktop/login1/user/self", "org.freedesktop.login1.User")?;
            user.get_property::<(String, OwnedObjectPath)>("Display")?.1
        }
    };
    // Uncached: asked again to see it change.
    zbus::blocking::proxy::Builder::new(bus)
        .destination(LOGIND)?
        .path(path)?
        .interface(SESSION)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
}

/// Calls `on_locked` (on a thread of its own) each time the screen locks.
pub fn watch_lock(on_locked: Arc<dyn Fn() + Send + Sync>) {
    let from_desktop = on_locked.clone();
    let watch = |name: &str, watching: Box<dyn Fn() -> zbus::Result<()> + Send>| {
        let what = name.to_string();
        let _ = std::thread::Builder::new().name("lock".into()).spawn(move || {
            if let Err(err) = watching() {
                tracing::info!("not told when the screen locks by {what}: {err}");
            }
        });
    };
    // GNOME, KDE and most lockers say so to logind.
    watch("logind", Box::new(move || watch_logind(&*on_locked)));
    // Cinnamon's and MATE's only on the session bus.
    watch("the screensaver", Box::new(move || watch_screensaver(&*from_desktop)));
}

fn watch_logind(on_locked: &dyn Fn()) -> zbus::Result<()> {
    let bus = Bus::system()?;
    let session = session(&bus)?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIND)?
        .path(session.path().to_owned())?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .build();
    let mut locked = false;
    for message in MessageIterator::for_match_rule(rule, &bus, None)? {
        type Changed = (String, std::collections::HashMap<String, OwnedValue>, Vec<String>);
        let message = message?;
        let body = message.body();
        let Ok((_, changed, dropped)) = body.deserialize::<Changed>() else { continue };
        let hint = match changed.get("LockedHint") {
            Some(value) => bool::try_from(value).ok(),
            None if dropped.iter().any(|name| name == "LockedHint") => session.get_property("LockedHint").ok(),
            None => None,
        };
        if let Some(now) = hint {
            if now && !locked {
                on_locked();
            }
            locked = now;
        }
    }
    Ok(())
}

fn watch_screensaver(on_locked: &dyn Fn()) -> zbus::Result<()> {
    let bus = Bus::session()?;
    let rule =
        zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).member("ActiveChanged")?.build();
    for message in MessageIterator::for_match_rule(rule, &bus, None)? {
        let message = message?;
        let header = message.header();
        let known = header.interface().is_some_and(|i| ["org.cinnamon.ScreenSaver", "org.mate.ScreenSaver"].contains(&i.as_str()));
        if known && message.body().deserialize::<bool>().unwrap_or(false) {
            on_locked();
        }
    }
    Ok(())
}

/// Turns the display on, as if someone touched this computer.
pub fn wake_display() {
    let Ok((conn, _)) = RustConnection::connect(None) else { return };
    let _ = wake(&conn);
}

pub fn wake(conn: &RustConnection) -> anyhow::Result<()> {
    conn.force_screen_saver(ScreenSaver::RESET)?.check()?;
    if conn.dpms_capable()?.reply()?.capable {
        let info = conn.dpms_info()?.reply()?;
        if info.state && info.power_level != DPMSMode::ON {
            conn.dpms_force_level(DPMSMode::ON)?.check()?;
        }
    }
    Ok(())
}

/// The address of the network card in use (6 bytes), for waking this computer over the
/// network.
pub fn mac_address() -> Option<Vec<u8>> {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    find_mac(&routes, Path::new("/sys/class/net"))
}

/// `routes` as in /proc/net/route. Real cards only: not a VPN's or a container's.
fn find_mac(routes: &str, net: &Path) -> Option<Vec<u8>> {
    let mut defaults: Vec<(u32, String)> = routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            (f.len() > 6 && f[1] == "00000000").then(|| (f[6].parse().unwrap_or(u32::MAX), f[0].to_string()))
        })
        .collect();
    defaults.sort();
    let mut others: Vec<String> = std::fs::read_dir(net)
        .map(|dir| dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    others.retain(|name| {
        std::fs::read_to_string(net.join(name).join("operstate")).is_ok_and(|state| state.trim() == "up")
    });
    others.sort();
    defaults.into_iter().map(|d| d.1).chain(others).find_map(|name| {
        let card = net.join(name);
        if !card.join("device").exists() {
            return None;
        }
        let text = std::fs::read_to_string(card.join("address")).ok()?;
        let mac: Vec<u8> = text.trim().split(':').filter_map(|b| u8::from_str_radix(b, 16).ok()).collect();
        (mac.len() == 6 && mac.iter().any(|b| *b != 0)).then_some(mac)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_card_behind_the_default_route() {
        let net = std::env::temp_dir().join(format!("kvm-net-{}", std::process::id()));
        for (name, mac, real) in [("tun0", "00:00:00:00:00:00", false), ("wlan0", "0a:0b:0c:0d:0e:0f", true), ("enp3s0", "a8:a1:59:01:02:ff", true)] {
            std::fs::create_dir_all(net.join(name)).unwrap();
            std::fs::write(net.join(name).join("address"), format!("{mac}\n")).unwrap();
            std::fs::write(net.join(name).join("operstate"), "up\n").unwrap();
            if real {
                std::fs::create_dir_all(net.join(name).join("device")).unwrap();
            }
        }
        let head = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n";
        let line = |name: &str, metric: u32| format!("{name}\t00000000\t0101A8C0\t0003\t0\t0\t{metric}\t00000000\n");
        let routes = format!("{head}{}{}{}", line("wlan0", 600), line("tun0", 50), line("enp3s0", 100));
        assert_eq!(find_mac(&routes, &net), Some(vec![0xa8, 0xa1, 0x59, 1, 2, 0xff]));
        assert_eq!(find_mac(&format!("{head}{}", line("tun0", 50)), &net), Some(vec![0xa8, 0xa1, 0x59, 1, 2, 0xff]));
        std::fs::remove_dir_all(net).unwrap();
    }
}
