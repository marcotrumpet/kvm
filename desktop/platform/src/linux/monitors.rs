//! The monitors, as RandR lists them.

use std::sync::atomic::{AtomicU32, Ordering};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::video::Display;

/// The monitor added for a viewer (see [`super::layout`]): the main one while it exists.
pub static EXTENDED: AtomicU32 = AtomicU32::new(0);

/// The monitors, or the whole screen as one. Ids are their names' atoms: never 0, and the
/// same for as long as the X server runs, whichever others come and go.
pub fn list(conn: &RustConnection, screen: usize) -> Vec<Display> {
    let root = conn.setup().roots[screen].root;
    let listed = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.monitors)
        .unwrap_or_default();
    // The setup's size is from when we connected.
    let desktop = conn.get_geometry(root).ok().and_then(|c| c.reply().ok()).map(|g| (g.width as u32, g.height as u32));
    if listed.is_empty() {
        let (width, height) = desktop.unwrap_or((1, 1));
        return vec![Display { id: 1, name: "Screen".into(), left: 0, top: 0, width, height, main: true }];
    }
    let extended = EXTENDED.load(Ordering::Acquire);
    let has_extended = listed.iter().any(|m| m.name == extended);
    let any_primary = listed.iter().any(|m| m.primary);
    listed
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let name = conn
                .get_atom_name(m.name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                .unwrap_or_else(|| format!("Monitor {}", i + 1));
            Display {
                id: m.name,
                name,
                left: m.x as i32,
                top: m.y as i32,
                // A scaled monitor can be said to be a pixel larger than the desktop, where
                // there is nothing to copy.
                width: within(m.x, m.width, desktop.map(|d| d.0)),
                height: within(m.y, m.height, desktop.map(|d| d.1)),
                main: match (has_extended, any_primary) {
                    (true, _) => m.name == extended,
                    (false, true) => m.primary,
                    (false, false) => i == 0,
                },
            }
        })
        .collect()
}

fn within(at: i16, size: u16, desktop: Option<u32>) -> u32 {
    let room = desktop.map_or(u32::MAX, |d| (d as i64 - at as i64).clamp(1, u32::MAX as i64) as u32);
    (size as u32).min(room)
}
