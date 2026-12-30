//! Moving the pointer from one computer to another past the sides of the desktop: noticing
//! that it is pushed past one ([`EdgeWatch`]), and where it comes out on the other computer
//! ([`Arrangement`], as in the Mac app). No OS calls, so it is tested anywhere.

use crate::video::Display;

/// A side of the desktop, numbered as on the wire (`EdgeExit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub const ALL: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];

    pub fn name(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
            Side::Top => "top",
            Side::Bottom => "bottom",
        }
    }

    pub fn named(name: &str) -> Option<Side> {
        Side::ALL.into_iter().find(|s| s.name() == name)
    }

    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }

    /// Its bit in `Confine`'s edges.
    pub fn mask(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.left + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.top + self.height
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.left && y >= self.top && x < self.right() && y < self.bottom()
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let (left, top) = (self.left.min(other.left), self.top.min(other.top));
        Rect {
            left,
            top,
            width: self.right().max(other.right()) - left,
            height: self.bottom().max(other.bottom()) - top,
        }
    }
}

impl From<&Display> for Rect {
    fn from(d: &Display) -> Rect {
        Rect { left: d.left as f64, top: d.top as f64, width: d.width as f64, height: d.height as f64 }
    }
}

/// How far past a side (pixels) counts as leaving, not just reaching it.
const PUSH_TO_LEAVE: f64 = 40.0;
/// Pushes this close to an end of a side (hot corners, a panel's corner) don't count.
const CORNER: f64 = 24.0;

/// Notices the pointer being pushed past a side of the desktop that leads to a computer.
#[derive(Debug, Default)]
pub struct EdgeWatch {
    /// Each side in use, and where it leads.
    sides: Vec<(Side, String)>,
    displays: Vec<Rect>,
    push: f64,
    /// Sides the pointer has been seen away from since it last crossed one: coming back
    /// next to one isn't leaving again.
    armed: Vec<Side>,
}

impl EdgeWatch {
    pub fn set(&mut self, sides: Vec<(Side, String)>, displays: &[Display]) {
        self.armed.retain(|s| {
            let leads = |sides: &[(Side, String)]| sides.iter().find(|(side, _)| side == s).map(|(_, to)| to.clone());
            leads(&self.sides) == leads(&sides)
        });
        self.sides = sides;
        self.displays = displays.iter().map(Rect::from).collect();
        self.push = 0.0;
    }

    pub fn is_empty(&self) -> bool {
        self.sides.is_empty()
    }

    /// Back from a peer: not straight there again, until the pointer has left the side.
    pub fn disarm(&mut self) {
        self.armed.clear();
        self.push = 0.0;
    }

    /// The pointer is at this pixel after the mouse moved by `dx`, `dy` (the system holds it
    /// at the side, so pushes show only there). `busy`: with a button or modifier held it is
    /// work next to the side. Returns where to cross to.
    pub fn moved(&mut self, x: i32, y: i32, dx: f64, dy: f64, busy: bool) -> Option<String> {
        let (x, y) = (x as f64, y as f64);
        let r = *self.displays.iter().find(|r| r.contains(x, y))?;
        let on_desktop = |x: f64, y: f64| self.displays.iter().any(|r| r.contains(x, y));
        let mut at_side = None;
        for (side, to) in &self.sides {
            let (at, beyond, push) = match side {
                Side::Left => (x < r.left + 1.0, (r.left - 1.0, y), -dx),
                Side::Right => (x >= r.right() - 1.0, (r.right(), y), dx),
                Side::Top => (y < r.top + 1.0, (x, r.top - 1.0), -dy),
                Side::Bottom => (y >= r.bottom() - 1.0, (x, r.bottom()), dy),
            };
            if !at || on_desktop(beyond.0, beyond.1) {
                if !self.armed.contains(side) {
                    self.armed.push(*side);
                }
                continue;
            }
            let ends = match side {
                Side::Left | Side::Right => [(x, y - CORNER), (x, y + CORNER)],
                Side::Top | Side::Bottom => [(x - CORNER, y), (x + CORNER, y)],
            };
            let counts = self.armed.contains(side) && push >= 0.0 && !busy && ends.iter().all(|e| on_desktop(e.0, e.1));
            at_side = Some((*side, to.clone(), counts, push));
            break;
        }
        let Some((side, to, true, push)) = at_side else {
            self.push = 0.0;
            return None;
        };
        self.push += push;
        if self.push < PUSH_TO_LEAVE {
            return None;
        }
        self.push = 0.0;
        self.armed.retain(|s| *s != side);
        Some(to)
    }
}

/// Where the peer's desktop sits next to this one: on `side`, the start of its bounding box
/// along that side `offset` pixels from the start of this one's (top or left; None:
/// centered). Pixels map one to one across.
pub struct Arrangement {
    pub side: Side,
    pub offset: Option<f64>,
    pub local: Vec<Rect>,
    /// Its displays, with their ids.
    pub peer: Vec<(u32, Rect)>,
}

impl Arrangement {
    /// Where the pointer enters the peer after leaving this desktop at this point: a display
    /// of the peer's and fractions of it (0..=65535).
    pub fn entry(&self, x: f64, y: f64) -> Option<(u32, u16, u16)> {
        let (local, peer) = self.boxes()?;
        let shift = self.peer_shift(&local, &peer);
        // The peer's displays in the shared space, as if it were on the right.
        let along = self.norm((x, y)).1;
        let displays: Vec<Rect> = self
            .peer
            .iter()
            .map(|(_, r)| {
                let r = self.norm_rect(r);
                Rect { left: r.left + shift.0, top: r.top + shift.1, ..r }
            })
            .collect();
        let n = facing(&displays, along, |r| r.left - local.right())?;
        let (target, (id, real)) = (displays[n], self.peer[n]);
        // A pixel's far corner becomes its near one when mirrored: half a pixel in is safe.
        let entered = (target.left + 0.5, along.clamp(target.top, (target.bottom() - 1.0).max(target.top)));
        let (x, y) = self.denorm((entered.0 - shift.0, entered.1 - shift.1));
        let fraction = |at: f64, start: f64, size: f64| {
            (((at - start) / (size - 1.0).max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16
        };
        Some((id, fraction(x, real.left, real.width), fraction(y, real.top, real.height)))
    }

    /// Where the pointer comes back on this desktop after leaving the peer's `display` at
    /// `along` (0..=65535) of its side facing this one: a few pixels inside.
    pub fn return_point(&self, display: u32, along: u16) -> Option<(i32, i32)> {
        const INSET: f64 = 3.0;
        let (local, peer) = self.boxes()?;
        let real = self.peer.iter().find(|(id, _)| *id == display)?.1;
        let f = along as f64 / 65535.0;
        let exit = match self.side.opposite() {
            Side::Left => (real.left, real.top + f * real.height),
            Side::Right => (real.right() - 1.0, real.top + f * real.height),
            Side::Top => (real.left + f * real.width, real.top),
            Side::Bottom => (real.left + f * real.width, real.bottom() - 1.0),
        };
        let along = self.norm(exit).1 + self.peer_shift(&local, &peer).1;
        let displays: Vec<Rect> = self.local.iter().map(|r| self.norm_rect(r)).collect();
        let target = displays[facing(&displays, along, |r| local.right() - r.right())?];
        let along = along.clamp(target.top, (target.bottom() - 1.0).max(target.top));
        let (x, y) = self.denorm((target.right() - 1.0 - INSET, along));
        Some((x.round() as i32, y.round() as i32))
    }

    // Everything here works as if the peer were on the right: `norm` turns both desktops'
    // coordinates that way (mirrored and/or with x and y swapped), `denorm` back.

    fn boxes(&self) -> Option<(Rect, Rect)> {
        let union = |mut rects: Box<dyn Iterator<Item = Rect> + '_>| {
            let first = rects.next()?;
            Some(rects.fold(first, |all, r| all.union(&r)))
        };
        Some((
            union(Box::new(self.local.iter().map(|r| self.norm_rect(r))))?,
            union(Box::new(self.peer.iter().map(|(_, r)| self.norm_rect(r))))?,
        ))
    }

    /// What to add to the peer's normalized points to put them in this desktop's space.
    fn peer_shift(&self, local: &Rect, peer: &Rect) -> (f64, f64) {
        let offset = self.offset.unwrap_or((local.height - peer.height) / 2.0);
        (local.right() - peer.left, local.top + offset - peer.top)
    }

    fn norm(&self, (x, y): (f64, f64)) -> (f64, f64) {
        match self.side {
            Side::Right => (x, y),
            Side::Left => (-x, y),
            Side::Bottom => (y, x),
            Side::Top => (-y, x),
        }
    }

    fn denorm(&self, (x, y): (f64, f64)) -> (f64, f64) {
        match self.side {
            Side::Right => (x, y),
            Side::Left => (-x, y),
            Side::Bottom => (y, x),
            Side::Top => (y, -x),
        }
    }

    fn norm_rect(&self, r: &Rect) -> Rect {
        let (a, b) = (self.norm((r.left, r.top)), self.norm((r.right(), r.bottom())));
        Rect { left: a.0.min(b.0), top: a.1.min(b.1), width: (b.0 - a.0).abs(), height: (b.1 - a.1).abs() }
    }
}

/// For drawing and dragging the arrangement: where the peer's desktop goes in this one's
/// coordinates. Both are bounding boxes.
pub fn placed(peer: &Rect, local: &Rect, side: Side, offset: Option<f64>) -> Rect {
    let horizontal = matches!(side, Side::Left | Side::Right);
    let spare = if horizontal { local.height - peer.height } else { local.width - peer.width };
    let along = offset.unwrap_or(spare / 2.0);
    let (left, top) = match side {
        Side::Left => (local.left - peer.width, local.top + along),
        Side::Right => (local.right(), local.top + along),
        Side::Top => (local.left + along, local.top - peer.height),
        Side::Bottom => (local.left + along, local.bottom()),
    };
    Rect { left, top, ..*peer }
}

/// The side and offset nearest to the peer's desktop dropped at `dropped` (this one's
/// coordinates): against the side its center is most beyond, overlapping this desktop along
/// it by at least a quarter of the shorter of the two.
pub fn snap(dropped: &Rect, local: &Rect) -> (Side, f64) {
    let dx = (dropped.left + dropped.right() - local.left - local.right()) / (dropped.width + local.width);
    let dy = (dropped.top + dropped.bottom() - local.top - local.bottom()) / (dropped.height + local.height);
    let horizontal = dx.abs() >= dy.abs();
    let side = match (horizontal, if horizontal { dx } else { dy } < 0.0) {
        (true, true) => Side::Left,
        (true, false) => Side::Right,
        (false, true) => Side::Top,
        (false, false) => Side::Bottom,
    };
    let (start, length, along) = match horizontal {
        true => (dropped.top - local.top, dropped.height, local.height),
        false => (dropped.left - local.left, dropped.width, local.width),
    };
    let overlap = length.min(along) / 4.0;
    (side, start.clamp(overlap - length, along - overlap))
}

/// Which of `rects` has its side facing the other computer at `along`: nearest along it
/// first (0 if it spans `along`), then nearest the boundary between the two desktops.
fn facing(rects: &[Rect], along: f64, depth: impl Fn(&Rect) -> f64) -> Option<usize> {
    let gap = |r: &Rect| {
        if along < r.top {
            r.top - along
        } else if along >= r.bottom() {
            along - r.bottom() + 1.0
        } else {
            0.0
        }
    };
    (0..rects.len()).min_by(|&a, &b| {
        let key = |n: usize| (gap(&rects[n]), depth(&rects[n]));
        key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dragged_desktop_snaps_to_the_nearest_side() {
        let local = Rect { left: 0.0, top: 0.0, width: 2000.0, height: 1000.0 };
        let at = |left, top| Rect { left, top, width: 1000.0, height: 800.0 };
        assert_eq!(snap(&at(2100.0, 100.0), &local), (Side::Right, 100.0));
        assert_eq!(snap(&at(-900.0, -50.0), &local), (Side::Left, -50.0));
        assert_eq!(snap(&at(500.0, 900.0), &local), (Side::Bottom, 500.0));
        assert_eq!(snap(&at(2100.0, 5000.0), &local).0, Side::Bottom);
        // Never quite past the corner: a quarter stays in touch.
        assert_eq!(snap(&at(2300.0, 990.0), &local), (Side::Right, 800.0));
        // Dropped where it already is, it stays there.
        for side in Side::ALL {
            let there = placed(&at(0.0, 0.0), &local, side, Some(120.0));
            assert_eq!(snap(&there, &local), (side, 120.0));
        }
        assert_eq!(placed(&at(0.0, 0.0), &local, Side::Right, None).top, 100.0);
    }

    fn display(id: u32, left: i32, top: i32, width: u32, height: u32) -> Display {
        Display { id, name: String::new(), left, top, width, height, main: id == 1 }
    }

    fn rect(left: f64, top: f64, width: f64, height: f64) -> Rect {
        Rect { left, top, width, height }
    }

    /// 1920x1080 with 1280x1024 to its right, 56 lower; peers on the left and right.
    fn watch() -> EdgeWatch {
        let mut w = EdgeWatch::default();
        let sides = vec![(Side::Left, "l".to_string()), (Side::Right, "r".to_string())];
        w.set(sides, &[display(1, 0, 0, 1920, 1080), display(2, 1920, 56, 1280, 1024)]);
        assert_eq!(w.moved(500, 500, 1.0, 0.0, false), None); // seen away from the sides
        w
    }

    #[test]
    fn a_push_past_the_side_crosses_once() {
        let mut w = watch();
        assert_eq!(w.moved(0, 500, -30.0, 0.0, false), None);
        assert_eq!(w.moved(0, 500, -10.0, 0.0, false).as_deref(), Some("l"));
        assert_eq!(w.moved(0, 500, -100.0, 0.0, false), None); // until it has left the side
        w.moved(50, 500, 50.0, 0.0, false);
        assert_eq!(w.moved(0, 500, -100.0, 0.0, false).as_deref(), Some("l"));
    }

    #[test]
    fn inner_sides_corners_and_work_at_the_side_dont_cross() {
        let mut w = watch();
        assert_eq!(w.moved(1919, 500, 100.0, 0.0, false), None); // another monitor is there
        assert_eq!(w.moved(1919, 10, 100.0, 0.0, false), None); // nothing beside, but a corner
        assert_eq!(w.moved(1919, 30, 100.0, 0.0, false).as_deref(), Some("r"));
        assert_eq!(w.moved(0, 1070, -100.0, 0.0, false), None);
        assert_eq!(w.moved(0, 500, -100.0, 0.0, true), None);
        assert_eq!(w.moved(0, 500, -30.0, 0.0, false), None);
        assert_eq!(w.moved(0, 500, 1.0, 0.0, false), None); // away: it starts over
        assert_eq!(w.moved(0, 500, -30.0, 0.0, false), None);
    }

    #[test]
    fn back_from_a_peer_it_stays() {
        let mut w = watch();
        w.disarm();
        assert_eq!(w.moved(0, 500, -100.0, 0.0, false), None);
        w.moved(3, 500, 3.0, 0.0, false);
        assert!(w.moved(0, 500, -100.0, 0.0, false).is_some());
    }

    fn arrangement(side: Side, offset: Option<f64>) -> Arrangement {
        Arrangement {
            side,
            offset,
            local: vec![rect(0.0, 0.0, 1920.0, 1080.0)],
            peer: vec![(5, rect(0.0, 0.0, 1440.0, 900.0)), (6, rect(1440.0, 0.0, 1000.0, 500.0))],
        }
    }

    fn near(a: u16, b: f64) -> bool {
        (a as f64 / 65535.0 - b).abs() < 0.002
    }

    #[test]
    fn enters_beside_where_it_left() {
        // Centered: the peer spans 90..990.
        let (id, x, y) = arrangement(Side::Right, None).entry(1919.0, 540.0).unwrap();
        assert!(id == 5 && near(x, 0.0) && near(y, 0.5), "{id} {x} {y}");
        // On the left it comes in on the right one of the peer's displays, or the taller one
        // below it.
        let (id, x, y) = arrangement(Side::Left, None).entry(0.0, 340.0).unwrap();
        assert!(id == 6 && near(x, 1.0) && near(y, 0.5), "{id} {x} {y}");
        assert_eq!(arrangement(Side::Left, None).entry(0.0, 800.0).unwrap().0, 5);
        let (id, x, y) = arrangement(Side::Top, Some(0.0)).entry(720.0, 0.0).unwrap();
        assert!(id == 5 && near(x, 0.5) && near(y, 1.0), "{id} {x} {y}");
        let (id, x, y) = arrangement(Side::Bottom, Some(0.0)).entry(1700.0, 1079.0).unwrap();
        assert!(id == 6 && near(x, 0.26) && near(y, 0.0), "{id} {x} {y}");
        // Beyond the peer's ends: at its corner.
        let (_, _, y) = arrangement(Side::Right, None).entry(1919.0, 5.0).unwrap();
        assert_eq!(y, 0);
    }

    #[test]
    fn comes_back_beside_where_it_left_the_peer() {
        let back = |side, display, along| arrangement(side, None).return_point(display, along).unwrap();
        assert_eq!(back(Side::Right, 5, 32768), (1916, 540));
        assert_eq!(back(Side::Left, 6, 32768), (4, 340));
        assert_eq!(arrangement(Side::Top, Some(0.0)).return_point(5, 32768), Some((720, 4)));
        assert_eq!(arrangement(Side::Bottom, Some(0.0)).return_point(5, 32768), Some((720, 1076)));
        assert_eq!(arrangement(Side::Right, None).return_point(99, 0), None);
    }

    #[test]
    fn a_round_trip_ends_where_it_began() {
        for side in Side::ALL {
            let a = arrangement(side, Some(20.0));
            let (x, y) = match side {
                Side::Left => (0.0, 300.0),
                Side::Right => (1919.0, 300.0),
                Side::Top => (300.0, 0.0),
                Side::Bottom => (300.0, 1079.0),
            };
            let (id, fx, fy) = a.entry(x, y).unwrap();
            let along = if matches!(side, Side::Left | Side::Right) { fy } else { fx };
            let (bx, by) = a.return_point(id, along).unwrap();
            assert!((bx as f64 - x).abs() <= 4.0 && (by as f64 - y).abs() <= 4.0, "{side:?}: {bx},{by}");
        }
    }
}
