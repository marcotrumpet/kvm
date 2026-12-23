//! The peer's pointer as the viewer draws it over the picture (as in the Mac app): from the
//! peer's positions and, while controlling, this side's own motion as it is sent, so it
//! moves without waiting for the network; the peer's positions then correct it.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::cursor::CursorLook;

struct Look {
    info: CursorLook,
    /// Straight alpha.
    rgba: Vec<u8>,
    width: usize,
    height: usize,
}

#[derive(Default)]
pub struct RemoteCursor {
    looks: BTreeMap<u32, Look>,
    shape: u32,
    /// Fractions of the display viewed, from its top left.
    position: Option<(f64, f64)>,
    visible: bool,
    /// Put there by this side: the peer's positions from before it got there are ignored
    /// until then.
    jumped: Option<((f64, f64), Instant)>,
}

/// A position from the peer (the core's `Event::Cursor`).
#[derive(Debug, Clone, Copy)]
pub struct Position {
    /// Fractions 0..=65535.
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub shape: u32,
    /// Motion sent since the peer read it, in its pixels.
    pub pending: (i64, i64),
}

/// A part of the picture, in its pixels (it can stick out).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: usize,
    pub height: usize,
}

impl Area {
    /// What of it is in a `width` x `height` picture.
    pub fn within(self, width: usize, height: usize) -> Option<Area> {
        let (left, top) = (self.x.max(0), self.y.max(0));
        let right = (self.x + self.width as i32).min(width as i32);
        let bottom = (self.y + self.height as i32).min(height as i32);
        (right > left && bottom > top).then(|| Area {
            x: left,
            y: top,
            width: (right - left) as usize,
            height: (bottom - top) as usize,
        })
    }
}

fn clamp((x, y): (f64, f64)) -> (f64, f64) {
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

impl RemoteCursor {
    /// `rgba`: `info`'s PNG, decoded.
    pub fn set_look(&mut self, info: CursorLook, rgba: Vec<u8>, width: usize, height: usize) {
        if rgba.len() < width * height * 4 || width == 0 || height == 0 {
            return;
        }
        // A few are kept, for a position that refers to the previous one.
        if self.looks.len() >= 8 {
            self.looks.pop_first();
        }
        self.looks.insert(info.shape, Look { info, rgba, width, height });
    }

    /// The peer's current look, or until it arrives (positions can overtake it) the newest.
    fn look(&self) -> Option<&Look> {
        self.looks.get(&self.shape).or_else(|| self.looks.values().next_back())
    }

    /// The display's size in the pixels motion is in.
    fn display(&self) -> Option<(f64, f64)> {
        let info = &self.look()?.info;
        (info.display_width > 0 && info.display_height > 0).then_some((info.display_width as f64, info.display_height as f64))
    }

    /// `controlling`: this side moves it.
    pub fn update(&mut self, p: Position, controlling: bool) {
        self.shape = p.shape;
        self.visible = p.visible;
        let mut target = (p.x as f64 / 65535.0, p.y as f64 / 65535.0);
        if let Some((point, until)) = self.jumped {
            if Instant::now() < until && (target.0 - point.0).hypot(target.1 - point.1) > 0.01 {
                return;
            }
            self.jumped = None;
        }
        if controlling && let Some((w, h)) = self.display() {
            target = clamp((target.0 + p.pending.0 as f64 / w, target.1 + p.pending.1 as f64 / h));
        }
        self.position = Some(match self.position {
            // Small differences (timing, rounding) are eased out rather than shown as a jump.
            Some(now) if controlling && p.visible && (target.0 - now.0).hypot(target.1 - now.1) <= 0.05 => {
                ((now.0 + target.0) / 2.0, (now.1 + target.1) / 2.0)
            }
            _ => target,
        });
    }

    /// This side just sent this motion. Returns whether the pointer moved.
    pub fn moved(&mut self, dx: i64, dy: i64) -> bool {
        let (Some(p), Some((w, h))) = (self.position, self.display()) else { return false };
        self.position = Some(clamp((p.0 + dx as f64 / w, p.1 + dy as f64 / h)));
        true
    }

    /// This side put the peer's pointer there (fractions 0..=65535).
    pub fn jump(&mut self, x: u16, y: u16) {
        if self.position.is_none() {
            return; // it is in the picture
        }
        let point = (x as f64 / 65535.0, y as f64 / 65535.0);
        self.position = Some(point);
        self.visible = true;
        self.jumped = Some((point, Instant::now() + Duration::from_millis(500)));
    }

    /// Where it goes on a picture shown at this size.
    pub fn area(&self, width: usize, height: usize) -> Option<Area> {
        let ((px, py), look, (dw, dh)) = (self.position?, self.look()?, self.display()?);
        if !self.visible {
            return None;
        }
        let w = look.info.width as f64 / dw * width as f64;
        let h = look.info.height as f64 / dh * height as f64;
        let hot = (look.info.hot_x as f64 / look.width as f64 * w, look.info.hot_y as f64 / look.height as f64 * h);
        Some(Area {
            x: (px * width as f64 - hot.0).round() as i32,
            y: (py * height as f64 - hot.1).round() as i32,
            width: (w.round() as usize).max(1),
            height: (h.round() as usize).max(1),
        })
    }

    /// Draws it, at `at`, on `part` of the picture (BGRA rows of that part only).
    pub fn draw(&self, at: Area, part: Area, bgra: &mut [u8]) {
        let Some(look) = self.look() else { return };
        // Each pixel is the average of the look's under it: they have more of them, often.
        let span = |n: usize, of: usize, size: usize| {
            let start = n * size / of;
            (start, ((n + 1) * size).div_ceil(of).clamp(start + 1, size.max(start + 1)))
        };
        for row in 0..at.height {
            let y = at.y + row as i32 - part.y;
            if y < 0 || y >= part.height as i32 {
                continue;
            }
            let (top, bottom) = span(row, at.height, look.height);
            for column in 0..at.width {
                let x = at.x + column as i32 - part.x;
                if x < 0 || x >= part.width as i32 {
                    continue;
                }
                let (left, right) = span(column, at.width, look.width);
                let (mut sum, mut count) = ([0u32; 4], 0u32);
                for sy in top..bottom {
                    for px in look.rgba[(sy * look.width + left) * 4..(sy * look.width + right) * 4].chunks_exact(4) {
                        let alpha = px[3] as u32;
                        for c in 0..3 {
                            sum[c] += px[c] as u32 * alpha;
                        }
                        sum[3] += alpha;
                        count += 1;
                    }
                }
                if sum[3] == 0 {
                    continue;
                }
                let alpha = sum[3] / count; // 0..=255
                let under = &mut bgra[(y as usize * part.width + x as usize) * 4..][..3];
                for c in 0..3 {
                    let over = sum[c] / count; // times 255
                    let under = &mut under[2 - c];
                    *under = ((over + *under as u32 * (255 - alpha)) / 255).min(255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x4 look, 2x2 on a 100x100 display, white with a transparent right half.
    fn cursor() -> RemoteCursor {
        let info = CursorLook {
            shape: 1,
            hot_x: 0,
            hot_y: 0,
            width: 2,
            height: 2,
            display_width: 100,
            display_height: 100,
            png: Vec::new(),
        };
        let rgba = (0..16).flat_map(|i| [255, 255, 255, if i % 4 < 2 { 255 } else { 0 }]).collect();
        let mut c = RemoteCursor::default();
        c.set_look(info, rgba, 4, 4);
        c
    }

    fn at(x: f64, y: f64, pending: (i64, i64)) -> Position {
        Position { x: (x * 65535.0) as u16, y: (y * 65535.0) as u16, visible: true, shape: 1, pending }
    }

    #[test]
    fn motion_shows_at_once_and_positions_correct_it() {
        let mut c = cursor();
        assert!(!c.moved(5, 0)); // the peer draws it
        c.update(at(0.5, 0.5, (0, 0)), true);
        assert!(c.moved(10, 0));
        assert_eq!(c.area(100, 100).unwrap().x, 60);
        // The peer hadn't applied it yet: it stays there.
        c.update(at(0.5, 0.5, (10, 0)), true);
        assert_eq!(c.area(100, 100).unwrap().x, 60);
        c.update(at(0.2, 0.5, (0, 0)), true); // far off: right there
        assert_eq!(c.area(100, 100).unwrap().x, 20);
    }

    #[test]
    fn positions_from_before_a_jump_are_ignored() {
        let mut c = cursor();
        c.update(at(0.1, 0.1, (0, 0)), false);
        c.jump(32768, 32768);
        c.update(at(0.1, 0.1, (0, 0)), false);
        assert_eq!(c.area(100, 100).unwrap().x, 50);
        c.update(at(0.5, 0.5, (0, 0)), false);
        c.update(at(0.1, 0.1, (0, 0)), false);
        assert_eq!(c.area(100, 100).unwrap().x, 10);
    }

    #[test]
    fn draws_over_part_of_the_picture() {
        let mut c = cursor();
        c.update(at(0.5, 0.5, (0, 0)), false);
        let area = c.area(200, 200).unwrap();
        assert_eq!(area, Area { x: 100, y: 100, width: 4, height: 4 });
        // The part drawn begins one pixel into it.
        let part = Area { x: 101, y: 101, width: 4, height: 4 };
        let mut bgra = vec![10u8; 4 * 4 * 4];
        c.draw(area, part, &mut bgra);
        assert_eq!(bgra[..3], [255, 255, 255]);
        assert_eq!(bgra[4..7], [10, 10, 10]); // transparent there
        assert_eq!(bgra[3 * 16..3 * 16 + 3], [10, 10, 10]); // below it
    }

    #[test]
    fn areas_are_cut_at_the_edges() {
        let area = Area { x: -2, y: 98, width: 5, height: 5 };
        assert_eq!(area.within(100, 100), Some(Area { x: 0, y: 98, width: 3, height: 2 }));
        assert_eq!(Area { x: 100, ..area }.within(100, 100), None);
    }
}
