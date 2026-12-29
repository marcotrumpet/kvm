//! A remote control (phone, tablet) dials a computer that accepts it next to its paired
//! peer. Needs local discovery (mDNS) or the internet, so it is ignored by default:
//! `cargo test -p kvm-core --test remote -- --ignored`

use std::collections::HashSet;
use std::time::Duration;

use kvm_core::protocol::{PEN_AWAY, PEN_DOWN, PEN_ERASER, PEN_MOVE, PenSample};
use kvm_core::{Event, Node};
use tokio::sync::mpsc::UnboundedReceiver;

async fn node(name: &str) -> Node {
    let dir = std::env::temp_dir().join(format!("kvm-test-{name}-{}", std::process::id()));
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

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn remote_control_connects_and_types() {
    let computer = node("computer").await;
    let phone = node("phone").await;
    let other = node("other").await;

    // The computer keeps its paired peer and accepts the phone on the side.
    let (_peer_link, _) = computer.link(other.id());
    let (remotes, mut computer_events) = computer.accept_remotes(HashSet::from([phone.id()]));
    let (phone_link, mut phone_events) = phone.dial(computer.id());

    let Event::Connected { name, peer } = next(&mut phone_events, |e| matches!(e, Event::Connected { .. })).await else {
        unreachable!()
    };
    assert_eq!((name.as_str(), peer), ("computer", computer.id()));
    let Event::Connected { peer, .. } = next(&mut computer_events, |e| matches!(e, Event::Connected { .. })).await else {
        unreachable!()
    };
    assert_eq!(peer, phone.id());

    phone_link.enter();
    next(&mut computer_events, |e| *e == Event::Entered).await;
    phone_link.send_text("ciao è".into());
    assert_eq!(next(&mut computer_events, |e| matches!(e, Event::Text(_))).await, Event::Text("ciao è".into()));

    // A stylus arrives with all of its samples, in order.
    let samples: Vec<_> = (0..300u16)
        .map(|i| PenSample { x: i, y: 2 * i, pressure: 100 * i, tilt_x: -4500, tilt_y: 3000, rotation: 0 })
        .collect();
    phone_link.send_pen(PEN_DOWN, PEN_ERASER, 7, &samples[..1]);
    phone_link.send_pen(PEN_MOVE, PEN_ERASER, 7, &samples[1..]);
    phone_link.send_pen(PEN_AWAY, PEN_ERASER, 7, &[]);
    let (mut got, mut phases) = (Vec::new(), Vec::new());
    while phases.last() != Some(&PEN_AWAY) {
        let Event::Pen { phase, tool, display, samples } = next(&mut computer_events, |e| matches!(e, Event::Pen { .. })).await else {
            unreachable!()
        };
        assert_eq!((tool, display), (PEN_ERASER, 7));
        phases.push(phase);
        got.extend(samples);
    }
    assert_eq!(phases, [PEN_DOWN, PEN_MOVE, PEN_MOVE, PEN_AWAY]);
    assert_eq!(got, samples);

    // It shares its clipboard, but doesn't lock the computer or send it copied files.
    let downloads = std::env::temp_dir().join(format!("kvm-test-downloads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&downloads);
    kvm_core::set_download_dir(downloads.clone());
    let file = std::env::temp_dir().join(format!("kvm-test-sent-{}.txt", std::process::id()));
    std::fs::write(&file, b"hello").unwrap();
    phone_link.send_lock();
    phone_link.send_files(vec![file.clone()], true);
    phone_link.send_clipboard(b"clip".to_vec());
    assert_eq!(next(&mut computer_events, |e| matches!(e, Event::Clipboard(_))).await, Event::Clipboard(b"clip".to_vec()));
    // Whether it hears of the refusal depends on the size: a small file is all across by then.
    next(&mut phone_events, |e| matches!(e, Event::FileSendDone { .. })).await;
    let mut seen = Vec::new();
    while let Ok(event) = computer_events.try_recv() {
        seen.push(event);
    }
    assert!(!seen.iter().any(|e| matches!(e, Event::LockRequested | Event::FileReceived { .. })), "{seen:?}");
    assert!(!downloads.join(file.file_name().unwrap()).exists());

    // Files sent on purpose go both ways.
    for (from, to_events) in [(&phone_link, &mut computer_events), (&remotes, &mut phone_events)] {
        assert!(from.send_files(vec![file.clone()], false).is_some());
        let received = next(to_events, |e| matches!(e, Event::FileReceived { .. } | Event::FileReceiveFailed { .. })).await;
        let Event::FileReceived { path, clipboard: false, .. } = received else { panic!("{received:?}") };
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(path.parent(), Some(downloads.as_path()));
    }

    // Someone the computer doesn't trust is refused.
    let stranger = node("stranger").await;
    let (_stranger_link, mut stranger_events) = stranger.dial(computer.id());
    let refused = tokio::time::timeout(Duration::from_secs(5), next(&mut stranger_events, |e| matches!(e, Event::Connected { .. })));
    assert!(refused.await.is_err(), "an untrusted device connected");
}

/// Pairing another remote control replaces the listener: the old one, dropped after the new
/// one started, must not take the new one's route with it.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_second_remote_control_does_not_shut_out_both() {
    let computer = node("second-computer").await;
    let (tablet, phone) = (node("second-tablet").await, node("second-phone").await);

    let (first, _) = computer.accept_remotes(HashSet::from([tablet.id()]));
    let (_second, mut events) = computer.accept_remotes(HashSet::from([tablet.id(), phone.id()]));
    drop(first);

    for remote in [&tablet, &phone] {
        let (_link, _remote_events) = remote.dial(computer.id());
        let id = remote.id();
        next(&mut events, |e| matches!(e, Event::Connected { peer, .. } if *peer == id)).await;
    }
}
