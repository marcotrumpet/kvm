//! A viewer that asked for text focus hears about it from the host, only while it views
//! and controls the host. Needs local discovery (mDNS) or the internet, so it is ignored
//! by default: `cargo test -p kvm-core --test text_focus -- --ignored`

use std::time::Duration;

use kvm_core::video::{CODEC_HEVC, TEXT_FOCUS};
use kvm_core::{Event, Node, VideoParams};
use tokio::sync::mpsc::UnboundedReceiver;

async fn node(name: &str) -> Node {
    let dir = std::env::temp_dir().join(format!("kvm-test-focus-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Node::bind(&dir, name).await.unwrap()
}

async fn next(events: &mut UnboundedReceiver<Event>, want: impl Fn(&Event) -> bool) -> Event {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = events.recv().await.expect("link ended");
            if want(&event) {
                return event;
            }
        }
    })
    .await
    .expect("timed out")
}

fn params(codecs: u8) -> VideoParams {
    VideoParams {
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate_kbps: 40_000,
        prefer: 0,
        display: 0,
        fit_host: 0,
        codecs,
        audio: false,
        text_size: 0,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn host_tells_the_viewer_about_text_fields() {
    let viewer = node("viewer").await;
    let host = node("host").await;
    let (to_host, mut viewer_events) = viewer.link(host.id());
    let (to_viewer, mut host_events) = host.link(viewer.id());
    next(&mut viewer_events, |e| matches!(e, Event::Connected { .. })).await;
    next(&mut host_events, |e| matches!(e, Event::Connected { .. })).await;

    // A viewer that didn't ask (an older one) never gets it, controlling or not.
    to_host.request_video(params(CODEC_HEVC));
    next(&mut host_events, |e| matches!(e, Event::VideoRequested(_))).await;
    to_host.enter();
    next(&mut host_events, |e| *e == Event::Entered).await;
    assert!(!to_viewer.text_focus_wanted());

    // One that asks, while it controls.
    to_host.request_video(params(CODEC_HEVC | TEXT_FOCUS));
    next(&mut host_events, |e| matches!(e, Event::VideoRequested(p) if p.codecs & TEXT_FOCUS != 0)).await;
    assert!(to_viewer.text_focus_wanted());
    to_viewer.send_text_focus(true, false);
    let event = next(&mut viewer_events, |e| matches!(e, Event::TextFocus { .. })).await;
    assert_eq!(event, Event::TextFocus { editing: true, secure: false });
    to_viewer.send_text_focus(true, true);
    let event = next(&mut viewer_events, |e| matches!(e, Event::TextFocus { .. })).await;
    assert_eq!(event, Event::TextFocus { editing: true, secure: true });

    // Not while it only watches.
    to_host.leave();
    next(&mut host_events, |e| *e == Event::Left).await;
    assert!(!to_viewer.text_focus_wanted());

    // Nor once it stops viewing.
    to_host.enter();
    next(&mut host_events, |e| *e == Event::Entered).await;
    assert!(to_viewer.text_focus_wanted());
    to_host.stop_video();
    next(&mut host_events, |e| *e == Event::VideoStopped).await;
    assert!(!to_viewer.text_focus_wanted());
}
