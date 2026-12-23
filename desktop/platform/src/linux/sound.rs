//! What this computer plays, for a viewer that wants its sound: recorded from the default
//! output's monitor (PulseAudio or PipeWire), following it when another output is chosen.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::mic::Capture;
use crate::mic_encoder::SoundEncoder;

pub fn supported() -> bool {
    super::mic::available()
}

/// Sending while alive.
pub struct SystemSound {
    stop: Arc<AtomicBool>,
}

impl SystemSound {
    /// `on_payload` gets each encoded payload (on the capture's thread).
    pub fn start(on_payload: Arc<dyn Fn(Vec<u8>) + Send + Sync>) -> Option<SystemSound> {
        if !supported() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new().name("sound".into()).spawn(move || run(on_payload, &stopped)).ok()?;
        Some(SystemSound { stop })
    }
}

impl Drop for SystemSound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn run(on_payload: Arc<dyn Fn(Vec<u8>) + Send + Sync>, stop: &AtomicBool) {
    let mut current: Option<(String, Capture)> = None;
    while !stop.load(Ordering::Acquire) {
        let source = match super::mic::pactl(&["get-default-sink"]) {
            Some(sink) if !sink.trim().is_empty() => format!("{}.monitor", sink.trim()),
            _ => "@DEFAULT_MONITOR@".into(),
        };
        if current.as_ref().is_none_or(|(name, capture)| *name != source || capture.ended()) {
            current = None;
            let (Ok(name), Ok(mut encoder)) = (CString::new(source.clone()), SoundEncoder::new()) else { return };
            let sink = on_payload.clone();
            let capture = Capture::start_from(Some(&name), 2, c"Sound for the viewer", Box::new(move |samples, _| {
                for payload in encoder.push(samples) {
                    sink(payload);
                }
            }));
            if let Some(capture) = capture {
                tracing::info!("sending the sound of {source}");
                current = Some((source, capture));
            }
        }
        for _ in 0..20 {
            if stop.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
