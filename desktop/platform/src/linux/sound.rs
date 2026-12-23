//! Sound with the screen. What this computer plays, for a viewer that wants it: recorded from the default
//! output's monitor (PulseAudio or PipeWire), following it when another output is chosen.
//! And what the peer plays, while its screen is viewed here.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::mic::{Capture, Playback};
use crate::avcodec::AudioDecoder;
use crate::mic_encoder::{KIND_OPUS, SoundEncoder};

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

/// Payload kinds besides Opus (docs/protocol.md, Audio).
const KIND_COOKIE: u8 = 0;
const KIND_AAC: u8 = 1;

/// Plays the viewed peer's sound, from its payloads. From one thread at a time.
#[derive(Default)]
pub struct SoundPlayer {
    cookie: Vec<u8>,
    aac: Option<AudioDecoder>,
    opus: Option<opus::Decoder>,
    playback: Option<Playback>,
    /// There is nothing to play it on.
    failed: bool,
}

impl SoundPlayer {
    pub fn handle(&mut self, payload: &[u8]) {
        let Some((&kind, body)) = payload.split_first() else { return };
        if self.failed || body.is_empty() {
            return;
        }
        let mut samples = Vec::with_capacity(1024);
        match kind {
            KIND_COOKIE => {
                if body != self.cookie {
                    self.cookie = body.to_vec();
                    self.aac = AudioDecoder::new(body);
                    if self.aac.is_none() {
                        tracing::warn!("can't decode the other computer's sound (is FFmpeg's libavcodec installed?)");
                    }
                }
                return;
            }
            KIND_AAC => {
                let Some(decoder) = self.aac.as_mut() else { return };
                decoder.decode_stereo(body, &mut samples);
            }
            KIND_OPUS => {
                if self.opus.is_none() {
                    self.opus = opus::Decoder::new(48_000, opus::Channels::Stereo).ok();
                }
                let Some(decoder) = self.opus.as_mut() else { return };
                samples.resize(5760 * 2, 0.0); // the longest an Opus packet can be
                let decoded = decoder.decode_float(body, &mut samples, false).unwrap_or(0);
                samples.truncate(decoded * 2);
            }
            _ => return,
        }
        if samples.is_empty() {
            return;
        }
        if self.playback.is_none() {
            self.playback = Playback::start_on(None, 2, c"Sound of the other computer");
            self.failed = self.playback.is_none();
        }
        if let Some(playback) = &self.playback {
            playback.play(samples);
        }
    }
}
