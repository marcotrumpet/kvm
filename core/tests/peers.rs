//! One computer paired with two others at once: both links connect and each carries its
//! own input. Needs local discovery (mDNS) or the internet, so it is ignored by default:
//! `cargo test -p kvm-core --test peers -- --ignored`

use std::time::Duration;

use kvm_core::{Event, Node};
use tokio::sync::mpsc::UnboundedReceiver;

async fn node(name: &str) -> Node {
    let dir = std::env::temp_dir().join(format!("kvm-test-peers-{name}-{}", std::process::id()));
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

fn connected(e: &Event) -> bool {
    matches!(e, Event::Connected { .. })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn one_computer_links_to_two() {
    let a = node("a").await;
    let b = node("b").await;
    let c = node("c").await;

    // Whichever side dials, both of A's links must stay routable.
    let (a_to_b, mut a_b_events) = a.link(b.id());
    let (a_to_c, mut a_c_events) = a.link(c.id());
    let (_b_to_a, mut b_events) = b.link(a.id());
    let (c_to_a, mut c_events) = c.link(a.id());

    for events in [&mut a_b_events, &mut a_c_events, &mut b_events, &mut c_events] {
        next(events, connected).await;
    }

    // A controls B, then C; each sees only its own input.
    a_to_b.enter();
    next(&mut b_events, |e| *e == Event::Entered).await;
    a_to_b.send_text("to b".into());
    assert_eq!(next(&mut b_events, |e| matches!(e, Event::Text(_))).await, Event::Text("to b".into()));
    a_to_b.leave();

    a_to_c.enter();
    next(&mut c_events, |e| *e == Event::Entered).await;
    a_to_c.send_text("to c".into());
    assert_eq!(next(&mut c_events, |e| matches!(e, Event::Text(_))).await, Event::Text("to c".into()));
    while let Ok(event) = b_events.try_recv() {
        assert_ne!(event, Event::Text("to c".into()), "C's input reached B");
    }

    // Dropping A's link to C (forgetting C) leaves the one to B working.
    drop(a_to_c);
    drop(c_to_a);
    a_to_b.enter();
    a_to_b.send_text("still b".into());
    assert_eq!(next(&mut b_events, |e| matches!(e, Event::Text(_))).await, Event::Text("still b".into()));
    assert!(a_to_b.is_connected());
}

/// The side that accepted the connection knows too (which one that is depends on the ids).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn neither_side_stays_connected_to_one_that_left() {
    let (one, two) = (node("leaves").await, node("stays").await);
    let (dials, accepts) = if one.id().as_bytes() < two.id().as_bytes() { (one, two) } else { (two, one) };
    let (leaving, _events) = dials.link(accepts.id());
    let (staying, mut events) = accepts.link(dials.id());
    next(&mut events, |e| matches!(e, Event::Connected { .. })).await;
    assert!(staying.is_connected());
    drop(leaving);
    next(&mut events, |e| matches!(e, Event::Disconnected { .. })).await;
    assert!(!staying.is_connected());
}
