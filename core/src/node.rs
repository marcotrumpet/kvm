//! Identity, endpoint setup, local discovery, pairing, and the self-healing links to the
//! paired peers.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::address_lookup::UserData;
use iroh::endpoint::{ConnectOptions, Connection, ConnectionError, presets};
use iroh::{Endpoint, EndpointId, SecretKey};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::protocol::{self, ALPN, PAIR_ALPN, PAIR_ALPN_V1, Pair};
use crate::session::{Event, Session};

const IDENTITY_FILE: &str = "identity.key";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// The longest wait between attempts to reach a peer that doesn't answer (asleep, off or
/// away): each attempt already lasts `CONNECT_TIMEOUT`, and trying without a pause kept
/// thousands of them a day going at a sleeping laptop.
const RETRY_UNREACHABLE_MAX: Duration = Duration::from_secs(30);
/// mDNS service name: only KVM machines discover each other.
const MDNS_SERVICE: &str = "kvm";
/// User data published with our addresses. In pairing mode it is this prefix plus the
/// machine name; otherwise just `HIDDEN_USER_DATA`, so nearby machines don't list us.
const USER_DATA_PREFIX: &str = "kvm1:";
const HIDDEN_USER_DATA: &str = "kvm1";
/// How long the other machine's user has to accept a pairing request.
const PAIR_DECISION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_PENDING_PAIRS: usize = 3;

/// Machine-level events, independent of the paired session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEvent {
    /// A KVM machine was seen (or updated) on the local network.
    Discovered { id: EndpointId, name: String },
    Expired { id: EndpointId },
    /// Someone asks to pair with this machine; answer with [`Node::respond_pairing`].
    /// `remote`: a remote control (phone, tablet), trusted next to the paired computer.
    PairRequest { id: EndpointId, name: String, code: String, remote: bool },
    /// While our [`Node::request_pairing`] waits: the code `id` shows with the request.
    PairCode { id: EndpointId, code: String },
    /// The answer to our [`Node::request_pairing`].
    PairResult { id: EndpointId, name: String, accepted: bool, error: Option<String> },
}

/// This machine on the network: a persistent identity plus an iroh endpoint that is
/// reachable on the LAN (mDNS) and over the internet (hole punching, relay fallback).
#[derive(Clone)]
pub struct Node {
    endpoint: Endpoint,
    name: String,
    inner: Arc<Inner>,
}

struct Inner {
    /// Where incoming session connections from each paired peer go (accepting side only).
    /// One entry per [`Node::link`]: a machine can be paired with several computers.
    session_conns: Mutex<HashMap<EndpointId, mpsc::UnboundedSender<Connection>>>,
    /// Where incoming session connections from trusted remote controls go.
    remote_conns: Mutex<Option<(HashSet<EndpointId>, mpsc::UnboundedSender<Connection>)>>,
    /// Pairing requests waiting for the local user's decision.
    pending_pairs: Mutex<HashMap<EndpointId, oneshot::Sender<bool>>>,
    events: mpsc::UnboundedSender<NodeEvent>,
    events_rx: Mutex<Option<mpsc::UnboundedReceiver<NodeEvent>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Pairing mode: listed by nearby machines and accepting pairing requests.
    discoverable: std::sync::atomic::AtomicBool,
    /// For each peer this machine dials: ends the wait before the next attempt (the peer
    /// showed up on this network, or the user wants it now).
    retries: Mutex<HashMap<EndpointId, Arc<Notify>>>,
}

impl Inner {
    fn retry(&self, peer: EndpointId) -> Arc<Notify> {
        self.retries.lock().unwrap().entry(peer).or_default().clone()
    }

    fn retry_all(&self) {
        for retry in self.retries.lock().unwrap().values() {
            retry.notify_one();
        }
    }
}

/// How a node finds the others.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    Full,
    NoMdns,
    RelayOnly,
}

/// The wait after a failed attempt, given the one before it.
fn next_backoff(backoff: Duration, max: Duration) -> Duration {
    (backoff * 2).min(max)
}

impl Node {
    pub async fn bind(state_dir: &Path, name: impl Into<String>) -> Result<Node> {
        Node::bind_paths(state_dir, name.into(), Reach::Full).await
    }

    /// As [`Node::bind`], but everything goes through a relay server: to try what a device
    /// that can't reach the other one directly gets.
    pub async fn bind_relay_only(state_dir: &Path, name: impl Into<String>) -> Result<Node> {
        Node::bind_paths(state_dir, name.into(), Reach::RelayOnly).await
    }

    /// As [`Node::bind`], but without mDNS, as on iOS: it starts through a relay and finds the
    /// direct path from there.
    pub async fn bind_without_mdns(state_dir: &Path, name: impl Into<String>) -> Result<Node> {
        Node::bind_paths(state_dir, name.into(), Reach::NoMdns).await
    }

    async fn bind_paths(state_dir: &Path, name: String, reach: Reach) -> Result<Node> {
        let secret_key = load_or_create_identity(state_dir)?;
        // Behind a web proxy (offices), relay traffic goes through it: iroh's relays use
        // HTTPS on port 443, which networks that block UDP usually still allow. The apps
        // set HTTPS_PROXY from the system's settings when the environment has none.
        let mut builder = Endpoint::builder(presets::N0);
        if reach == Reach::RelayOnly {
            builder = builder.clear_ip_transports();
        }
        let endpoint = builder
            .proxy_from_env()
            .secret_key(secret_key)
            .alpns(vec![ALPN.to_vec(), PAIR_ALPN.to_vec()])
            .user_data_for_address_lookup(user_data(None))
            .bind()
            .await
            .context("binding endpoint")?;
        // iOS only allows multicast with an entitlement Apple grants on request, so there
        // the remote control finds its computers by id (n0 DNS) instead of mDNS.
        let mdns = if cfg!(target_os = "ios") || reach != Reach::Full {
            None
        } else {
            let mdns = MdnsAddressLookup::builder()
                .service_name(MDNS_SERVICE)
                .build(endpoint.id())
                .context("starting mDNS")?;
            endpoint.address_lookup().context("address lookup unavailable")?.add(mdns.clone());
            Some(mdns)
        };

        let (events, events_rx) = mpsc::unbounded_channel();
        let node = Node {
            endpoint,
            name,
            inner: Arc::new(Inner {
                session_conns: Mutex::default(),
                remote_conns: Mutex::new(None),
                pending_pairs: Mutex::default(),
                events,
                events_rx: Mutex::new(Some(events_rx)),
                tasks: Mutex::default(),
                discoverable: std::sync::atomic::AtomicBool::new(false),
                retries: Mutex::default(),
            }),
        };
        let mut tasks = vec![tokio::spawn(accept_loop(node.clone()))];
        if let Some(mdns) = mdns {
            tasks.push(tokio::spawn(discovery_loop(node.clone(), mdns)));
        }
        *node.inner.tasks.lock().unwrap() = tasks;
        Ok(node)
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Pairing mode on or off (off by default). While on, nearby machines list this one by
    /// name and pairing requests reach the user; while off, requests are declined.
    pub fn set_discoverable(&self, on: bool) {
        use std::sync::atomic::Ordering;
        if self.inner.discoverable.swap(on, Ordering::AcqRel) != on {
            info!("pairing mode {}", if on { "on" } else { "off" });
            self.endpoint
                .set_user_data_for_address_lookup(Some(user_data(on.then_some(self.name.as_str()))));
        }
    }

    /// Machine-level events (discovery, pairing). Can be taken once.
    pub fn events(&self) -> Option<mpsc::UnboundedReceiver<NodeEvent>> {
        self.inner.events_rx.lock().unwrap().take()
    }

    /// Keeps a session with `peer` alive for as long as the returned [`Link`] exists. Links
    /// to different peers run side by side; a second link to the same peer replaces the
    /// first one's accept route.
    ///
    /// Exactly one side dials: the one with the smaller id. The other accepts, and a new
    /// incoming connection from the peer replaces the current one, so a restarted peer
    /// reconnects immediately instead of waiting for the old session to time out.
    pub fn link(&self, peer: EndpointId) -> (Link, mpsc::UnboundedReceiver<Event>) {
        if self.id().as_bytes() < peer.as_bytes() {
            return self.dial(peer);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.session_conns.lock().unwrap().insert(peer, tx.clone());
        self.start_link(Target::Accept(rx), Route::Peer(peer, tx))
    }

    /// Like [`Node::link`], but this side always dials: for a remote control, whose
    /// computers accept it through [`Node::accept_remotes`].
    pub fn dial(&self, peer: EndpointId) -> (Link, mpsc::UnboundedReceiver<Event>) {
        self.start_link(Target::Dial(peer), Route::None)
    }

    /// Accepts sessions from any of the trusted remote controls, alongside the link to the
    /// paired peer. One at a time: a new connection replaces the current session.
    pub fn accept_remotes(&self, allowed: HashSet<EndpointId>) -> (Link, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.inner.remote_conns.lock().unwrap() = Some((allowed, tx.clone()));
        self.start_link(Target::Accept(rx), Route::Remotes(tx))
    }

    fn start_link(&self, target: Target, route: Route) -> (Link, mpsc::UnboundedReceiver<Event>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let current = Arc::new(Mutex::new(None));
        let remote = matches!(route, Route::Remotes(_));
        let task = tokio::spawn(maintain(self.clone(), target, remote, current.clone(), events_tx));
        (Link { current, task, route, node: self.inner.clone() }, events_rx)
    }

    /// Asks `peer` to pair. The outcome arrives as [`NodeEvent::PairResult`]. `remote`: as
    /// a remote control (see [`NodeEvent::PairRequest`]).
    pub fn request_pairing(&self, peer: EndpointId, remote: bool) {
        let node = self.clone();
        tokio::spawn(async move {
            let result = node.pair_with(peer, remote).await;
            let event = match result {
                Ok((accepted, name)) => NodeEvent::PairResult { id: peer, name, accepted, error: None },
                Err(err) => NodeEvent::PairResult {
                    id: peer,
                    name: String::new(),
                    accepted: false,
                    error: Some(format!("{err:#}")),
                },
            };
            let _ = node.inner.events.send(event);
        });
    }

    /// Answers a [`NodeEvent::PairRequest`]. Returns false if it is no longer pending.
    pub fn respond_pairing(&self, peer: EndpointId, accept: bool) -> bool {
        let pending = self.inner.pending_pairs.lock().unwrap().remove(&peer);
        pending.is_some_and(|tx| tx.send(accept).is_ok())
    }

    pub async fn close(&self) {
        for task in self.inner.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        self.endpoint.close().await;
    }

    async fn pair_with(&self, peer: EndpointId, remote: bool) -> Result<(bool, String)> {
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let options = ConnectOptions::new().with_additional_alpns(vec![PAIR_ALPN_V1.to_vec()]);
            anyhow::Ok(self.endpoint.connect_with_opts(peer, PAIR_ALPN, options).await?.await?)
        })
        .await
        .context("connecting timed out")?
        .context("connecting")?;
        if conn.alpn() == PAIR_ALPN_V1 {
            conn.close(0u32.into(), b"done");
            bail!("the other machine has an older KVM: update it, then pair again");
        }
        let (mut send, mut recv) = conn.open_bi().await.context("opening pairing stream")?;
        let request = Pair::Request { name: self.name.clone(), remote };
        send.write_all(&protocol::encode_msg(&request))
            .await
            .context("sending pairing request")?;
        let mut reply = tokio::time::timeout(CONNECT_TIMEOUT, protocol::read_msg(&mut recv))
            .await
            .context("no answer in time")?
            .context("reading answer")?;
        if let Pair::Challenge { nonce } = reply {
            let code = protocol::pairing_code(self.id().as_bytes(), peer.as_bytes(), &nonce);
            let _ = self.inner.events.send(NodeEvent::PairCode { id: peer, code });
            reply = tokio::time::timeout(PAIR_DECISION_TIMEOUT + Duration::from_secs(10), protocol::read_msg(&mut recv))
                .await
                .context("no answer in time")?
                .context("reading answer")?;
        }
        conn.close(0u32.into(), b"done");
        match reply {
            Pair::Reply { accepted, name } => Ok((accepted, protocol::clean_name(&name))),
            other => bail!("unexpected pairing message {other:?}"),
        }
    }

    /// Hands an incoming session connection to the link, if it is from the paired peer or
    /// a trusted remote control.
    fn route_session(&self, conn: Connection) {
        let remote = conn.remote_id();
        let peer_route = self.inner.session_conns.lock().unwrap().get(&remote).cloned();
        let routed = match peer_route {
            Some(tx) => tx.send(conn.clone()).is_ok(),
            None => match self.inner.remote_conns.lock().unwrap().as_ref() {
                Some((allowed, tx)) if allowed.contains(&remote) => tx.send(conn.clone()).is_ok(),
                _ => false,
            },
        };
        if !routed {
            warn!("refusing session from unpaired {}", remote.fmt_short());
            conn.close(2u32.into(), b"not paired");
        }
    }

    async fn handle_pair_request(&self, conn: Connection) {
        let peer = conn.remote_id();
        if let Err(err) = self.answer_pair_request(&conn).await {
            warn!("pairing request from {}: {err:#}", peer.fmt_short());
        }
        self.inner.pending_pairs.lock().unwrap().remove(&peer);
        conn.close(0u32.into(), b"done");
    }

    async fn answer_pair_request(&self, conn: &Connection) -> Result<()> {
        let peer = conn.remote_id();
        let (mut send, mut recv) = tokio::time::timeout(CONNECT_TIMEOUT, conn.accept_bi())
            .await
            .context("no request")??;
        let (name, remote) = match tokio::time::timeout(CONNECT_TIMEOUT, protocol::read_msg(&mut recv))
            .await
            .context("no request")??
        {
            Pair::Request { name, remote } => (protocol::clean_name(&name), remote),
            _ => bail!("expected a pairing request"),
        };
        if !self.inner.discoverable.load(std::sync::atomic::Ordering::Acquire) {
            // Not in pairing mode: decline without bothering the user.
            send.write_all(&protocol::encode_msg(&Pair::Reply { accepted: false, name: self.name.clone() }))
                .await
                .ok();
            send.finish().ok();
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
            info!("declined pairing request from {} (not in pairing mode)", peer.fmt_short());
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending_pairs.lock().unwrap();
            if pending.contains_key(&peer) || pending.len() >= MAX_PENDING_PAIRS {
                bail!("too many pending requests");
            }
            pending.insert(peer, tx);
        }
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|err| anyhow::anyhow!("no randomness: {err}"))?;
        send.write_all(&protocol::encode_msg(&Pair::Challenge { nonce }))
            .await
            .context("sending challenge")?;
        let code = protocol::pairing_code(self.id().as_bytes(), peer.as_bytes(), &nonce);
        let _ = self.inner.events.send(NodeEvent::PairRequest { id: peer, name, code, remote });

        let accepted = tokio::select! {
            decision = tokio::time::timeout(PAIR_DECISION_TIMEOUT, rx) => {
                matches!(decision, Ok(Ok(true)))
            }
            _ = conn.closed() => bail!("requester went away"),
        };
        send.write_all(&protocol::encode_msg(&Pair::Reply { accepted, name: self.name.clone() }))
            .await
            .context("sending answer")?;
        send.finish().ok();
        // Give the answer time to arrive before closing.
        let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
        info!("pairing with {} {}", peer.fmt_short(), if accepted { "accepted" } else { "declined" });
        Ok(())
    }
}

/// With a name: discoverable. Without: present (so the paired peer finds our addresses)
/// but not listed by anyone.
fn user_data(name: Option<&str>) -> UserData {
    let hidden = || UserData::try_from(HIDDEN_USER_DATA.to_string()).unwrap();
    let Some(name) = name else { return hidden() };
    let mut s = format!("{USER_DATA_PREFIX}{name}");
    while s.len() > UserData::MAX_LENGTH {
        s.pop();
    }
    UserData::try_from(s).unwrap_or_else(|_| hidden())
}

async fn accept_loop(node: Node) {
    while let Some(incoming) = node.endpoint.accept().await {
        let node = node.clone();
        tokio::spawn(async move {
            let from = incoming.remote_addr();
            let mut accepting = match incoming.accept() {
                Ok(accepting) => accepting,
                // A stray packet, not a connection: mostly a relay server answering a latency
                // probe after iroh stopped waiting for it, every half a minute or so.
                Err(err @ ConnectionError::TransportError(_)) => {
                    return tracing::debug!("stray packet from {from:?}: {err:#}");
                }
                Err(err) => return warn!("incoming connection from {from:?} failed: {err:#}"),
            };
            let alpn = match accepting.alpn().await {
                Ok(alpn) => alpn,
                Err(err) => return warn!("incoming connection from {from:?} failed: {err:#}"),
            };
            let conn = match accepting.await {
                Ok(conn) => conn,
                Err(err) => return warn!("incoming connection from {from:?} failed: {err:#}"),
            };
            if alpn == ALPN {
                node.route_session(conn);
            } else if alpn == PAIR_ALPN {
                node.handle_pair_request(conn).await;
            }
        });
    }
}

/// Lists nearby machines that are in pairing mode; a machine leaving pairing mode (or the
/// network) is reported as expired.
async fn discovery_loop(node: Node, mdns: MdnsAddressLookup) {
    let mut listed = std::collections::HashSet::new();
    let mut events = mdns.subscribe().await;
    while let Some(event) = events.next().await {
        let event = match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                let id = endpoint_info.endpoint_id;
                if id == node.id() {
                    continue;
                }
                // A peer we dial is on this network (again): don't wait to try it.
                if let Some(retry) = node.inner.retries.lock().unwrap().get(&id) {
                    retry.notify_one();
                }
                let name = endpoint_info
                    .data
                    .user_data()
                    .and_then(|d| d.as_ref().strip_prefix(USER_DATA_PREFIX).map(protocol::clean_name));
                match name {
                    Some(name) => {
                        listed.insert(id);
                        NodeEvent::Discovered { id, name }
                    }
                    None if listed.remove(&id) => NodeEvent::Expired { id },
                    None => continue,
                }
            }
            DiscoveryEvent::Expired { endpoint_id } => {
                if !listed.remove(&endpoint_id) {
                    continue;
                }
                NodeEvent::Expired { id: endpoint_id }
            }
            _ => continue,
        };
        let _ = node.inner.events.send(event);
    }
}

/// How a link gets its connections.
enum Target {
    Dial(EndpointId),
    Accept(mpsc::UnboundedReceiver<Connection>),
}

/// Which accept route a link owns, cleared when it is dropped.
enum Route {
    None,
    /// With the sender it registered, to tell it from a newer link's.
    Peer(EndpointId, mpsc::UnboundedSender<Connection>),
    Remotes(mpsc::UnboundedSender<Connection>),
}

/// `remote`: the sessions are with remote controls, which only control this machine.
async fn maintain(
    node: Node,
    mut target: Target,
    remote: bool,
    current: Arc<Mutex<Option<Session>>>,
    events: mpsc::UnboundedSender<Event>,
) {
    let dialer = matches!(target, Target::Dial(_));
    let retry = match &target {
        Target::Dial(peer) => Some(node.inner.retry(*peer)),
        Target::Accept(_) => None,
    };
    let mut backoff = RETRY_MIN;
    // Waits before the next attempt at a peer that didn't answer; false if it was cut short.
    let wait = |backoff: Duration| {
        let retry = retry.clone();
        async move {
            match retry {
                Some(retry) => tokio::select! {
                    _ = tokio::time::sleep(backoff) => true,
                    _ = retry.notified() => false,
                },
                None => {
                    tokio::time::sleep(backoff).await;
                    true
                }
            }
        }
    };
    loop {
        let conn = match &mut target {
            Target::Dial(peer) => {
                let peer = *peer;
                let result = tokio::time::timeout(CONNECT_TIMEOUT, node.endpoint.connect(peer, ALPN)).await;
                match result {
                    Ok(Ok(conn)) => conn,
                    failed => {
                        // Said once per stretch out of reach, not at every attempt.
                        if backoff == RETRY_MIN {
                            match failed {
                                Ok(Err(err)) => warn!("connecting to {}: {err:#}", peer.fmt_short()),
                                _ => warn!("connecting to {} timed out", peer.fmt_short()),
                            }
                        }
                        tracing::debug!("trying {} again in {backoff:?}", peer.fmt_short());
                        backoff = if wait(backoff).await {
                            next_backoff(backoff, RETRY_UNREACHABLE_MAX)
                        } else {
                            RETRY_MIN * 2
                        };
                        continue;
                    }
                }
            }
            Target::Accept(rx) => match rx.recv().await {
                Some(conn) => conn,
                None => return,
            },
        };

        // Replace any previous session only after it has emitted its final events.
        let previous = current.lock().unwrap().take();
        if let Some(previous) = previous {
            previous.shutdown("replaced by new connection").await;
        }

        let publish = |session: &Session| {
            info!("session with {} established", session.peer().fmt_short());
            *current.lock().unwrap() = Some(session.clone());
            session.announce();
        };
        let session = match Session::establish(conn, dialer, remote, &node.name, events.clone(), publish).await {
            Ok(session) => session,
            Err(err) => {
                warn!("handshake failed: {err:#}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(RETRY_MAX);
                continue;
            }
        };
        backoff = RETRY_MIN;

        if dialer {
            session.finished().await;
            current.lock().unwrap().take();
            tokio::time::sleep(RETRY_MIN).await;
        }
        // The accepting side goes straight back to waiting; a dead session is cleaned up
        // by its own heartbeat, a live one is replaced by the next incoming connection.
    }
}

/// Handle to the self-healing session with the paired peer. Input methods are dropped
/// silently while disconnected.
pub struct Link {
    current: Arc<Mutex<Option<Session>>>,
    task: JoinHandle<()>,
    route: Route,
    node: Arc<Inner>,
}

impl Link {
    pub fn session(&self) -> Option<Session> {
        self.current.lock().unwrap().clone()
    }

    fn with(&self, f: impl FnOnce(&Session)) {
        if let Some(s) = self.current.lock().unwrap().as_ref() {
            f(s);
        }
    }

    /// Tries a peer that didn't answer again now, rather than after the wait between
    /// attempts: the user wants it (switching to it, opening its app).
    pub fn retry_now(&self) {
        self.node.retry_all();
    }

    pub fn is_connected(&self) -> bool {
        // The accepting side keeps a session that ended until the next one replaces it.
        self.current.lock().unwrap().as_ref().is_some_and(Session::is_open)
    }

    pub fn is_controlling(&self) -> bool {
        self.current.lock().unwrap().as_ref().is_some_and(Session::is_controlling)
    }

    pub fn enter(&self) {
        self.with(Session::enter)
    }

    pub fn leave(&self) {
        self.with(Session::leave)
    }

    pub fn send_motion(&self, dx: i64, dy: i64, scroll_x: i64, scroll_y: i64) {
        self.with(|s| s.send_motion(dx, dy, scroll_x, scroll_y))
    }

    pub fn send_key(&self, code: u16, down: bool) {
        self.with(|s| s.send_key(code, down))
    }

    pub fn send_button(&self, button: u8, down: bool) {
        self.with(|s| s.send_button(button, down))
    }

    pub fn send_consumer(&self, usage: u16, down: bool) {
        self.with(|s| s.send_consumer(usage, down))
    }

    pub fn send_wheel(&self, dx: i16, dy: i16) {
        self.with(|s| s.send_wheel(dx, dy))
    }

    pub fn send_text(&self, text: String) {
        self.with(|s| s.send_text(text))
    }

    pub fn send_gesture(&self, kind: u8, phase: u8, value: i32) {
        self.with(|s| s.send_gesture(kind, phase, value))
    }

    /// See [`Session::send_pen`].
    pub fn send_pen(&self, phase: u8, tool: u8, display: u32, samples: &[crate::protocol::PenSample]) {
        self.with(|s| s.send_pen(phase, tool, display, samples))
    }

    pub fn request_video(&self, params: crate::video::VideoParams) {
        self.with(|s| s.request_video(params))
    }

    pub fn stop_video(&self) {
        self.with(Session::stop_video)
    }

    pub fn video_can_send(&self) -> bool {
        let session = self.current.lock().unwrap().clone();
        session.is_some_and(|s| s.video_can_send())
    }

    /// False if there is no session or the frame was refused; see [`Session::send_video_frame`].
    pub fn send_video_frame(&self, payload: Vec<u8>, keyframe: bool) -> bool {
        let session = self.current.lock().unwrap().clone();
        session.is_some_and(|s| s.send_video_frame(payload, keyframe))
    }

    pub fn pointer_abs(&self, x: u16, y: u16, display: u32) {
        self.with(|s| s.pointer_abs(x, y, display))
    }

    pub fn confine(&self, display: u32, edges: u8) {
        self.with(|s| s.confine(display, edges))
    }

    pub fn edge_exit(&self, edge: u8, along: u16, display: u32) {
        self.with(|s| s.edge_exit(edge, along, display))
    }

    pub fn send_display_list(&self, list: Vec<u8>) {
        self.with(|s| s.send_display_list(list))
    }

    pub fn send_clipboard(&self, payload: Vec<u8>) {
        self.with(|s| s.send_clipboard(payload))
    }

    /// None while disconnected.
    pub fn send_files(&self, paths: Vec<std::path::PathBuf>, clipboard: bool) -> Option<u64> {
        let session = self.current.lock().unwrap().clone();
        session.map(|s| s.send_files(paths, clipboard))
    }

    pub fn ping(&self) {
        self.with(Session::ping)
    }

    pub fn send_audio(&self, payload: Vec<u8>) {
        self.with(|s| s.send_audio(payload))
    }

    /// See [`Session::cursor_supported`].
    pub fn cursor_supported(&self) -> bool {
        self.session().is_some_and(|s| s.cursor_supported())
    }

    /// See [`Session::send_cursor`].
    pub fn send_cursor(&self, x: u16, y: u16, visible: bool, shape: u32) -> bool {
        self.session().is_some_and(|s| s.send_cursor(x, y, visible, shape))
    }

    /// See [`Session::send_cursor_image`].
    pub fn send_cursor_image(&self, image: crate::protocol::CursorImage) {
        self.with(|s| s.send_cursor_image(image))
    }

    /// See [`Session::text_focus_wanted`].
    pub fn text_focus_wanted(&self) -> bool {
        self.session().is_some_and(|s| s.text_focus_wanted())
    }

    /// See [`Session::send_text_focus`].
    pub fn send_text_focus(&self, editing: bool, secure: bool) {
        self.with(|s| s.send_text_focus(editing, secure))
    }

    pub fn send_microphone(&self, payload: Vec<u8>) {
        self.with(|s| s.send_microphone(payload))
    }

    pub fn send_lock(&self) {
        self.with(Session::send_lock)
    }

    pub fn send_wake_address(&self, mac: Vec<u8>) {
        self.with(|s| s.send_wake_address(mac))
    }

    /// False if the peer wasn't using this machine (or there is no session).
    pub fn take_back(&self) -> bool {
        let session = self.current.lock().unwrap().clone();
        session.is_some_and(|s| s.take_back())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
        // The session's own tasks keep its connection alive (and answering heartbeats), so
        // without this the peer went on as if still connected: sharing its screen, its
        // displays rearranged for the viewer, until this app quit.
        if let Some(session) = self.current.lock().unwrap().take() {
            session.close("link dropped");
        }
        match &self.route {
            Route::None => {}
            Route::Peer(peer, tx) => {
                // Only our own route: a newer link to the same peer may have replaced it.
                let mut conns = self.node.session_conns.lock().unwrap();
                if conns.get(peer).is_some_and(|current| current.same_channel(tx)) {
                    conns.remove(peer);
                }
            }
            Route::Remotes(tx) => {
                // The same here: pairing another remote control starts a new listener first.
                let mut conns = self.node.remote_conns.lock().unwrap();
                if conns.as_ref().is_some_and(|(_, current)| current.same_channel(tx)) {
                    *conns = None;
                }
            }
        }
    }
}

fn load_or_create_identity(state_dir: &Path) -> Result<SecretKey> {
    let path = state_dir.join(IDENTITY_FILE);
    if let Ok(bytes) = std::fs::read(&path) {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("{} is corrupt", path.display()))?;
        return Ok(SecretKey::from_bytes(&bytes));
    }
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let key = SecretKey::generate();
    write_private(&path, &key.to_bytes())?;
    Ok(key)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path).with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_its_limit() {
        let mut backoff = RETRY_MIN;
        let mut waited = Duration::ZERO;
        let mut attempts = 0;
        while backoff < RETRY_UNREACHABLE_MAX {
            waited += backoff;
            backoff = next_backoff(backoff, RETRY_UNREACHABLE_MAX);
            attempts += 1;
        }
        // Quick at first (a peer that restarts is back within seconds), then slow.
        assert_eq!(attempts, 7);
        assert!(waited < Duration::from_secs(32));
        assert_eq!(next_backoff(backoff, RETRY_UNREACHABLE_MAX), RETRY_UNREACHABLE_MAX);
    }
}
