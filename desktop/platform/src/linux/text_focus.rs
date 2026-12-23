//! Whether a click of the peer's went into a text field, so an iPhone or iPad can bring up
//! its keyboard. The Mac asks its accessibility API; here many programs (all Chromium ones:
//! browsers, Electron) only answer if accessibility was on before they started. The pointer
//! tells for every one of them: it is an I-beam over text. Text that can only be selected
//! looks the same.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

use super::{X, x};

/// Programs change the pointer once they have seen it move: a tap moves it there and clicks
/// at once.
const SETTLE: Duration = Duration::from_millis(200);
/// Further than this between press and release is a drag (selecting text), not a click.
const CLICK_PIXELS: i32 = 6;

/// Follows the peer's left button.
#[derive(Default)]
pub struct ClickWatch {
    pressed_at: Mutex<Option<(i16, i16)>>,
    /// The latest click: an earlier one still settling has nothing to say any more.
    clicks: std::sync::Arc<AtomicU32>,
}

impl ClickWatch {
    /// Call after the press or release was injected. `tell` hears, a little after a click,
    /// whether it was on text; nothing if the pointer doesn't say.
    pub fn button(&self, down: bool, tell: impl FnOnce(bool) + Send + 'static) {
        let Some(x) = x() else { return };
        let at = pointer(x);
        let mut pressed = self.pressed_at.lock().unwrap();
        if down {
            *pressed = at;
            return;
        }
        let (Some(from), Some(to)) = (pressed.take(), at) else { return };
        let moved = (from.0 as i32 - to.0 as i32).abs().max((from.1 as i32 - to.1 as i32).abs());
        if moved > CLICK_PIXELS {
            return;
        }
        let click = self.clicks.fetch_add(1, Ordering::AcqRel) + 1;
        let clicks = self.clicks.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SETTLE);
            if clicks.load(Ordering::Acquire) == click
                && let Some(text) = over_text(x)
            {
                tell(text);
            }
        });
    }
}

fn pointer(x: &X) -> Option<(i16, i16)> {
    let p = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    Some((p.root_x, p.root_y))
}

/// Whether the pointer is an I-beam. None if it is hidden.
fn over_text(x: &X) -> Option<bool> {
    x.conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
    let c = x.conn.xfixes_get_cursor_image_and_name().ok()?.reply().ok()?;
    let opaque: Vec<bool> = c.cursor_image.iter().map(|argb| argb >> 24 > 0x60).collect();
    if !opaque.contains(&true) {
        return None;
    }
    let name = String::from_utf8_lossy(&c.name).to_lowercase();
    if !name.is_empty() {
        return Some(matches!(name.as_str(), "xterm" | "text" | "ibeam" | "vertical-text"));
    }
    // Some programs load their pointers themselves, without the name.
    Some(is_ibeam(&opaque, c.width as usize))
}

/// A thin upright line with a wider end at the top and at the bottom. The arrow for resizing
/// up and down is as tall, but pointed.
fn is_ibeam(opaque: &[bool], width: usize) -> bool {
    if width == 0 {
        return false;
    }
    // Each row's first and last opaque pixel, without the empty rows around the picture.
    let rows: Vec<Option<(usize, usize)>> =
        opaque.chunks(width).map(|r| Some((r.iter().position(|&o| o)?, r.iter().rposition(|&o| o)?))).collect();
    let (Some(top), Some(bottom)) = (rows.iter().position(Option::is_some), rows.iter().rposition(Option::is_some)) else {
        return false;
    };
    let Some(rows) = rows[top..=bottom].iter().copied().collect::<Option<Vec<_>>>() else { return false };
    let height = rows.len();
    let across = |r: &[(usize, usize)]| r.iter().map(|(a, b)| b - a + 1).max().unwrap_or(0);
    let end = (height / 5).max(1);
    let (head, stem, foot) = (&rows[..end], &rows[height * 3 / 10..height * 7 / 10], &rows[height - end..]);
    let widest = across(&rows);
    height >= 9
        && widest * 10 <= height * 8
        && across(stem) * 5 <= height * 2
        && across(head) > across(stem)
        && across(foot) > across(stem)
        // Its ends are widest near the very tips.
        && across(&rows[..(height / 8).max(2)]) * 3 >= widest * 2
        && across(&rows[height - (height / 8).max(2)..]) * 3 >= widest * 2
}

#[cfg(test)]
mod tests {
    use super::is_ibeam;

    fn shape(rows: &[&str]) -> bool {
        let opaque: Vec<bool> = rows.iter().flat_map(|r| r.bytes().map(|b| b == b'#')).collect();
        is_ibeam(&opaque, rows[0].len())
    }

    #[test]
    fn tells_an_ibeam_from_other_pointers() {
        let ibeam = [
            "...........", "..###.###..", "..#######..", "....###....", "....###....", "....###....", "....###....",
            "....###....", "....###....", "....###....", "....###....", "....###....", "....###....", "..#######..",
            "..###.###..", "...........",
        ];
        assert!(shape(&ibeam));
        let resize = [
            ".....#.....", "....###....", "...#####...", "..#######..", "....###....", "....###....", "....###....",
            "....###....", "....###....", "....###....", "....###....", "..#######..", "...#####...", "....###....",
            ".....#.....",
        ];
        assert!(!shape(&resize));
        let arrow = [
            "#.........", "##........", "###.......", "####......", "#####.....", "######....", "#######...", "########..",
            "#########.", "######....", "##.###....", "#...###...", "....###...", ".....##...",
        ];
        assert!(!shape(&arrow));
        assert!(!shape(&["...", "..."]));
    }
}
