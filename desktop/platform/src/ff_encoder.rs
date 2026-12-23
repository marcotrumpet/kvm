//! H.264 through the system's FFmpeg, loaded at run time like the decoder
//! ([`crate::avcodec`]): on the graphics card (NVENC for NVIDIA, VA-API for Intel and AMD),
//! else with x264, which is several times faster than OpenH264. NV12 in, Annex B out, one
//! frame in, one out.
//!
//! Without headers, the few fields that only exist as struct members are set by their
//! offsets, which FFmpeg keeps within a libavcodec major version: [`LAYOUTS`] has the ones
//! of the majors checked (with offsetof, on 64-bit), and other versions aren't used.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libloading::Library;

use crate::avcodec::{Frame, Packet, library_names};

#[derive(Debug, Clone, Copy)]
struct Offsets {
    /// libavcodec's major version.
    major: u32,
    time_base: usize,
    width: usize,
    pix_fmt: usize,
    ctx_hw_frames: usize,
    pict_type: usize,
    /// AVHWFramesContext's initial_pool_size; then format, sw_format, width and height.
    pool: usize,
}

const BIT_RATE: usize = 56;
const PTS: usize = 136;
const PACKET_FLAGS: usize = 40;

#[rustfmt::skip]
const LAYOUTS: &[Offsets] = &[
    Offsets { major: 62, time_base: 84, width: 112, pix_fmt: 136, ctx_hw_frames: 552, pict_type: 120, pool: 56 },
    Offsets { major: 61, time_base: 84, width: 116, pix_fmt: 140, ctx_hw_frames: 552, pict_type: 124, pool: 56 },
    Offsets { major: 60, time_base: 100, width: 116, pix_fmt: 136, ctx_hw_frames: 840, pict_type: 124, pool: 64 },
    Offsets { major: 59, time_base: 100, width: 116, pix_fmt: 136, ctx_hw_frames: 848, pict_type: 124, pool: 64 },
    Offsets { major: 58, time_base: 100, width: 116, pix_fmt: 136, ctx_hw_frames: 1008, pict_type: 124, pool: 64 },
];

const HWDEVICE_VAAPI: c_int = 3;
const PICTURE_I: c_int = 1;
const SEARCH_CHILDREN: c_int = 1;
const KEY: c_int = 1;

struct Api {
    offsets: Offsets,
    find: unsafe extern "C" fn(*const c_char) -> *const c_void,
    alloc_context: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    open: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int,
    free_context: unsafe extern "C" fn(*mut *mut c_void),
    send_frame: unsafe extern "C" fn(*mut c_void, *const Frame) -> c_int,
    receive_packet: unsafe extern "C" fn(*mut c_void, *mut Packet) -> c_int,
    packet_alloc: unsafe extern "C" fn() -> *mut Packet,
    packet_unref: unsafe extern "C" fn(*mut Packet),
    packet_free: unsafe extern "C" fn(*mut *mut Packet),
    frame_alloc: unsafe extern "C" fn() -> *mut Frame,
    frame_unref: unsafe extern "C" fn(*mut Frame),
    frame_free: unsafe extern "C" fn(*mut *mut Frame),
    opt_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,
    pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int,
    log_level: unsafe extern "C" fn(c_int),
    device_create: unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int,
    frames_alloc: unsafe extern "C" fn(*mut c_void) -> *mut *mut u8,
    frames_init: unsafe extern "C" fn(*mut c_void) -> c_int,
    get_buffer: unsafe extern "C" fn(*mut c_void, *mut Frame, c_int) -> c_int,
    transfer: unsafe extern "C" fn(*mut Frame, *const Frame, c_int) -> c_int,
    buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    buffer_unref: unsafe extern "C" fn(*mut *mut c_void),
    _libraries: (Library, Library),
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    if cfg!(not(target_pointer_width = "64")) {
        return None;
    }
    API.get_or_init(|| {
        LAYOUTS.iter().flat_map(|o| library_names(o.major).into_iter().map(move |n| (*o, n))).find_map(
            |(offsets, (codec, util))| unsafe {
                let codec = Library::new(codec).ok()?;
                let util = Library::new(util).ok()?;
                macro_rules! sym {
                    ($lib:expr, $name:literal) => {
                        *$lib.get(concat!($name, "\0").as_bytes()).ok()?
                    };
                }
                Some(Api {
                    offsets,
                    find: sym!(codec, "avcodec_find_encoder_by_name"),
                    alloc_context: sym!(codec, "avcodec_alloc_context3"),
                    open: sym!(codec, "avcodec_open2"),
                    free_context: sym!(codec, "avcodec_free_context"),
                    send_frame: sym!(codec, "avcodec_send_frame"),
                    receive_packet: sym!(codec, "avcodec_receive_packet"),
                    packet_alloc: sym!(codec, "av_packet_alloc"),
                    packet_unref: sym!(codec, "av_packet_unref"),
                    packet_free: sym!(codec, "av_packet_free"),
                    frame_alloc: sym!(util, "av_frame_alloc"),
                    frame_unref: sym!(util, "av_frame_unref"),
                    frame_free: sym!(util, "av_frame_free"),
                    opt_set: sym!(util, "av_opt_set"),
                    pix_fmt: sym!(util, "av_get_pix_fmt"),
                    log_level: sym!(util, "av_log_set_level"),
                    device_create: sym!(util, "av_hwdevice_ctx_create"),
                    frames_alloc: sym!(util, "av_hwframe_ctx_alloc"),
                    frames_init: sym!(util, "av_hwframe_ctx_init"),
                    get_buffer: sym!(util, "av_hwframe_get_buffer"),
                    transfer: sym!(util, "av_hwframe_transfer_data"),
                    buffer_ref: sym!(util, "av_buffer_ref"),
                    buffer_unref: sym!(util, "av_buffer_unref"),
                    _libraries: (codec, util),
                })
            },
        )
    })
    .as_ref()
}

/// Writes a field of an FFmpeg struct.
unsafe fn put<T>(base: *mut c_void, offset: usize, value: T) {
    unsafe { base.cast::<u8>().add(offset).cast::<T>().write(value) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Nvenc,
    Vaapi,
    X264,
}

/// An open encoder.
pub struct SystemEncoder {
    api: &'static Api,
    kind: Kind,
    context: *mut c_void,
    frame: *mut Frame,
    /// The frame on the graphics card (VA-API).
    surface: *mut Frame,
    packet: *mut Packet,
    device: *mut c_void,
    frames: *mut c_void,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    wanted_kbps: u32,
    opened: Instant,
    count: i64,
}

// Used from one thread at a time.
unsafe impl Send for SystemEncoder {}

impl SystemEncoder {
    /// The first that works on this machine, or None. KVM_ENCODER (nvenc, vaapi, x264) picks
    /// one; anything else there, none.
    pub fn new(width: u32, height: u32, fps: u32, kbps: u32) -> Option<SystemEncoder> {
        let only = std::env::var("KVM_ENCODER").ok();
        let kinds = [(Kind::Nvenc, "nvenc"), (Kind::Vaapi, "vaapi"), (Kind::X264, "x264")];
        kinds.into_iter().filter(|(_, name)| only.as_deref().is_none_or(|o| o == *name)).find_map(|(kind, _)| {
            let mut encoder = Self::open(kind, width, height, fps, kbps)?;
            // Some only fail once they get a picture.
            let gray = vec![128u8; (width * height * 3 / 2) as usize];
            match encoder.encode(&gray, true) {
                Ok(Some((_, true))) => Self::open(kind, width, height, fps, kbps),
                _ => None,
            }
        })
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::Nvenc => "NVENC",
            Kind::Vaapi => "VA-API",
            Kind::X264 => "x264",
        }
    }

    fn open(kind: Kind, width: u32, height: u32, fps: u32, kbps: u32) -> Option<SystemEncoder> {
        let api = api()?;
        let o = api.offsets;
        let name = match kind {
            Kind::Nvenc => c"h264_nvenc",
            Kind::Vaapi => c"h264_vaapi",
            Kind::X264 => c"libx264",
        };
        unsafe {
            (api.log_level)(if std::env::var_os("KVM_FFMPEG_LOG").is_some() { 32 } else { -8 });
            let codec = (api.find)(name.as_ptr());
            if codec.is_null() {
                return None;
            }
            // Owned from here, so dropped (and freed) on any failure.
            let mut e = SystemEncoder {
                api,
                kind,
                context: (api.alloc_context)(codec),
                frame: (api.frame_alloc)(),
                surface: (api.frame_alloc)(),
                packet: (api.packet_alloc)(),
                device: std::ptr::null_mut(),
                frames: std::ptr::null_mut(),
                width,
                height,
                fps,
                kbps,
                wanted_kbps: kbps,
                opened: Instant::now(),
                count: 0,
            };
            if e.context.is_null() || e.frame.is_null() || e.surface.is_null() || e.packet.is_null() {
                return None;
            }
            let (nv12, vaapi) = ((api.pix_fmt)(c"nv12".as_ptr()), (api.pix_fmt)(c"vaapi".as_ptr()));
            put(e.context, o.width, width as c_int);
            put(e.context, o.width + 4, height as c_int);
            put(e.context, o.time_base, [1 as c_int, fps as c_int]);
            put(e.context, o.pix_fmt, if kind == Kind::Vaapi { vaapi } else { nv12 });
            if kind == Kind::Vaapi {
                e.make_surfaces(nv12, vaapi)?;
            }
            e.rate(kbps);
            e.set(c"g", &(fps * 10).to_string());
            e.set(c"bf", "0");
            let options: &[(&CStr, &str)] = match kind {
                Kind::Nvenc => &[
                    (c"preset", "p3"), (c"tune", "ull"), (c"rc", "cbr"), (c"zerolatency", "1"), (c"delay", "0"), (c"forced-idr", "1"),
                ],
                Kind::Vaapi => &[(c"rc_mode", "CBR"), (c"async_depth", "1"), (c"idr_interval", "0")],
                Kind::X264 => &[(c"preset", "ultrafast"), (c"tune", "zerolatency"), (c"forced-idr", "1")],
            };
            for (name, value) in options {
                if !e.set(name, value) && kind == Kind::Nvenc && *name == c"preset" {
                    e.set(c"preset", "llhp"); // before FFmpeg 4.4
                }
            }
            if (api.open)(e.context, codec, std::ptr::null_mut()) < 0 {
                return None;
            }
            Some(e)
        }
    }

    fn set(&self, name: &CStr, value: &str) -> bool {
        let Ok(value) = CString::new(value) else { return false };
        unsafe { (self.api.opt_set)(self.context, name.as_ptr(), value.as_ptr(), SEARCH_CHILDREN) >= 0 }
    }

    /// Constant bitrate, with a tenth of a second of slack.
    fn rate(&self, kbps: u32) {
        let bits = kbps as i64 * 1000;
        unsafe { put(self.context, BIT_RATE, bits) };
        self.set(c"maxrate", &bits.to_string());
        self.set(c"bufsize", &(bits / 10).to_string());
    }

    /// The VA-API device, and frames on it to copy pictures to.
    unsafe fn make_surfaces(&mut self, nv12: c_int, vaapi: c_int) -> Option<()> {
        let (api, o) = (self.api, self.api.offsets);
        unsafe {
            if (api.device_create)(&mut self.device, HWDEVICE_VAAPI, std::ptr::null(), std::ptr::null_mut(), 0) < 0 {
                return None;
            }
            self.frames = (api.frames_alloc)(self.device).cast();
            if self.frames.is_null() {
                return None;
            }
            let context: *mut c_void = self.frames.cast::<u8>().add(8).cast::<*mut c_void>().read(); // AVBufferRef.data
            put(context, o.pool, 8 as c_int);
            put(context, o.pool + 4, vaapi);
            put(context, o.pool + 8, nv12);
            put(context, o.pool + 12, self.width as c_int);
            put(context, o.pool + 16, self.height as c_int);
            if (api.frames_init)(self.frames) < 0 {
                return None;
            }
            put(self.context, o.ctx_hw_frames, (api.buffer_ref)(self.frames));
        }
        Some(())
    }

    /// Whether the processor does the work.
    pub fn software(&self) -> bool {
        self.kind == Kind::X264
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.wanted_kbps = kbps;
    }

    /// VA-API can't take a new bitrate as it goes: it starts over (costing a keyframe), so
    /// only for a big enough change and not too often. True if started over.
    fn follow_bitrate(&mut self) -> bool {
        if self.wanted_kbps == self.kbps {
            return false;
        }
        if self.kind != Kind::Vaapi {
            self.kbps = self.wanted_kbps;
            self.rate(self.kbps);
            return false;
        }
        let change = (self.wanted_kbps as f64 / self.kbps.max(1) as f64 - 1.0).abs();
        if change < 0.2 || self.opened.elapsed() < Duration::from_secs(2) {
            return false;
        }
        match Self::open(self.kind, self.width, self.height, self.fps, self.wanted_kbps) {
            Some(new) => {
                *self = new;
                true
            }
            None => false,
        }
    }

    /// Encodes one NV12 picture; the access unit and whether it's a keyframe.
    pub fn encode(&mut self, nv12: &[u8], keyframe: bool) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        let keyframe = self.follow_bitrate() || keyframe;
        let (api, o) = (self.api, self.api.offsets);
        let (w, h) = (self.width as usize, self.height as usize);
        anyhow::ensure!(nv12.len() >= w * h * 3 / 2, "picture too small");
        unsafe {
            let f = &mut *self.frame;
            f.data[0] = nv12.as_ptr().cast_mut();
            f.data[1] = nv12.as_ptr().add(w * h).cast_mut();
            f.linesize[0] = w as c_int;
            f.linesize[1] = w as c_int;
            f.width = w as c_int;
            f.height = h as c_int;
            f.format = (api.pix_fmt)(c"nv12".as_ptr());
            let mut sent: *mut Frame = self.frame;
            if self.kind == Kind::Vaapi {
                (api.frame_unref)(self.surface);
                let got = (api.get_buffer)(self.frames, self.surface, 0);
                anyhow::ensure!(got >= 0, "no surface ({got})");
                let copied = (api.transfer)(self.surface, self.frame, 0);
                anyhow::ensure!(copied >= 0, "copying the picture to the graphics card ({copied})");
                sent = self.surface;
            }
            put(sent.cast(), PTS, self.count);
            put(sent.cast(), o.pict_type, if keyframe { PICTURE_I } else { 0 });
            self.count += 1;
            // The encoder keeps a copy of pictures that aren't reference counted.
            let result = (api.send_frame)(self.context, sent);
            anyhow::ensure!(result >= 0, "encoding ({result})");
            let mut out = Vec::new();
            let mut key = false;
            while (api.receive_packet)(self.context, self.packet) >= 0 {
                let p = &*self.packet;
                if !p.data.is_null() && p.size > 0 {
                    out.extend_from_slice(std::slice::from_raw_parts(p.data, p.size as usize));
                }
                key |= self.packet.cast::<u8>().add(PACKET_FLAGS).cast::<c_int>().read() & KEY != 0;
                (api.packet_unref)(self.packet);
            }
            Ok((!out.is_empty()).then_some((out, key)))
        }
    }
}

impl Drop for SystemEncoder {
    fn drop(&mut self) {
        unsafe {
            // Its data was lent: not FFmpeg's to free.
            if !self.frame.is_null() {
                (*self.frame).data = [std::ptr::null_mut(); 8];
            }
            (self.api.frame_free)(&mut self.frame);
            (self.api.frame_free)(&mut self.surface);
            (self.api.packet_free)(&mut self.packet);
            (self.api.free_context)(&mut self.context);
            (self.api.buffer_unref)(&mut self.frames);
            (self.api.buffer_unref)(&mut self.device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{H264Packager, bgra_to_nv12, unpack};

    /// Frames through libx264, by the same path as the hardware encoders', decode to the
    /// picture that went in, with keyframes where asked.
    #[test]
    fn encodes_through_ffmpeg() {
        let (w, h) = (640u32, 368u32);
        let Some(mut encoder) = SystemEncoder::open(Kind::X264, w, h, 30, 3000) else {
            assert!(std::env::var_os("KVM_REQUIRE_FFMPEG").is_none(), "FFmpeg with libx264 is required here");
            return;
        };
        let mut decoder = crate::avcodec::Decoder::new().unwrap();
        let mut packager = H264Packager::default();
        let (mut nv12, mut shown) = (Vec::new(), Vec::new());
        for n in 0..12u32 {
            // White on the left, up to a line that moves.
            let edge = 100 + n * 20;
            let picture: Vec<u8> = (0..w * h).flat_map(|i| if i % w < edge { [255u8; 4] } else { [0, 0, 0, 255] }).collect();
            bgra_to_nv12(&picture, w, h, w as usize * 4, w, h, &mut nv12);
            let (stream, key) = encoder.encode(&nv12, n == 0 || n == 7).unwrap().expect("a frame at once");
            assert_eq!(key, n == 0 || n == 7, "frame {n}");
            let payload = packager.package(&stream, key).unwrap();
            let size = decoder.decode(&unpack(&payload).unwrap().2, &mut shown);
            assert_eq!(size, Some((w as usize, h as usize)));
            let at = |x: u32| shown[((h / 2 * w + x) * 4) as usize];
            assert!(at(edge - 12) > 200 && at(edge + 12) < 55, "frame {n}");
        }
    }

    #[test]
    fn missing_hardware_is_no_encoder() {
        // Whatever this machine has, asking is safe, and what comes out works.
        if let Some(mut e) = SystemEncoder::new(640, 368, 30, 3000) {
            assert!(e.encode(&vec![128; 640 * 368 * 3 / 2], true).unwrap().is_some(), "{}", e.name());
        }
    }
}
