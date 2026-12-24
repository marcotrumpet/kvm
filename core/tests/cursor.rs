//! A viewer that draws the host's pointer itself: the host sends its position and image
//! only to such a viewer, and positions come with the viewer's motion the host hadn't
//! applied yet. Needs local discovery (mDNS) or the internet, so it is ignored by default:
//! `cargo test -p kvm-core --test cursor -- --ignored`

use std::time::Duration;

use kvm_core::protocol::CursorImage;
use kvm_core::video::{CODEC_HEVC, DRAWS_CURSOR};
use kvm_core::{Event, Node, VideoParams};
use tokio::sync::mpsc::UnboundedReceiver;

async fn node(name: &str) -> Node {
    let dir = std::env::temp_dir().join(format!("kvm-test-cursor-{name}-{}", std::process::id()));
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
async fn viewer_draws_the_host_pointer() {
    let viewer = node("viewer").await;
    let host = node("host").await;
    let (to_host, mut viewer_events) = viewer.link(host.id());
    let (to_viewer, mut host_events) = host.link(viewer.id());
    next(&mut viewer_events, |e| matches!(e, Event::Connected { .. })).await;
    next(&mut host_events, |e| matches!(e, Event::Connected { .. })).await;

    // A viewer that doesn't draw the pointer (an older one): it stays in the picture.
    to_host.request_video(params(CODEC_HEVC));
    next(&mut host_events, |e| matches!(e, Event::VideoRequested(_))).await;
    assert!(!to_viewer.cursor_supported());
    assert!(!to_viewer.send_cursor(1, 2, true, 1));

    // One that does.
    to_host.request_video(params(CODEC_HEVC | DRAWS_CURSOR));
    next(&mut host_events, |e| matches!(e, Event::VideoRequested(p) if p.codecs & DRAWS_CURSOR != 0)).await;
    assert!(to_viewer.cursor_supported());
    let image = CursorImage {
        shape: 1, hot_x: 4, hot_y: 4, width: 17, height: 23, display_width: 1920, display_height: 1080,
        png: vec![1, 2, 3],
    };
    to_viewer.send_cursor_image(image.clone());
    assert_eq!(next(&mut viewer_events, |e| matches!(e, Event::CursorImage(_))).await, Event::CursorImage(image));
    assert!(to_viewer.send_cursor(100, 200, true, 1));
    let event = next(&mut viewer_events, |e| matches!(e, Event::Cursor { .. })).await;
    assert_eq!(event, Event::Cursor { x: 100, y: 200, visible: true, shape: 1, pending_dx: 0, pending_dy: 0 });

    // Controlling: motion the host hasn't applied when it reads its pointer is pending.
    to_host.enter();
    next(&mut host_events, |e| *e == Event::Entered).await;
    to_host.send_motion(10, -5, 0, 0);
    next(&mut host_events, |e| *e == Event::Move { dx: 10, dy: -5 }).await;
    // The viewer moves on while the host reads its pointer.
    to_host.send_motion(3, 4, 0, 0);
    assert!(to_viewer.send_cursor(110, 195, true, 1));
    let Event::Cursor { pending_dx, pending_dy, .. } = next(&mut viewer_events, |e| matches!(e, Event::Cursor { .. })).await else {
        unreachable!()
    };
    // Either the second move was applied before the position was read, or it is pending.
    assert!((pending_dx, pending_dy) == (3, 4) || (pending_dx, pending_dy) == (0, 0), "{pending_dx}, {pending_dy}");
    next(&mut host_events, |e| *e == Event::Move { dx: 3, dy: 4 }).await;
    assert!(to_viewer.send_cursor(113, 199, true, 1));
    let event = next(&mut viewer_events, |e| matches!(e, Event::Cursor { .. })).await;
    assert_eq!(event, Event::Cursor { x: 113, y: 199, visible: true, shape: 1, pending_dx: 0, pending_dy: 0 });

    // Stopping the stream stops the positions.
    to_host.stop_video();
    next(&mut host_events, |e| *e == Event::VideoStopped).await;
    assert!(!to_viewer.send_cursor(1, 1, true, 1));
}

/// What a viewer asks for in the same moment it connects finds the session there: or the app
/// would think it can't send the pointer, and keep it in the picture.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn the_session_is_there_for_its_first_events() {
    // The host dials (the smaller id does), so the request comes right behind the handshake.
    let (mut host, mut viewer) = (node("first").await, node("second").await);
    if host.id() > viewer.id() {
        std::mem::swap(&mut host, &mut viewer);
    }
    for round in 0..15 {
        let (to_host, mut viewer_events) = viewer.link(host.id());
        let (to_viewer, mut host_events) = host.link(viewer.id());
        next(&mut viewer_events, |e| matches!(e, Event::Connected { .. })).await;
        to_host.request_video(params(DRAWS_CURSOR));
        let first = next(&mut host_events, |e| matches!(e, Event::Connected { .. } | Event::VideoRequested(_))).await;
        assert!(matches!(first, Event::Connected { .. }), "round {round}: asked before it was connected");
        next(&mut host_events, |e| matches!(e, Event::VideoRequested(_))).await;
        assert!(to_viewer.cursor_supported(), "round {round}");
    }
}
