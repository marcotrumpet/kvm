//! Test harness for the core: connects two machines without any OS input integration.
//!
//!   kvm-cli id
//!   kvm-cli run --peer <ID of the other machine> --synthetic 5 --bench 10
//!
//!   kvm-cli discover [--accept]       list KVM machines on this network
//!   kvm-cli pair --peer <ID>          ask a machine to pair
//!   kvm-cli host                      act as a computer for remote controls (iPhone, iPad):
//!                                     accept every pairing, print what arrives
//!
//! Use `--state <dir>` (and `--name`) to run two instances on one machine.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use kvm_core::{EndpointId, Event, Link, Node, NodeEvent, VideoParams};

#[derive(Parser)]
struct Cli {
    /// Directory holding this machine's identity [default: ~/.kvm-cli].
    #[arg(long)]
    state: Option<PathBuf>,
    /// Name shown to other machines [default: hostname].
    #[arg(long)]
    name: Option<String>,
    /// Go through a relay server only, as when the other machine can't be reached directly.
    #[arg(long)]
    relay_only: bool,
    /// Don't look on the local network, as iPhone and iPad don't.
    #[arg(long, conflicts_with = "relay_only")]
    no_mdns: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print this machine's id (share it with the peer).
    Id,
    /// Connect to the peer and print what arrives.
    Run {
        #[arg(long)]
        peer: EndpointId,
        /// Take control of the peer and send 1 kHz synthetic motion for this many seconds.
        #[arg(long)]
        synthetic: Option<u64>,
        /// Ping at 100 Hz for this many seconds and report round-trip latency.
        #[arg(long)]
        bench: Option<u64>,
        /// View the peer's (synthetic) screen for this many seconds and report frame stats.
        #[arg(long)]
        view: Option<u64>,
        /// Largest picture to ask for when viewing.
        #[arg(long, default_value = "1920x1080", value_parser = parse_size)]
        size: (u16, u16),
        /// Lay out the peer's desktop for the viewer: 1 its size, 2 its shape, 3 an extra screen.
        #[arg(long, default_value_t = 0)]
        fit: u8,
        /// Desktop size on the peer: 1 smaller text, 2 larger, 3 largest.
        #[arg(long, default_value_t = 0)]
        text_size: u8,
        /// Which of the peer's displays to view (an id from its list).
        #[arg(long, default_value_t = 0)]
        display: u32,
        /// Ask for the peer's sound too.
        #[arg(long)]
        audio: bool,
        /// Ask for the pointer separately from the picture.
        #[arg(long)]
        cursor: bool,
        /// Connect as a remote control (iPhone, iPad), which is told about text fields too.
        #[arg(long)]
        remote: bool,
        /// Append the frames received to this file, as H.264 (for ffmpeg).
        #[arg(long)]
        save: Option<PathBuf>,
        /// Input to send, separated by semicolons: "enter; text ciao; abs 0.5 0.5 0;
        /// move 100 0; key 04; button 0; scroll 0 30; wheel 0 1; gesture 0 1 500;
        /// confine 0 15; wait 500; leave".
        #[arg(long = "do")]
        script: Option<String>,
        /// Bitrate to ask for when viewing, in kbit/s.
        #[arg(long, default_value_t = 8000)]
        kbps: u32,
        /// Send these files or folders once connected.
        #[arg(long, num_args = 1..)]
        send: Vec<PathBuf>,
        /// Send this text as clipboard contents once connected.
        #[arg(long)]
        clip: Option<String>,
        /// Send `--send` files as clipboard contents (to the peer's clipboard cache).
        #[arg(long)]
        clip_files: bool,
        /// Say this is where the displays are, as the JSON list in docs/protocol.md.
        #[arg(long)]
        displays: Option<String>,
        /// Say this is how to wake this computer: a MAC address in hex, without colons.
        #[arg(long)]
        wake_address: Option<String>,
        /// When the peer moves its pointer across to here, send it back after this many
        /// milliseconds, from the middle of the side of this display.
        #[arg(long, num_args = 2, value_names = ["MS", "DISPLAY"])]
        exit_after: Vec<u32>,
        /// Where received files go [default: ~/Downloads].
        #[arg(long)]
        downloads: Option<PathBuf>,
    },
    /// Print KVM machines discovered on the local network and pairing requests.
    Discover {
        /// Accept every pairing request.
        #[arg(long)]
        accept: bool,
    },
    /// Ask a machine to pair, and wait for its answer.
    Pair {
        #[arg(long)]
        peer: EndpointId,
    },
    /// Accept remote controls (pairing included) and print the input they send.
    Host {
        /// Remote controls already paired.
        #[arg(long, num_args = 1..)]
        allow: Vec<EndpointId>,
        /// Send these files or folders each time one connects.
        #[arg(long, num_args = 1..)]
        send: Vec<PathBuf>,
        /// Where received files go [default: ~/Downloads].
        #[arg(long)]
        downloads: Option<PathBuf>,
    },
}

#[derive(Default)]
struct Stats {
    moves: u64,
    dx: i64,
    dy: i64,
    keys: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,kvm_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let state = cli.state.unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".kvm-cli")
    });
    let host = cli.name.unwrap_or_else(|| {
        std::process::Command::new("hostname")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "kvm-cli".into())
    });
    let node = match (cli.relay_only, cli.no_mdns) {
        (true, _) => Node::bind_relay_only(&state, host).await?,
        (_, true) => Node::bind_without_mdns(&state, host).await?,
        _ => Node::bind(&state, host).await?,
    };
    let (peer, remote, synthetic, bench, view, asked, save, script, send, clip, clip_files, displays, wake_address, exit_after) = match cli.command {
        Command::Run {
            peer, synthetic, bench, view, size, fit, text_size, display, audio, cursor, remote, save, script, kbps, send, clip, clip_files,
            displays, wake_address, exit_after, downloads,
        } => {
            if let Some(dir) = downloads {
                kvm_core::set_clipboard_dir(dir.join("clipboard"));
                kvm_core::set_download_dir(dir);
            }
            let asked = VideoParams {
                max_width: size.0,
                max_height: size.1,
                fps: 60,
                bitrate_kbps: kbps,
                prefer: 0,
                display,
                fit_host: fit,
                codecs: if cursor { kvm_core::video::DRAWS_CURSOR } else { 0 }
                    | if remote { kvm_core::video::TEXT_FOCUS } else { 0 },
                audio,
                text_size,
            };
            (peer, remote, synthetic, bench, view, asked, save, script, send, clip, clip_files, displays, wake_address, exit_after)
        }
        Command::Id => {
            println!("{}", node.id());
            node.close().await;
            return Ok(());
        }
        Command::Discover { accept } => return watch_node(node, None, accept).await,
        Command::Pair { peer } => return watch_node(node, Some(peer), false).await,
        Command::Host { allow, send, downloads } => {
            if let Some(dir) = downloads {
                kvm_core::set_download_dir(dir);
            }
            return host_remotes(node, allow, send).await;
        }
    };
    println!("me:   {}\npeer: {peer}", node.id());

    let (link, mut events) = if remote { node.dial(peer) } else { node.link(peer) };
    let link = Arc::new(link);
    let mut started_jobs = false;
    let mut latencies = Vec::new();
    let mut bench_until = None;
    let mut stats = Stats::default();
    let mut host_video: Option<tokio::task::JoinHandle<()>> = None;
    let host_kbps = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut view_until: Option<Instant> = None;
    let (mut frames, mut frame_bytes, mut keyframes, mut keyframe_requests) = (0u64, 0u64, 0u64, 0u64);
    let mut window = Stats::default();
    let (mut sounds, mut sound_bytes, mut positions, mut position) = (0u64, 0u64, 0u64, (0, 0, false, 0));
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    // One for the whole loop: a new one each time round misses a signal that comes in between.
    let mut stop = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            Some(event) = events.recv() => match event {
                Event::Move { dx, dy } => {
                    for s in [&mut stats, &mut window] {
                        s.moves += 1;
                        s.dx += dx;
                        s.dy += dy;
                    }
                }
                Event::Latency(rtt) => {
                    if bench_until.is_some_and(|t| Instant::now() < t) {
                        latencies.push(rtt);
                    }
                }
                Event::Key { code, down } => {
                    stats.keys += 1;
                    println!("key 0x{code:02x} {}", if down { "down" } else { "up" });
                }
                Event::Left => {
                    println!("left: {} motion updates, total dx={} dy={}, {} key events",
                        stats.moves, stats.dx, stats.dy, stats.keys);
                    stats = Stats::default();
                }
                Event::VideoRequested(params) => {
                    println!("VideoRequested({params:?}): sending synthetic frames");
                    host_video = Some(tokio::spawn(synthetic_video(link.clone(), params, host_kbps.clone())));
                }
                Event::VideoStopped => {
                    println!("VideoStopped");
                    if let Some(task) = host_video.take() {
                        task.abort();
                    }
                }
                Event::VideoBitrate(kbps) => {
                    println!("  host: bitrate -> {kbps} kbit/s");
                    host_kbps.store(kbps, std::sync::atomic::Ordering::Relaxed);
                }
                Event::Clipboard(bytes) => {
                    println!("Clipboard: {} bytes: {:?}", bytes.len(), String::from_utf8_lossy(&bytes[..bytes.len().min(200)]));
                }
                Event::FileSendProgress { .. } | Event::FileReceiveProgress { .. } => {}
                Event::KeyframeRequested => {
                    keyframe_requests += 1;
                }
                Event::VideoFrame { payload, keyframe } => {
                    frames += 1;
                    frame_bytes += payload.len() as u64;
                    keyframes += keyframe as u64;
                    if let Some(path) = &save {
                        save_frame(path, &payload);
                    }
                }
                Event::Connected { .. } => {
                    println!("{event:?}");
                    if !started_jobs {
                        started_jobs = true;
                        if let Some(list) = displays.clone() {
                            link.send_display_list(list.into_bytes());
                        }
                        if let Some(mac) = wake_address.as_ref().and_then(|m| u64::from_str_radix(m, 16).ok()) {
                            link.send_wake_address(mac.to_be_bytes()[2..].to_vec());
                        }
                        if let Some(text) = clip.clone() {
                            // One entry: see docs/protocol.md, Clipboard.
                            let mut payload = b"\x00\x01\x00\x0atext/plain".to_vec();
                            payload.extend_from_slice(&(text.len() as u32).to_be_bytes());
                            payload.extend_from_slice(text.as_bytes());
                            link.send_clipboard(payload);
                        }
                        if !send.is_empty() {
                            println!("sending files: transfer {:?}", link.send_files(send.clone(), clip_files));
                        }
                        if let Some(secs) = view {
                            view_until = Some(Instant::now() + Duration::from_secs(secs));
                            link.request_video(asked);
                        }
                        if let Some(secs) = synthetic {
                            tokio::spawn(synthetic_input(link.clone(), secs));
                        }
                        if let Some(script) = script.clone() {
                            tokio::spawn(scripted_input(link.clone(), script));
                        }
                        if let Some(secs) = bench {
                            bench_until = Some(Instant::now() + Duration::from_secs(secs));
                            tokio::spawn(bench_pings(link.clone(), secs));
                        }
                    }
                }
                Event::Confine { edges, .. } => {
                    println!("{event:?}");
                    if let [ms, display] = exit_after[..] {
                        let link = link.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                            link.edge_exit(edges.trailing_zeros() as u8, 32768, display);
                        });
                    }
                }
                Event::Audio(payload) => {
                    sounds += 1;
                    sound_bytes += payload.len() as u64;
                }
                Event::Cursor { x, y, visible, shape, .. } => {
                    positions += 1;
                    position = (x, y, visible, shape);
                }
                Event::CursorImage(image) => println!(
                    "CursorImage: shape {}, {}x{} at {},{}, {} bytes, display {}x{}",
                    image.shape, image.width, image.height, image.hot_x, image.hot_y, image.png.len(),
                    image.display_width, image.display_height
                ),
                Event::DisplayList(json) => println!("DisplayList: {}", String::from_utf8_lossy(&json)),
                other => println!("{other:?}"),
            },
            _ = tick.tick() => {
                if window.moves > 0 {
                    println!("  {} motion updates/s (dx={} dy={})", window.moves, window.dx, window.dy);
                    window = Stats::default();
                }
                if view_until.is_some() && frames > 0 {
                    println!("  video: {frames} frames/s, {:.1} Mbit/s, {keyframes} keyframes, {keyframe_requests} keyframe requests",
                        frame_bytes as f64 * 8.0 / 1e6);
                    (frames, frame_bytes, keyframes) = (0, 0, 0);
                }
                if sounds > 0 {
                    println!("  sound: {sounds} packets/s, {:.0} kbit/s", sound_bytes as f64 * 8.0 / 1e3);
                    (sounds, sound_bytes) = (0, 0);
                }
                if positions > 0 {
                    println!("  pointer: {positions} positions/s, last {position:?}");
                    positions = 0;
                }
                if view_until.is_some_and(|t| Instant::now() >= t) {
                    view_until = None;
                    link.stop_video();
                    println!("view: stopped");
                }
                if bench_until.is_some_and(|t| Instant::now() >= t) {
                    bench_until = None;
                    report_latency(&mut latencies);
                }
            }
            _ = &mut stop => break,
        }
    }
    drop(link);
    node.close().await;
    Ok(())
}

/// Accepts every remote control that asks to pair, and prints what they send.
async fn host_remotes(node: Node, allow: Vec<EndpointId>, send: Vec<PathBuf>) -> Result<()> {
    println!("me: {}", node.id());
    node.set_discoverable(true);
    let mut allowed: std::collections::HashSet<_> = allow.into_iter().collect();
    let mut node_events = node.events().expect("events taken once");
    let (mut link, mut events) = node.accept_remotes(allowed.clone());
    // One for the whole loop: a new one each time round misses a signal that comes in between.
    let mut stop = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            Some(event) = node_events.recv() => {
                println!("{event:?}");
                if let NodeEvent::PairRequest { id, remote: true, .. } = event {
                    println!("accepting: {}", node.respond_pairing(id, true));
                    allowed.insert(id);
                    drop(link);
                    (link, events) = node.accept_remotes(allowed.clone());
                }
            }
            Some(event) = events.recv() => match event {
                Event::Connected { .. } => {
                    println!("{event:?}");
                    link.send_clipboard(b"\x00\x01\x00\x0atext/plain\x00\x00\x00\x05hello".to_vec());
                    if !send.is_empty() {
                        link.send_files(send.clone(), false);
                    }
                }
                Event::Latency(_) | Event::FileSendProgress { .. } | Event::FileReceiveProgress { .. } => {}
                other => println!("{other:?}"),
            },
            _ = &mut stop => break,
        }
    }
    drop(link);
    node.close().await;
    Ok(())
}

/// Prints machine-level events; with `pair`, exits once that machine has answered.
async fn watch_node(node: Node, pair: Option<EndpointId>, accept: bool) -> Result<()> {
    println!("me: {}", node.id());
    node.set_discoverable(pair.is_none());
    let mut events = node.events().expect("events taken once");
    if let Some(peer) = pair {
        node.request_pairing(peer, false);
    }
    // One for the whole loop: a new one each time round misses a signal that comes in between.
    let mut stop = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            Some(event) = events.recv() => {
                println!("{event:?}");
                match event {
                    NodeEvent::PairRequest { id, .. } if accept => {
                        println!("accepting: {}", node.respond_pairing(id, true));
                    }
                    NodeEvent::PairResult { id, .. } if Some(id) == pair => break,
                    _ => {}
                }
            }
            _ = &mut stop => break,
        }
    }
    node.close().await;
    Ok(())
}

async fn synthetic_input(link: Arc<Link>, secs: u64) {
    tokio::time::sleep(Duration::from_millis(500)).await;
    link.enter();
    link.send_key(0xE1, true); // left shift, held for the whole run
    let mut tick = tokio::time::interval(Duration::from_millis(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut sent = 0i64;
    while Instant::now() < end {
        tick.tick().await;
        link.send_motion(1, 0, 0, 0);
        sent += 1;
    }
    link.send_key(0x04, true); // 'a'
    link.send_key(0x04, false);
    // Shift is still held: the peer must release it when control leaves.
    link.leave();
    println!("synthetic: sent {sent} motion updates (expect peer dx={sent}), 'a' tap, shift held then leave");
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let parsed = s.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
    parsed.ok_or_else(|| "a size like 1920x1080".into())
}

/// Input from `--do`.
async fn scripted_input(link: Arc<Link>, script: String) {
    for step in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let (what, rest) = step.split_once(' ').unwrap_or((step, ""));
        let n: Vec<f64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        let at = |i: usize| n.get(i).copied().unwrap_or(0.0);
        match what {
            "enter" => link.enter(),
            "leave" => link.leave(),
            "wait" => tokio::time::sleep(Duration::from_millis(at(0) as u64)).await,
            "text" => link.send_text(rest.replace("\\n", "\n")),
            "abs" => link.pointer_abs((at(0) * 65535.0) as u16, (at(1) * 65535.0) as u16, at(2) as u32),
            "move" => link.send_motion(at(0) as i64, at(1) as i64, 0, 0),
            "scroll" => link.send_motion(0, 0, at(0) as i64, at(1) as i64),
            "wheel" => link.send_wheel(at(0) as i16, at(1) as i16),
            "gesture" => link.send_gesture(at(0) as u8, at(1) as u8, at(2) as i32),
            "confine" => link.confine(at(0) as u32, at(1) as u8),
            "button" => {
                link.send_button(at(0) as u8, true);
                link.send_button(at(0) as u8, false);
            }
            "key" => {
                // Held together, as HID usages in hex: "key e0 06" is Ctrl+C.
                let keys: Vec<u16> = rest.split_whitespace().filter_map(|k| u16::from_str_radix(k, 16).ok()).collect();
                keys.iter().for_each(|k| link.send_key(*k, true));
                keys.iter().rev().for_each(|k| link.send_key(*k, false));
            }
            _ => println!("don't know how to {step:?}"),
        }
        println!("did: {step}");
    }
}

/// A frame's payload (docs/protocol.md) as H.264 with start codes, at the end of `path`.
fn save_frame(path: &std::path::Path, payload: &[u8]) {
    use std::io::Write;
    let mut out = Vec::new();
    let mut unit = |bytes: &[u8]| {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(bytes);
    };
    let be = |b: &[u8]| b.iter().fold(0usize, |n, v| n << 8 | *v as usize);
    let (Some(&head), Some(&sets)) = (payload.first(), payload.get(1)) else { return };
    let (size, mut rest) = ((head & 0x7F) as usize, &payload[2..]);
    for _ in 0..sets {
        let len = be(&rest[..2]);
        unit(&rest[2..2 + len]);
        rest = &rest[2 + len..];
    }
    while rest.len() > size {
        let len = be(&rest[..size]);
        unit(&rest[size..size + len]);
        rest = &rest[size + len..];
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
    if let Err(err) = file.and_then(|mut f| f.write_all(&out)) {
        println!("saving frames: {err}");
    }
}

/// Stands in for screen capture + encoding: frames sized for the requested bitrate, with a
/// keyframe (4x larger) every second or whenever a frame was refused or requested.
async fn synthetic_video(link: Arc<Link>, params: VideoParams, kbps: Arc<std::sync::atomic::AtomicU32>) {
    let fps = params.fps.max(1) as u64;
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / fps));
    let (mut n, mut refused, mut force_key) = (0u64, 0u64, true);
    loop {
        tick.tick().await;
        let rate = match kbps.load(std::sync::atomic::Ordering::Relaxed) {
            0 => params.bitrate_kbps,
            k => k,
        };
        let frame_bytes = (rate as u64 * 1000 / 8 / fps) as usize;
        let keyframe = force_key || n % fps == 0;
        let size = if keyframe { frame_bytes * 4 } else { frame_bytes };
        if link.send_video_frame(vec![0xAB; size], keyframe) {
            force_key = false;
        } else {
            refused += 1;
            force_key = true;
            if refused % 30 == 1 {
                println!("  host: {refused} frames refused so far (link behind)");
            }
        }
        n += 1;
    }
}

async fn bench_pings(link: Arc<Link>, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    while Instant::now() < end {
        tick.tick().await;
        link.ping();
    }
}

fn report_latency(samples: &mut Vec<Duration>) {
    if samples.is_empty() {
        println!("bench: no samples");
        return;
    }
    samples.sort();
    let pct = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize];
    println!(
        "bench: {} samples, rtt p50={:?} p95={:?} p99={:?} max={:?}",
        samples.len(),
        pct(0.50),
        pct(0.95),
        pct(0.99),
        samples[samples.len() - 1]
    );
    samples.clear();
}
