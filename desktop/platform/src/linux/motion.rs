//! The mouse's own movement and scrolling, from XInput2's raw events. They come whatever
//! holds the pointer: also at the edge of the screen, where it can't move any further, and
//! with touchpads' and fine wheels' fractions of a notch.

use std::collections::HashMap;
use std::sync::Mutex;

use x11rb::protocol::xinput::{
    ConnectionExt as _, Device, DeviceClassData, EventMask, Fp3232, GrabOwner, RawMotionEvent, ScrollType,
    ValuatorMode, XIEventMask,
};
use x11rb::protocol::xproto::{GrabMode, GrabStatus};

use super::X;
use crate::Input;

/// How many pixels one notch of smooth scrolling is (what libinput calls a notch of a
/// touchpad's, so scrolling follows the fingers).
const PIXELS_PER_NOTCH: f64 = 15.0;

/// How a device's numbers are to be read.
#[derive(Default, Clone)]
struct Source {
    axes: HashMap<u16, Axis>,
    /// It has scrolled by part of a notch: a touchpad or a fine wheel, from then on.
    smooth: bool,
    /// What an absolute device (a tablet, a virtual machine's mouse) last said of x and y.
    last: [Option<f64>; 2],
}

#[derive(Clone, Copy)]
enum Axis {
    /// Movement in pixels; for an absolute device, how many pixels its unit is.
    Pointer { vertical: bool, absolute: Option<f64> },
    Scroll { vertical: bool, notch: f64 },
}

#[derive(Default)]
struct Sources {
    known: HashMap<u16, Source>,
    /// Less than a pixel, left over: x, y, scrolling x, scrolling y.
    rest: [f64; 4],
}

static SOURCES: Mutex<Option<Sources>> = Mutex::new(None);

fn value(f: Fp3232) -> f64 {
    f.integral as f64 + f.frac as f64 / 4294967296.0
}

/// Whether raw events come even while the pointer is grabbed (XInput 2.1, of 2011).
pub(super) fn available(x: &X) -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let version = x.conn.xinput_xi_query_version(2, 2).ok().and_then(|c| c.reply().ok());
        let ok = version.as_ref().is_some_and(|v| (v.major_version, v.minor_version) >= (2, 1));
        if !ok {
            tracing::warn!("no raw mouse events from this X server: no moving across at the screen's edge");
        }
        ok
    })
}

/// Asks for the raw events (and changes of devices), or no more of them.
pub(super) fn select(x: &X, on: bool) {
    if !available(x) {
        return;
    }
    let mask = if on { XIEventMask::RAW_MOTION | XIEventMask::DEVICE_CHANGED } else { XIEventMask::from(0u32) };
    let all = EventMask { deviceid: Device::ALL_MASTER.into(), mask: vec![mask] };
    let _ = x.conn.xinput_xi_select_events(x.root, &[all]);
    if on {
        forget();
    }
}

/// The devices may have changed.
pub(super) fn forget() {
    *SOURCES.lock().unwrap() = None;
}

/// The pointer, as a device: raw events reach a client that holds it only through a grab of
/// this kind.
fn device(x: &X) -> u16 {
    static DEVICE: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *DEVICE.get_or_init(|| {
        let mine = x.conn.xinput_xi_get_client_pointer(x11rb::NONE).ok().and_then(|c| c.reply().ok());
        mine.filter(|r| r.set).map_or(2, |r| r.deviceid) // 2: the first one
    })
}

/// Takes the pointer, with this look, for its raw events, buttons and movement.
pub(super) fn grab(x: &X, cursor: u32) -> bool {
    let mask: u32 = (XIEventMask::RAW_MOTION | XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE | XIEventMask::MOTION).into();
    let (now, asynchronous) = (x11rb::CURRENT_TIME, GrabMode::ASYNC);
    x.conn
        .xinput_xi_grab_device(x.root, now, cursor, device(x), asynchronous, asynchronous, GrabOwner::NO_OWNER, &[mask])
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.status == GrabStatus::SUCCESS)
}

pub(super) fn ungrab(x: &X) {
    let _ = x.conn.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, device(x));
}

fn describe(x: &X, id: u16) -> Source {
    let mut source = Source::default();
    let Some(info) = x.conn.xinput_xi_query_device(id).ok().and_then(|c| c.reply().ok()) else { return source };
    let desktop = {
        use x11rb::protocol::xproto::ConnectionExt as _;
        x.conn.get_geometry(x.root).ok().and_then(|c| c.reply().ok()).map_or((1.0, 1.0), |g| (g.width as f64, g.height as f64))
    };
    for class in info.infos.iter().flat_map(|i| &i.classes) {
        match &class.data {
            DeviceClassData::Valuator(v) if v.number < 2 => {
                let vertical = v.number == 1;
                let range = value(v.max) - value(v.min);
                let absolute = (v.mode == ValuatorMode::ABSOLUTE && range > 0.0)
                    .then(|| if vertical { desktop.1 } else { desktop.0 } / range);
                source.axes.insert(v.number, Axis::Pointer { vertical, absolute });
            }
            _ => {}
        }
    }
    for class in info.infos.iter().flat_map(|i| &i.classes) {
        if let DeviceClassData::Scroll(s) = &class.data {
            let notch = value(s.increment);
            if notch != 0.0 {
                source.axes.insert(s.number, Axis::Scroll { vertical: s.scroll_type == ScrollType::VERTICAL, notch });
            }
        }
    }
    source
}

/// What a raw event moves and scrolls.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Moved {
    dx: f64,
    dy: f64,
    /// In notches, down and right positive (as X has it).
    scroll_x: f64,
    scroll_y: f64,
}

/// The values in an event: which axes are in its mask, then a number for each.
fn read(source: &mut Source, mask: &[u32], values: &[f64]) -> Moved {
    let axes = (0..mask.len() as u16 * 32).filter(|n| mask[*n as usize / 32] & (1 << (n % 32)) != 0);
    let mut moved = Moved::default();
    for (axis, value) in axes.zip(values) {
        match source.axes.get(&axis) {
            Some(&Axis::Pointer { vertical, absolute }) => {
                let by = match absolute {
                    None => *value,
                    Some(scale) => {
                        let last = source.last[vertical as usize].replace(*value);
                        last.map_or(0.0, |last| (value - last) * scale)
                    }
                };
                *if vertical { &mut moved.dy } else { &mut moved.dx } += by;
            }
            Some(&Axis::Scroll { vertical, notch }) => {
                *if vertical { &mut moved.scroll_y } else { &mut moved.scroll_x } += value / notch;
            }
            None => {}
        }
    }
    moved
}

/// How far the mouse moved here (pixels, with the system's acceleration).
pub(super) fn local(x: &X, e: &RawMotionEvent) -> (f64, f64) {
    let moved = with_source(x, e, |source, _| read(source, &e.valuator_mask, &values(e)));
    (moved.dx, moved.dy)
}

/// The same, and scrolling, for the peer.
pub(super) fn remote(x: &X, e: &RawMotionEvent) -> Vec<Input> {
    with_source(x, e, |source, rest| {
        let moved = read(source, &e.valuator_mask, &values(e));
        inputs(moved, &mut source.smooth, rest)
    })
}

fn values(e: &RawMotionEvent) -> Vec<f64> {
    e.axisvalues.iter().map(|v| value(*v)).collect()
}

fn with_source<R>(x: &X, e: &RawMotionEvent, f: impl FnOnce(&mut Source, &mut [f64; 4]) -> R) -> R {
    let mut sources = SOURCES.lock().unwrap();
    let Sources { known, rest } = sources.get_or_insert_with(Sources::default);
    let source = known.entry(e.sourceid).or_insert_with(|| describe(x, e.sourceid));
    f(source, rest)
}

/// In wire terms: whole pixels, with the rest kept for later; whole notches as a wheel.
fn inputs(moved: Moved, smooth: &mut bool, rest: &mut [f64; 4]) -> Vec<Input> {
    let mut whole = |n: usize, by: f64| {
        rest[n] += by;
        let whole = rest[n].trunc();
        rest[n] -= whole;
        whole as i64
    };
    let mut inputs = Vec::new();
    let (dx, dy) = (whole(0, moved.dx), whole(1, moved.dy));
    if dx != 0 || dy != 0 {
        inputs.push(Input::Motion { dx, dy });
    }
    if moved.scroll_x == 0.0 && moved.scroll_y == 0.0 {
        return inputs;
    }
    *smooth |= [moved.scroll_x, moved.scroll_y].iter().any(|n| (n - n.round()).abs() > 0.001);
    if *smooth {
        let (dx, dy) = (whole(2, -moved.scroll_x * PIXELS_PER_NOTCH), whole(3, -moved.scroll_y * PIXELS_PER_NOTCH));
        if dx != 0 || dy != 0 {
            inputs.push(Input::Scroll { dx, dy });
        }
    } else {
        inputs.push(Input::Wheel { dx: -moved.scroll_x.round() as i16, dy: -moved.scroll_y.round() as i16 });
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse() -> Source {
        let pointer = |vertical| Axis::Pointer { vertical, absolute: None };
        let scroll = |vertical| Axis::Scroll { vertical, notch: 120.0 };
        let axes = HashMap::from([(0, pointer(false)), (1, pointer(true)), (2, scroll(false)), (3, scroll(true))]);
        Source { axes, ..Default::default() }
    }

    #[test]
    fn fractions_of_a_pixel_add_up() {
        let (mut source, mut rest) = (mouse(), [0.0; 4]);
        let mut send = |mask: u32, values: &[f64]| {
            let moved = read(&mut source, &[mask], values);
            inputs(moved, &mut false, &mut rest)
        };
        assert_eq!(send(0b01, &[0.6]), []);
        assert_eq!(send(0b11, &[0.6, -2.5]), [Input::Motion { dx: 1, dy: -2 }]);
        assert_eq!(send(0b10, &[-0.5]), [Input::Motion { dx: 0, dy: -1 }]);
    }

    #[test]
    fn a_wheel_sends_notches_and_a_touchpad_pixels() {
        let (mut source, mut rest) = (mouse(), [0.0; 4]);
        let mut scroll = |mask: u32, value: f64| {
            let moved = read(&mut source, &[mask], &[value]);
            inputs(moved, &mut source.smooth, &mut rest)
        };
        assert_eq!(scroll(0b1000, 120.0), [Input::Wheel { dx: 0, dy: -1 }]);
        assert_eq!(scroll(0b0100, -120.0), [Input::Wheel { dx: 1, dy: 0 }]);
        assert_eq!(scroll(0b1000, 24.0), [Input::Scroll { dx: 0, dy: -3 }]);
        assert_eq!(scroll(0b1000, 120.0), [Input::Scroll { dx: 0, dy: -15 }]); // smooth from then on
    }

    #[test]
    fn an_absolute_device_moves_by_the_difference() {
        let mut source = mouse();
        source.axes.insert(0, Axis::Pointer { vertical: false, absolute: Some(0.5) });
        assert_eq!(read(&mut source, &[1], &[100.0]).dx, 0.0);
        assert_eq!(read(&mut source, &[1], &[120.0]).dx, 10.0);
    }
}
