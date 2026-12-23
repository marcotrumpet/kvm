//! Where the pointer is while a peer controls this computer: kept on the monitors, or on
//! the one a viewer shows, and noticing when it is pushed past an edge the peer asked about
//! (the same rules as the Mac's Injector). No OS calls, so it is tested anywhere.

use crate::video::Display;

/// How far past an edge (pixels) counts as leaving, not just reaching it.
const EXIT_PUSH: f64 = 40.0;
/// `Confine`'s "the whole desktop".
const NO_DISPLAY: u32 = u32::MAX;

/// The pointer was pushed past an edge (0 left, 1 right, 2 top, 3 bottom) of `display`,
/// `along` it as a fraction 0..=65535.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeExit {
    pub edge: u8,
    pub along: u16,
    pub display: u32,
}

#[derive(Debug, Default)]
pub struct Pointer {
    pub x: f64,
    pub y: f64,
    displays: Vec<Display>,
    confined: Option<u32>,
    edges: u8,
    overshoot: (f64, f64),
    reported: bool,
}

fn contains(d: &Display, x: f64, y: f64) -> bool {
    let (l, t) = (d.left as f64, d.top as f64);
    x >= l && y >= t && x < l + d.width as f64 && y < t + d.height as f64
}

fn clamp_to(d: &Display, x: f64, y: f64) -> (f64, f64) {
    let (l, t) = (d.left as f64, d.top as f64);
    (x.clamp(l, l + (d.width as f64 - 1.0).max(0.0)), y.clamp(t, t + (d.height as f64 - 1.0).max(0.0)))
}

impl Pointer {
    /// Control begins, with the pointer here.
    pub fn begin(&mut self, x: f64, y: f64, displays: Vec<Display>) {
        *self = Pointer { x, y, displays, ..Default::default() };
    }

    /// The monitors changed.
    pub fn set_displays(&mut self, displays: Vec<Display>) {
        self.displays = displays;
        (self.x, self.y) = self.clamp(self.x, self.y);
    }

    fn resolve(&self, id: u32) -> Option<&Display> {
        self.displays
            .iter()
            .find(|d| id != 0 && d.id == id)
            .or_else(|| self.displays.iter().find(|d| d.main))
            .or(self.displays.first())
    }

    /// Keeps the pointer on `display` (`u32::MAX`: the whole desktop) and reports pushes past
    /// `edges` (bits: 1 left, 2 right, 4 top, 8 bottom).
    pub fn confine(&mut self, display: u32, edges: u8) {
        self.confined = (display != NO_DISPLAY).then_some(display);
        self.edges = edges;
        self.overshoot = (0.0, 0.0);
        self.reported = false;
    }

    /// To a point on a display (0: main), as fractions 0..=65535.
    pub fn warp(&mut self, fx: u16, fy: u16, display: u32) {
        let Some(d) = self.resolve(display).cloned() else { return };
        self.x = d.left as f64 + fx as f64 / 65535.0 * (d.width as f64 - 1.0);
        self.y = d.top as f64 + fy as f64 / 65535.0 * (d.height as f64 - 1.0);
    }

    /// `dragging`: a button is held, so reaching an edge isn't leaving.
    pub fn motion(&mut self, dx: i64, dy: i64, dragging: bool) -> Option<EdgeExit> {
        let (tx, ty) = (self.x + dx as f64, self.y + dy as f64);
        if let Some(id) = self.confined {
            let d = self.resolve(id)?.clone();
            (self.x, self.y) = clamp_to(&d, tx, ty);
            return self.push(tx, ty, &d, false, dragging);
        }
        (self.x, self.y) = self.clamp(tx, ty);
        if self.edges == 0 {
            return None;
        }
        let d = self.displays.iter().find(|d| contains(d, self.x, self.y))?.clone();
        self.push(tx, ty, &d, true, dragging)
    }

    /// Inside a monitor as it is, otherwise clamped into the one it was on, so it can't get
    /// lost in the gaps of an uneven layout.
    fn clamp(&self, x: f64, y: f64) -> (f64, f64) {
        if self.displays.is_empty() || self.displays.iter().any(|d| contains(d, x, y)) {
            return (x, y);
        }
        let current = self.displays.iter().find(|d| contains(d, self.x, self.y)).or(self.resolve(0));
        current.map_or((x, y), |d| clamp_to(d, x, y))
    }

    /// Adds up how far the target is beyond the monitor, while it is pushed the same way.
    fn push(&mut self, tx: f64, ty: f64, d: &Display, outer_only: bool, dragging: bool) -> Option<EdgeExit> {
        let add = |total: f64, push: f64| {
            if push == 0.0 {
                0.0
            } else if total.signum() == push.signum() {
                total + push
            } else {
                push
            }
        };
        self.overshoot = (add(self.overshoot.0, tx - self.x), add(self.overshoot.1, ty - self.y));
        let (ox, oy) = self.overshoot;
        if self.reported || dragging || ox.abs().max(oy.abs()) < EXIT_PUSH {
            return None;
        }
        let horizontal = ox.abs() >= oy.abs();
        let edge = match (horizontal, if horizontal { ox < 0.0 } else { oy < 0.0 }) {
            (true, true) => 0u8,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        if self.edges & (1 << edge) == 0 || (outer_only && !self.is_outer(d, edge)) {
            return None;
        }
        self.reported = true;
        let fraction = if horizontal {
            (self.y - d.top as f64) / d.height as f64
        } else {
            (self.x - d.left as f64) / d.width as f64
        };
        Some(EdgeExit { edge, along: (fraction.clamp(0.0, 1.0) * 65535.0).round() as u16, display: d.id })
    }

    /// Nothing is beyond `d` on that side of the pointer.
    fn is_outer(&self, d: &Display, edge: u8) -> bool {
        let (l, t) = (d.left as f64, d.top as f64);
        let (x, y) = match edge {
            0 => (l - 1.0, self.y),
            1 => (l + d.width as f64, self.y),
            2 => (self.x, t - 1.0),
            _ => (self.x, t + d.height as f64),
        };
        !self.displays.iter().any(|d| contains(d, x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1920x1080 and, to its right and lower, 1280x1024.
    fn pointer(x: f64, y: f64) -> Pointer {
        let d = |id, left, top, width, height, main| Display { id, name: String::new(), left, top, width, height, main };
        let mut p = Pointer::default();
        p.begin(x, y, vec![d(7, 0, 0, 1920, 1080, true), d(9, 1920, 56, 1280, 1024, false)]);
        p
    }

    #[test]
    fn warps_onto_the_named_display() {
        let mut p = pointer(0.0, 0.0);
        p.warp(0, 0, 9);
        assert_eq!((p.x, p.y), (1920.0, 56.0));
        p.warp(65535, 65535, 0);
        assert_eq!((p.x, p.y), (1919.0, 1079.0));
    }

    #[test]
    fn crosses_between_monitors_but_not_into_gaps() {
        let mut p = pointer(1910.0, 500.0);
        p.motion(20, 0, false);
        assert_eq!(p.x, 1930.0);
        let mut p = pointer(1910.0, 10.0); // nothing beside the top rows
        p.motion(20, 0, false);
        assert_eq!((p.x, p.y), (1919.0, 10.0));
    }

    #[test]
    fn reports_a_push_past_an_outer_edge_once() {
        let mut p = pointer(5.0, 540.0);
        p.confine(NO_DISPLAY, 1);
        assert_eq!(p.motion(-30, 0, false), None); // 25 past
        let exit = p.motion(-20, 0, false).unwrap();
        assert_eq!((exit.edge, exit.display), (0, 7));
        assert!((exit.along as i32 - 32768).abs() < 5);
        assert_eq!(p.motion(-100, 0, false), None);
    }

    #[test]
    fn moving_away_starts_over_and_dragging_never_leaves() {
        let mut p = pointer(0.0, 540.0);
        p.confine(NO_DISPLAY, 1);
        assert_eq!(p.motion(-30, 0, false), None);
        assert_eq!(p.motion(1, 0, false), None);
        assert_eq!(p.motion(-31, 0, false), None);
        assert_eq!(p.motion(-100, 0, true), None);
    }

    #[test]
    fn inner_edges_count_only_when_confined_to_a_display() {
        let mut p = pointer(1919.0, 10.0);
        p.confine(NO_DISPLAY, 2);
        // An outer stretch of the inner edge: nothing is beyond the top rows.
        assert!(p.motion(50, 0, false).is_some());
        let mut p = pointer(1919.0, 500.0);
        p.confine(0, 0x0F);
        assert_eq!(p.motion(50, 0, false).map(|e| (e.edge, e.display)), Some((1, 7)));
        assert_eq!(p.x, 1919.0);
    }
}
