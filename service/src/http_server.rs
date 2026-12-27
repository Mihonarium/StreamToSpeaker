//! HTTP server.
//!
//! Responsibilities:
//!   1. The audio stream for UPnP speakers: an endless stream of the PC's
//!      16-bit 44.1 kHz stereo PCM at each `stream_profile` path (WAV at
//!      `/stream.raw` and three others, raw L16 at one), plus the `HEAD`
//!      probe renderers send first.
//!   2. `NOTIFY ...` — GENA event callbacks from the speaker we hold a
//!      subscription with.
//!   3. The optional web UI and JSON API (`/r/<key>/`, `/api/*`), with
//!      separate switches for phone and script access (see `web_access`).
//!
//! The PCM stream is fed by a single producer thread (audio path) that
//! broadcasts each packet to all current subscribers via a fan-out.
//!
//! The server is a small, deliberately strict HTTP/1.1 implementation:
//! every connection gets its own thread, request heads and bodies are
//! size-capped and read under deadlines, and the number of connections
//! (overall and per client address) is bounded. Nothing a client sends
//! can stall another client's request or the speaker's stream fetch,
//! and nothing a client sends can make the process allocate without
//! bound.

use anyhow::{Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use log::{debug, info, warn};
use serde::Serialize;
use std::io::{BufWriter, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::gena::{self, NotifyAdmission};
use crate::stream_gate::{canonical_ip, Peer, Refusal};
use crate::stream_profile::StreamProfile;
use crate::web_access::{redact_target, WebAccess, LINK_PREFIX};
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};

/// Callback invoked from the GENA NOTIFY route with the request path and
/// the raw XML body. Only called for NOTIFYs that match a live
/// subscription (SID and source address).
pub type GenaNotifyCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// A speaker the user could target. Exposed via `GET /api/speakers`.
#[derive(Clone, Debug)]
pub struct SpeakerInfo {
    /// Stable identifier (UDN if available, else IP).
    pub id: String,
    pub friendly_name: String,
    pub ip: String,
    /// `true` when this is the currently-active target.
    pub active: bool,
    /// Optional advisory shown as a row tooltip — e.g. that an AirPlay
    /// entry for a speaker that also has a non-AirPlay entry will have
    /// higher latency. `None` for most rows.
    pub note: Option<String>,
    /// `true` for a speaker the user added by address rather than one
    /// found by discovery.
    pub manual: bool,
    /// The user hid this speaker (only listed when hidden ones are asked
    /// for, or while it is the one playing).
    pub hidden: bool,
}

/// Callback that returns the current list of discovered speakers.
pub type SpeakerListCallback = Arc<dyn Fn() -> Vec<SpeakerInfo> + Send + Sync>;

/// Callback to switch the active speaker. Receives the speaker id.
/// Returns Err with a user-presentable message on failure.
pub type SpeakerSelectCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Callback to force a UPnP Stop+Play on the active speaker, which
/// makes Sonos discard its current prebuffer and pick a fresh
/// (minimal) prebuffer level — useful for trimming accumulated latency.
/// Returns Err with a user-presentable message on failure.
pub type ResyncCallback = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Callback to adjust latency by N milliseconds (positive = reduce
/// latency by dropping that much audio gradually; negative = increase
/// latency by duplicating frames). Returns the new pending-frames
/// counter so the caller can see how much remains to be applied.
/// `POST /api/latency/adjust`: what is still to apply, in frames, or why
/// the app didn't change the delay.
pub type LatencyAdjustCallback = Arc<dyn Fn(i32) -> Result<i64, Declined> + Send + Sync>;

/// What the phone page, and the API routes it uses, ask of the app.
pub trait Remote: Send + Sync {
    /// `GET /api/status`: where the sound plays and what the panel shows,
    /// in its words; `None` until the app has a view.
    fn status(&self) -> Option<crate::model::phone::Status>;
    /// `POST /api/select`: switch to `id`, a speaker's or This PC's.
    fn select(&self, id: &str, from_phone: bool) -> Result<(), Declined>;
    /// `POST /api/volume`: `place` is the place the asker saw (an id the
    /// status gave); a request about a place that isn't the place any
    /// more changes nothing.
    fn volume(&self, place: Option<&str>, level: Option<u8>, muted: Option<bool>) -> Result<(), Declined>;
    /// `POST /api/delay`: change the delay of `speaker`, or of the place's
    /// speaker when `None`.
    fn delay(&self, speaker: Option<&str>, _connection: Option<&str>, ask: DelayAsk) -> Result<(), Declined>;
    /// `POST /api/act` (or `/phone/act`, `phone`): do what the act named
    /// `act` does, while the status offers it, as asked from a script or
    /// from the phone page.
    fn act(&self, act: &str, phone: bool) -> Result<(), Declined>;
    /// Whether this run of the app has its window: the phone page sends a
    /// person to the window only where there is one.
    fn has_window(&self) -> bool {
        true
    }
}

/// Why the app didn't do what a request asked, in its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Declined {
    /// The app refuses it in its current state: `409`.
    Refused(String),
    /// It was tried and didn't happen, or the app couldn't be asked: `500`.
    Failed(String),
}

impl Declined {
    pub fn into_text(self) -> String {
        match self {
            Declined::Refused(text) | Declined::Failed(text) => text,
        }
    }

    fn reply(&self) -> Reply {
        match self {
            Declined::Refused(text) => Reply::error(409, text),
            Declined::Failed(text) => Reply::error(500, text),
        }
    }
}

/// What `POST /api/delay` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayAsk {
    /// Remove or add this much.
    Step(crate::model::DelayStep),
    /// The delay itself, in ms.
    To(u32),
    /// The delay shown in the phone editor, including a listening check.
    Heard(u32),
    /// The speaker's own delay again.
    Default,
}

/// Decide access for a peer and the connection in its stream address.
/// The last argument is true for a new GET. HEAD and checks on an open
/// reader must not announce that a device started playing.
pub type StreamClientAllowedCallback =
    Arc<dyn Fn(Peer, Option<u64>, bool) -> Result<(), Refusal> + Send + Sync>;

/// Callback answering whether a client IP is the active speaker's (see
/// [`HttpServerConfig::speaker_peer`]).
pub type SpeakerPeerCallback = Arc<dyn Fn(Peer) -> bool + Send + Sync>;

/// One PCM packet to broadcast to subscribers. Pre-encoded as bytes so the
/// audio thread does the conversion once.
#[derive(Clone)]
pub struct PcmFrame(pub Arc<Vec<u8>>);

/// Hub used by the audio thread to push PCM and by HTTP workers to pull.
pub struct StreamHub {
    levels: Mutex<std::collections::HashMap<IpAddr, std::sync::Weak<crate::volume_sync::ReceiverAudio>>>,
    subscribers: Mutex<Vec<HubSubscriber>>,
    next_subscriber: std::sync::atomic::AtomicU64,
    /// Frames a subscriber's full queue had no room for (dropped for that
    /// subscriber only), since launch.
    dropped: std::sync::atomic::AtomicU64,
    /// The latest stream fetches (GETs of a stream path), oldest first, so
    /// the app can tell whether a speaker it gave the stream to fetched it.
    fetches: Mutex<std::collections::VecDeque<StreamFetch>>,
    fetched: Condvar,
    pub(crate) chime: Mutex<Option<ChimeAttempt>>,
}

/// The URI belongs to one attempt. A renderer may GET it before Play
/// returns, and a grouped room may send its coordinator to fetch it.
pub(crate) struct ChimeAttempt {
    pub samples: Arc<crate::volume_sync::ReceiverAudio>,
    pub gen: u64,
    pub speaker: crate::model::SpeakerId,
    pub evidence: ChimeEvidence,
    pub fetched: bool,
    /// What the speaker gave when it was asked once the chime played, where
    /// it can be asked: its own level, and whether it is muted. For an
    /// AirPlay speaker, the level its session started it at.
    pub level: Option<u8>,
    pub muted: Option<bool>,
}

#[derive(Clone, Copy)]
pub(crate) enum ChimeEvidence {
    Unknown,
    Play { accepted: Instant, ip: IpAddr },
    AirPlay { reached: Option<crate::airplay::Reached>, ip: IpAddr, realtime_choice: bool, way: crate::airplay::record::AirPlayWay },
}

impl StreamHub {
    pub(crate) fn speaker_levels(&self, peers: &[IpAddr], samples: &Arc<crate::volume_sync::ReceiverAudio>) {
        let mut levels = self.levels.lock().unwrap();
        levels.retain(|_, s| s.strong_count() > 0);
        for peer in peers { levels.insert(*peer, Arc::downgrade(samples)); }
    }

    pub(crate) fn chime_evidence(&self, gen: u64, evidence: ChimeEvidence) {
        if let Some(a) = self.chime.lock().unwrap().as_mut().filter(|a| a.gen == gen) {
            a.evidence = evidence;
        }
    }

    fn chime_request(&self, method: &str, query: &str) {
        if method != "GET" { return; }
        let gen = query.strip_prefix("play=").and_then(|id| id.parse::<u64>().ok());
        if let Some(a) = self.chime.lock().unwrap().as_mut().filter(|a| Some(a.gen) == gen) {
            a.fetched = true;
        }
    }
}

/// Stream fetches remembered (see [`StreamHub::wait_for_fetch`]).
const REMEMBERED_FETCHES: usize = 64;

/// One GET of a stream path.
#[derive(Clone, Debug)]
pub struct StreamFetch {
    pub peer: IpAddr,
    pub profile: StreamProfile,
    pub at: Instant,
}

struct HubSubscriber {
    id: u64,
    tx: Sender<PcmFrame>,
    /// Peer IP for HTTP stream clients; `None` for internal
    /// consumers (the AirPlay senders), which privacy mode never prunes.
    peer: Option<Peer>,
    /// A fetch of the stream: what it has queued, and its queue's other
    /// end, from which the stream takes the oldest audio when the queue
    /// is full. `None` for the in-process consumers.
    fetch: Option<(Arc<FetchQueue>, Receiver<PcmFrame>)>,
}

/// How much audio a speaker's fetch can have queued before the stream
/// drops packets for it: three seconds, so that delay added to the
/// speaker (up to a second) never fills it, whatever size the packets
/// from Windows come in.
pub const SPEAKER_QUEUE_FRAMES: usize = 3 * WIRE_SAMPLE_RATE as usize;

/// Packets a speaker's fetch can have queued, whatever their size.
const SPEAKER_QUEUE_PACKETS: usize = 8192;

/// Packets anyone else can have queued.
const QUEUE_PACKETS: usize = 128;

/// What a fetch of the stream has queued, and what the stream dropped for
/// it. A full queue gives up its oldest audio: a reader that stalled gets
/// the newest run it can play, and nothing is skipped after it.
pub struct FetchQueue {
    queued_frames: std::sync::atomic::AtomicUsize,
    dropped_frames: std::sync::atomic::AtomicU64,
    /// The most audio it holds, in frames, when it is the fetch of the
    /// speaker that plays; any other fetch holds [`QUEUE_PACKETS`].
    speaker_frames: Option<usize>,
}

impl FetchQueue {
    fn new(speaker: bool) -> Arc<Self> {
        Arc::new(Self {
            queued_frames: Default::default(),
            dropped_frames: Default::default(),
            speaker_frames: speaker.then_some(SPEAKER_QUEUE_FRAMES),
        })
    }

    /// The fetch took a packet of `frames` off its queue.
    fn taken(&self, frames: usize) {
        self.queued_frames.fetch_sub(frames, std::sync::atomic::Ordering::AcqRel);
    }

    /// Frames dropped for this fetch so far.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl StreamHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            subscribers: Mutex::new(Vec::new()),
            levels: Default::default(),
            next_subscriber: Default::default(),
            dropped: std::sync::atomic::AtomicU64::new(0),
            fetches: Mutex::new(std::collections::VecDeque::new()),
            fetched: Condvar::new(),
            chime: Mutex::default(),
        })
    }

    /// Subscribe an internal (in-process) consumer.
    pub fn subscribe(&self) -> Receiver<PcmFrame> {
        self.register(None, None).0
    }

    /// Subscribe an HTTP stream client, remembering its peer IP so
    /// [`StreamHub::disconnect_clients`] can cut it off later.
    pub fn subscribe_from(&self, peer: std::net::IpAddr) -> Receiver<PcmFrame> {
        self.register(Some(peer.into()), None).0
    }

    fn register(&self, peer: Option<Peer>, fetch: Option<Arc<FetchQueue>>) -> (Receiver<PcmFrame>, u64) {
        let of_speaker = fetch.as_ref().is_some_and(|q| q.speaker_frames.is_some());
        let (tx, rx) = bounded(if of_speaker { SPEAKER_QUEUE_PACKETS } else { QUEUE_PACKETS });
        let id = self.next_subscriber.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let fetch = fetch.map(|q| (q, rx.clone()));
        self.subscribers.lock().unwrap().push(HubSubscriber { id, tx, peer, fetch });
        (rx, id)
    }

    fn end_fetch(&self, id: u64) {
        self.subscribers.lock().unwrap().retain(|s| s.id != id);
    }

    pub fn subscribe_speaker(&self, peer: impl Into<Peer>) -> (Receiver<PcmFrame>, Arc<FetchQueue>) {
        let queue = FetchQueue::new(true);
        (self.register(Some(peer.into()), Some(queue.clone())).0, queue)
    }

    /// Publish a PCM frame to all subscribers, dropping any whose channel
    /// is closed. A fetch whose queue is full loses its oldest audio; an
    /// in-process consumer whose queue is full doesn't get this frame.
    /// Returns how many subscribers took the frame: with none, it went to
    /// nobody.
    pub fn publish(&self, frame: PcmFrame) -> usize {
        use std::sync::atomic::Ordering;
        let frames = frame.0.len() / 4;
        let mut taken = 0;
        let mut subs = self.subscribers.lock().unwrap();
        subs.retain(|sub| {
            // The oldest packet of a fetch's queue goes, and is counted.
            let drop_oldest = |q: &FetchQueue, queue: &Receiver<PcmFrame>| {
                let old = queue.try_recv().ok()?;
                let gone = old.0.len() / 4;
                q.dropped_frames.fetch_add(gone as u64, Ordering::AcqRel);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Some(q.queued_frames.fetch_sub(gone, Ordering::AcqRel) - gone)
            };
            if let Some((q, queue)) = &sub.fetch {
                // Nobody reads this queue any more: the stream holds its
                // other end, so the channel does not say so by itself.
                if Arc::strong_count(q) == 1 {
                    return false;
                }
                let mut queued = q.queued_frames.fetch_add(frames, Ordering::AcqRel) + frames;
                while q.speaker_frames.is_some_and(|most| queued > most) {
                    let Some(left) = drop_oldest(q, queue) else { break };
                    queued = left;
                }
            }
            let undo = || {
                if let Some((q, _)) = &sub.fetch {
                    q.queued_frames.fetch_sub(frames, Ordering::AcqRel);
                }
            };
            let sent = match sub.tx.try_send(frame.clone()) {
                // As many packets as the queue takes, whatever their size.
                Err(crossbeam_channel::TrySendError::Full(frame)) => match &sub.fetch {
                    Some((q, queue)) if drop_oldest(q, queue).is_some() => sub.tx.try_send(frame),
                    _ => Err(crossbeam_channel::TrySendError::Full(frame)),
                },
                sent => sent,
            };
            match sent {
                Ok(()) => {
                    taken += 1;
                    true
                }
                Err(crossbeam_channel::TrySendError::Full(_)) => {
                    // Drop the frame for this slow subscriber; they'll
                    // catch up.  We keep them subscribed.
                    undo();
                    if let Some((q, _)) = &sub.fetch {
                        q.dropped_frames.fetch_add(frames as u64, Ordering::AcqRel);
                    }
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    undo();
                    false
                }
            }
        });
        taken
    }

    /// Disconnect the HTTP stream clients whose peer IP matches `pred`.
    /// Dropping a subscriber's Sender makes its `StreamReader` return
    /// EOF, which closes the connection. Used when the stream gate stops
    /// admitting someone (streaming disabled, privacy turned on, speaker
    /// switched), so a listener connected *before* that doesn't keep
    /// receiving audio. Returns how many were cut.
    pub fn disconnect_clients(&self, pred: impl Fn(Peer) -> bool) -> usize {
        let mut subs = self.subscribers.lock().unwrap();
        let before = subs.len();
        subs.retain(|sub| !sub.peer.map(&pred).unwrap_or(false));
        before - subs.len()
    }

    /// Frames dropped for slow subscribers since launch.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Current subscriber count.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.lock().unwrap().len()
    }

    /// The addresses of current HTTP subscribers, including their IPv6 interfaces.
    pub fn listeners(&self) -> Vec<Peer> {
        self.subscribers.lock().unwrap().iter().filter_map(|s| s.peer).collect()
    }

    /// Whether any of the given addresses has a current subscriber.
    pub fn has_listener_from(&self, peers: &[IpAddr]) -> bool {
        let peers: Vec<IpAddr> = peers.iter().copied().map(canonical_ip).collect();
        self.subscribers
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.peer.is_some_and(|p| p.scope == 0 && peers.contains(&p.ip)))
    }

    /// Note that `peer` started fetching `profile`'s stream.
    fn note_fetch(&self, peer: IpAddr, profile: StreamProfile) {
        let mut f = self.fetches.lock().unwrap();
        f.push_back(StreamFetch { peer: canonical_ip(peer), profile, at: Instant::now() });
        while f.len() > REMEMBERED_FETCHES {
            f.pop_front();
        }
        drop(f);
        self.fetched.notify_all();
    }

    /// The first fetch of `profile`'s stream from one of `peers` at or
    /// after `since`, waiting up to `timeout` for one.
    pub fn wait_for_fetch(
        &self,
        peers: &[IpAddr],
        profile: StreamProfile,
        since: Instant,
        timeout: Duration,
    ) -> Option<StreamFetch> {
        let peers: Vec<IpAddr> = peers.iter().copied().map(canonical_ip).collect();
        let deadline = Instant::now() + timeout;
        let mut f = self.fetches.lock().unwrap();
        loop {
            if let Some(hit) = f.iter().find(|x| x.at >= since && x.profile == profile && peers.contains(&x.peer)) {
                return Some(hit.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            f = self.fetched.wait_timeout(f, deadline - now).unwrap().0;
        }
    }
}

/// The stream server's port when none is asked for (`--port`).
pub const DEFAULT_PORT: u16 = 5901;

/// Where the stream server listens when no port is asked for and
/// [`DEFAULT_PORT`] can't be had (another program uses it, or Windows keeps
/// it for something else): the first of these it can bind, else one the
/// system picks. The same ports in the same order at every start, so the
/// phone's link stays the same while the default port stays taken.
const FALLBACK_PORTS: std::ops::RangeInclusive<u16> = 5902..=5910;

/// The ports a copy of the app started without `--port` listens on, in
/// the order it tries them (before one the system picks).
pub fn default_ports() -> impl Iterator<Item = u16> {
    std::iter::once(DEFAULT_PORT).chain(FALLBACK_PORTS)
}

/// Why the stream server didn't listen on the port it wanted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortRefused {
    /// Another program uses it: that program, when Windows can tell.
    InUse(Option<String>),
    /// Windows keeps it for other uses.
    Kept,
}

/// The stream server can't have the port it has to listen on (the one
/// `--port` asks for, or the last one left to try): another program uses
/// it, or Windows keeps it. It reads as the sentence the app says it with,
/// then the system's own words; the watcher's window, which says that the
/// app couldn't start, finds it in the error's chain and shows
/// [`PortUnavailable::sentence`].
#[derive(Debug)]
pub struct PortUnavailable {
    pub port: u16,
    pub why: PortRefused,
    sentence: String,
    details: String,
}

impl PortUnavailable {
    /// What happened and what to do, for a person.
    pub fn sentence(&self) -> &str {
        &self.sentence
    }
}

impl std::fmt::Display for PortUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Details: {}", self.sentence, self.details)
    }
}

impl std::error::Error for PortUnavailable {}

/// Where the stream server listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listening {
    pub port: u16,
    /// The port it wanted and didn't get, and why.
    pub refused: Option<(u16, PortRefused)>,
}

/// Configuration for the HTTP server.
pub struct HttpServerConfig {
    pub bind: SocketAddr,
    /// `bind`'s port was asked for (`--port`): the server listens there or
    /// doesn't start. Otherwise it may take another (see [`FALLBACK_PORTS`]);
    /// [`start_http_server`] returns the one it took.
    pub port_asked: bool,
    pub hub: Arc<StreamHub>,
    pub gena_callback: Option<GenaNotifyCallback>,
    /// If set, exposes `GET /api/speakers` returning a JSON list.
    pub speaker_list: Option<SpeakerListCallback>,
    /// If set, exposes `POST /api/select` to switch the active speaker.
    pub speaker_select: Option<SpeakerSelectCallback>,
    /// If set, exposes `POST /api/resync` to force-flush the speaker's
    /// prebuffer (UPnP Stop + Play).
    pub resync: Option<ResyncCallback>,
    /// If set, exposes `POST /api/latency/adjust?ms=N` for gradual
    /// runtime latency trim / pad.
    pub latency_adjust: Option<LatencyAdjustCallback>,
    /// If set, exposes `GET /api/status`, `POST /api/volume`, `POST
    /// /api/delay` and `POST /api/act`, serves the phone’s controls, and
    /// answers `POST /api/select` in place of `speaker_select`.
    pub remote: Option<Arc<dyn Remote>>,
    /// The web page (under `/r/<key>/`) and the JSON API (`/api/*`):
    /// whether each is on, and its own key (see `web_access`).
    /// The stream paths are always served regardless — the speaker
    /// can't function without it. `None` ⇒ no web page or API.
    pub web_access: Option<Arc<WebAccess>>,
    /// If set, GET/HEAD of a stream path is only served when this admits the
    /// client's IP — the stream gate. `None` ⇒ the stream is served to
    /// anyone who connects.
    pub stream_client_allowed: Option<StreamClientAllowedCallback>,
    /// The same question for a stream that is already open, asked once a
    /// second: one the gate stops admitting is cut. Kept apart from
    /// [`stream_client_allowed`](Self::stream_client_allowed) so the app
    /// can tell a device that asks for the sound from a speaker whose
    /// stream outlived its turn. `None` ⇒ `stream_client_allowed` is asked.
    pub stream_goes_on: Option<StreamClientAllowedCallback>,
    /// Host names / addresses accepted in the `Host` header on top of
    /// `localhost`, this machine's name, the bound address and every
    /// address assigned to this machine — e.g. an `--advertise-ip` that
    /// points at a NAT or proxy in front of this PC.
    pub extra_hosts: Vec<String>,
    /// True for the active speaker's addresses. Their connections are
    /// exempt from the shared connection budget, so other clients can't
    /// lock the speaker out.
    pub speaker_peer: Option<SpeakerPeerCallback>,
    /// What was removed from or added to the delay of the speaker that
    /// plays: applied to its fetches of the stream (see
    /// `delay::catch_up`). Other clients get the stream as it is.
    pub catch_up: Option<Arc<crate::delay::catch_up::CatchUp>>,
}

impl HttpServerConfig {
    pub fn minimal(bind: SocketAddr, hub: Arc<StreamHub>) -> Self {
        Self {
            bind,
            port_asked: true,
            hub,
            gena_callback: None,
            speaker_list: None,
            speaker_select: None,
            resync: None,
            latency_adjust: None,
            remote: None,
            web_access: None,
            stream_client_allowed: None,
            stream_goes_on: None,
            extra_hosts: Vec::new(),
            speaker_peer: None,
            catch_up: None,
        }
    }
}

// -----------------------------------------------------------------------------
// Limits
// -----------------------------------------------------------------------------

/// Request line + headers, in bytes.
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// Whole request head of a connection's first request.
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Keep-alive: how long a connection may sit idle before its next
/// request head is complete.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Whole request body.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// Writing an ordinary (non-stream) response.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// GENA event bodies: a full RenderingControl LastChange is a few KB, but
/// a Sonos group-change event carries the whole system's topology
/// (escaped), tens of KB in a large household. Only a NOTIFY for a
/// subscription this app holds, from that subscription's speaker, is read.
const MAX_NOTIFY_BODY: usize = 1024 * 1024;
/// `/api/select` bodies: `{"id":"..."}`.
const MAX_API_BODY: usize = 4 * 1024;
/// Connections from everyone but the active speaker (see [`ConnLimiter`]).
const MAX_CONNECTIONS: usize = 128;
/// Per client address, so one host can't use up the whole budget.
const MAX_CONNECTIONS_PER_PEER: usize = 16;
/// Per protected address (the active speaker, loopback): generous, only
/// a bound on a misbehaving client.
const MAX_PROTECTED_CONNECTIONS_PER_PEER: usize = 64;
/// A non-speaker stream consumer that accepts nothing for this long is
/// gone. The active speaker gets no such limit: it may stop reading
/// indefinitely while paused from its own app.
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// A speaker's initial event can arrive before we have read the SID
/// out of its SUBSCRIBE response; wait this long for it to register: as
/// long as that response may take. (The wait ends when the SUBSCRIBE does.)
const NOTIFY_SUBSCRIBE_WAIT: Duration = Duration::from_secs(crate::gena::SUBSCRIBE_DEADLINE.as_secs() + 1);

/// Content-Security-Policy for the status page: scripts only from this
/// server, i.e. the page's `app.js` (no inline script, so markup injected
/// through a speaker name or id can't run), requests only to this origin.
const STATUS_PAGE_CSP: &str = "default-src 'none'; script-src 'self'; connect-src 'self'; \
     style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

// -----------------------------------------------------------------------------
// Server
// -----------------------------------------------------------------------------

/// Start the HTTP server on a background thread.  Returns the actual port
/// it bound to (see [`HttpServerConfig::port_asked`]).
pub fn start_http_server(cfg: HttpServerConfig) -> Result<u16> {
    start_stream_server(cfg).map(|l| l.port)
}

/// [`start_http_server`], saying also which port it wanted and didn't get.
/// The socket is the port's only one on Windows (see
/// `platform::bind_tcp_listener`).
pub fn start_stream_server(cfg: HttpServerConfig) -> Result<Listening> {
    start_stream_server_with(cfg, |_| Ok(()))
}

/// Run `bound` once the port is ours and before the first request is read.
pub fn start_stream_server_with(cfg: HttpServerConfig, bound: impl FnOnce(&Listening) -> Result<()>) -> Result<Listening> {
    let bind = cfg.bind;
    let (listener, refused) =
        bind_stream_listener(bind, cfg.port_asked, &crate::platform::bind_tcp_listener, &crate::platform::tcp_port_holder)?;
    let port = listener.local_addr()?.port();
    info!("HTTP server listening on {}", port);

    let listening = Listening { port, refused };
    bound(&listening)?;
    serve_on(listener, cfg, || false)?;
    Ok(listening)
}

/// A port another program uses, or one Windows keeps for other uses (it
/// sets ranges aside for Hyper-V and the like, and refuses those).
fn unavailable(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied)
}

/// The stream server's socket, bound with `try_bind`: on `bind`, or, when
/// its port wasn't asked for and is [`unavailable`], on the first of
/// [`FALLBACK_PORTS`] that isn't, else on one the system picks; then also
/// the port it wanted and why it didn't get it. `holder` names the program
/// listening on a port, when that can be known.
fn bind_stream_listener(
    bind: SocketAddr,
    asked: bool,
    try_bind: &dyn Fn(SocketAddr) -> std::io::Result<TcpListener>,
    holder: &dyn Fn(u16) -> Option<String>,
) -> Result<(TcpListener, Option<(u16, PortRefused)>)> {
    let error = match try_bind(bind) {
        Ok(listener) => return Ok((listener, None)),
        Err(e) => e,
    };
    let refused =
        |addr: SocketAddr, asked: bool, e: &std::io::Error| port_refused(addr, asked, e, holder(addr.port()).as_deref());
    if asked || bind.port() == 0 || !unavailable(&error) {
        return Err(refused(bind, asked, &error));
    }
    let held_by = holder(bind.port());
    let why = match error.kind() {
        std::io::ErrorKind::AddrInUse => PortRefused::InUse(held_by.clone()),
        _ if held_by.is_some() => PortRefused::InUse(held_by.clone()),
        _ => PortRefused::Kept,
    };
    let took = |listener: TcpListener| {
        let port = listener.local_addr().map_or(0, |a| a.port());
        let who = held_by.as_ref().map(|h| format!("in use by {h}: ")).unwrap_or_default();
        warn!("stream server: port {} can't be used ({}{}); listening on port {} instead", bind.port(), who, error, port);
        (listener, Some((bind.port(), why.clone())))
    };
    for port in FALLBACK_PORTS.filter(|&p| p != bind.port()) {
        match try_bind(SocketAddr::new(bind.ip(), port)) {
            Ok(listener) => return Ok(took(listener)),
            Err(e) if unavailable(&e) => {}
            Err(e) => return Err(refused(SocketAddr::new(bind.ip(), port), false, &e)),
        }
    }
    let any = SocketAddr::new(bind.ip(), 0);
    try_bind(any).map(took).map_err(|e| refused(any, false, &e))
}

/// Why the stream server can't listen on `addr`, and what to do, for the
/// message the app doesn't start with: a [`PortUnavailable`] when the port
/// is taken or kept, else what the system said. `asked`: the port came from
/// `--port`; `holder`: the program that listens on it, if known.
fn port_refused(addr: SocketAddr, asked: bool, error: &std::io::Error, holder: Option<&str>) -> anyhow::Error {
    let port = addr.port();
    let which = if asked { format!("Port {port}, which --port asks for,") } else { format!("Port {port}") };
    let (why, sentence) = match (error.kind(), holder) {
        (_, Some(program)) if unavailable(error) => (
            PortRefused::InUse(Some(program.to_string())),
            format!("{which} is in use by {program}. Close that program, or choose another port with --port."),
        ),
        (std::io::ErrorKind::AddrInUse, None) => (
            PortRefused::InUse(None),
            format!("{which} is in use by another program. Close that program, or choose another port with --port."),
        ),
        (std::io::ErrorKind::PermissionDenied, None) => (
            PortRefused::Kept,
            format!(
                "{which} can't be used: Windows keeps it for other uses (it sets ranges of ports aside for \
                 Hyper-V, for example). Choose another port with --port."
            ),
        ),
        _ => return anyhow::anyhow!("HTTP server bind {addr} failed: {error}"),
    };
    anyhow::Error::new(PortUnavailable { port, why, sentence, details: error.to_string() })
}

/// Serve an already bound socket. A scoped server can wake accept after
/// setting `stopped` and join the listener when it is finished with it.
pub(crate) fn serve_on(
    listener: TcpListener,
    cfg: HttpServerConfig,
    stopped: impl Fn() -> bool + Send + 'static,
) -> Result<thread::JoinHandle<()>> {
    let ctx = Arc::new(Ctx {
        hosts: HostPolicy::new(cfg.bind.ip(), &cfg.extra_hosts, is_local_ip),
        hub: cfg.hub,
        gena_callback: cfg.gena_callback,
        speaker_list: cfg.speaker_list,
        speaker_select: cfg.speaker_select,
        resync: cfg.resync,
        latency_adjust: cfg.latency_adjust,
        remote: cfg.remote,
        web_access: cfg.web_access,
        stream_client_allowed: cfg.stream_client_allowed,
        stream_goes_on: cfg.stream_goes_on,
        speaker_peer: cfg.speaker_peer,
        catch_up: cfg.catch_up,
        notify_lock: Mutex::new(()),
    });
    thread::Builder::new()
        .name("stream-to-speaker-http".to_string())
        .spawn(move || accept_loop(listener, ctx, stopped))
        .context("spawning HTTP server thread")
}

fn is_local_ip(ip: IpAddr) -> bool {
    crate::stream_gate::is_local_address(ip)
}

struct Ctx {
    hub: Arc<StreamHub>,
    gena_callback: Option<GenaNotifyCallback>,
    speaker_list: Option<SpeakerListCallback>,
    speaker_select: Option<SpeakerSelectCallback>,
    resync: Option<ResyncCallback>,
    latency_adjust: Option<LatencyAdjustCallback>,
    remote: Option<Arc<dyn Remote>>,
    web_access: Option<Arc<WebAccess>>,
    stream_client_allowed: Option<StreamClientAllowedCallback>,
    stream_goes_on: Option<StreamClientAllowedCallback>,
    speaker_peer: Option<SpeakerPeerCallback>,
    catch_up: Option<Arc<crate::delay::catch_up::CatchUp>>,
    hosts: HostPolicy,
    /// Event callbacks run one at a time, in arrival order, as they did
    /// when a single thread served every request.
    notify_lock: Mutex<()>,
}

fn accept_loop(listener: TcpListener, ctx: Arc<Ctx>, stopped: impl Fn() -> bool) {
    let limiter = Arc::new(ConnLimiter::default());
    let mut last_error_log: Option<Instant> = None;
    loop {
        match listener.accept() {
            _ if stopped() => return,
            Ok((stream, peer)) => {
                let speaker = ctx.speaker_peer.as_ref().is_some_and(|f| f(peer.into()));
                // This PC's own clients (the local web UI, tools) are
                // protected like the speaker; other LAN hosts are not.
                let Some(permit) = limiter.admit(peer.ip(), speaker, &stream) else {
                    debug!("http: could not track connection from {}, dropping", peer);
                    continue;
                };
                let ctx = ctx.clone();
                let spawned = thread::Builder::new()
                    .name("stream-to-speaker-http-conn".to_string())
                    .spawn(move || permit.serve(|| handle_connection(stream, peer, speaker, &ctx)));
                if let Err(e) = spawned {
                    warn!("http: could not spawn connection thread: {}", e);
                }
            }
            Err(e) => {
                // Transient (aborted handshake, out of sockets, ...).
                // Never fatal: the speaker's next fetch must still work.
                if last_error_log.map_or(true, |t| t.elapsed() > Duration::from_secs(10)) {
                    warn!("http: accept failed: {}", e);
                    last_error_log = Some(Instant::now());
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Budgets live workers separately for the speaker, loopback and other
/// clients. Evicted workers count until they leave, with spare slots for
/// new requests while the evicted ones finish.
#[derive(Default)]
struct ConnLimiter {
    inner: Mutex<LimiterInner>,
}

#[derive(Default)]
struct LimiterInner {
    next_id: u64,
    conns: Vec<Tracked>,
}

struct Tracked {
    id: u64,
    peer: IpAddr,
    priority: bool,
    cancel: Option<Sender<()>>,
    /// Second handle on the socket, used to shut it down on eviction.
    stream: TcpStream,
}

thread_local! {
    static WORKER_CANCEL: std::cell::RefCell<Receiver<()>> = std::cell::RefCell::new(crossbeam_channel::never());
}

pub(crate) fn worker_cancelled() -> bool {
    WORKER_CANCEL.with(|c| matches!(c.borrow().try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)))
}

struct ConnPermit {
    cancel: Receiver<()>,
    limiter: Arc<ConnLimiter>,
    id: u64,
}

impl ConnPermit {
    fn serve(self, work: impl FnOnce()) {
        WORKER_CANCEL.with(|c| *c.borrow_mut() = self.cancel.clone());
        work();
    }
}

impl LimiterInner {
    fn evict_oldest(&mut self, pred: impl Fn(&Tracked) -> bool) {
        if let Some(t) = self.conns.iter_mut().find(|t| t.cancel.is_some() && pred(t)) {
            t.cancel.take();
            let _ = t.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl ConnLimiter {
    fn admit(self: &Arc<Self>, peer: IpAddr, priority: bool, stream: &TcpStream) -> Option<ConnPermit> {
        let peer = canonical_ip(peer);
        let local = peer.is_loopback();
        let same_class = |t: &Tracked| t.priority == priority && (priority || t.peer.is_loopback() == local);
        let per_peer = if priority || local { MAX_PROTECTED_CONNECTIONS_PER_PEER } else { MAX_CONNECTIONS_PER_PEER };
        // Separate capacity for the speaker, local tools and other network
        // clients. One worker per peer can finish an evicted request.
        let capacity = if priority { 2 * MAX_PROTECTED_CONNECTIONS_PER_PEER }
            else if local { 2 * MAX_CONNECTIONS } else { MAX_CONNECTIONS };
        let mut g = self.inner.lock().unwrap();
        let same = |t: &Tracked| t.peer == peer && same_class(t);
        if g.conns.iter().filter(|t| same(t)).count() > per_peer
            || g.conns.iter().filter(|t| same_class(t)).count() >= capacity + 8 { return None; }
        if g.conns.iter().filter(|t| same(t) && t.cancel.is_some()).count() >= per_peer {
            g.evict_oldest(same);
        } else if g.conns.iter().filter(|t| same_class(t) && t.cancel.is_some()).count() >= capacity {
            g.evict_oldest(same_class);
        }
        let handle = stream.try_clone().ok()?;
        let (tx, cancel) = bounded(0);
        g.next_id += 1;
        let id = g.next_id;
        g.conns.push(Tracked { id, peer, priority, cancel: Some(tx), stream: handle });
        Some(ConnPermit { limiter: self.clone(), id, cancel })
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.inner.lock().unwrap().conns.len()
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        let mut g = self.limiter.inner.lock().unwrap();
        g.conns.retain(|t| t.id != self.id);
    }
}

fn handle_connection(stream: TcpStream, peer: SocketAddr, speaker: bool, ctx: &Ctx) {
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let mut conn = Conn { stream, peer, speaker, buf: Vec::new() };
    let mut timeout = HEAD_TIMEOUT;
    loop {
        let head = match read_head(&mut conn, timeout) {
            Ok(h) => h,
            Err(e) => {
                let status = match e {
                    HeadErr::Closed | HeadErr::Io => None,
                    // Idle keep-alive connection: just close it.
                    HeadErr::Timeout if conn.buf.is_empty() => None,
                    HeadErr::Timeout => Some(408),
                    HeadErr::TooLarge => Some(431),
                    HeadErr::Bad => Some(400),
                    HeadErr::Version => Some(505),
                    HeadErr::NotImplemented => Some(501),
                };
                if let Some(status) = status {
                    // The speaker's requests are the ones that matter: a
                    // refused one may be why it plays nothing.
                    if speaker {
                        info!("http: refused a request from the speaker at {}: {}", peer.ip(), status);
                    } else {
                        debug!("http: bad request from {}: {}", peer, status);
                    }
                    let _ = write_reply(&mut conn.stream, 1, &Reply::text(status, ""), false, true);
                }
                return;
            }
        };
        timeout = IDLE_TIMEOUT;
        debug!("http request: {} {}", head.method, redact_target(&head.target));
        if !ctx.handle(&mut conn, &head) {
            return;
        }
    }
}

impl Ctx {
    /// Serve one request. Returns whether the connection may carry
    /// another one.
    fn handle(&self, conn: &mut Conn, head: &Head) -> bool {
        let (path, query) = split_target(&head.target);
        let head_only = head.method == "HEAD";

        // DNS-rebinding guard: a browser tricked into treating this
        // server as some other site still sends that site's name.
        let host = head.host();
        if !self.hosts.allows(host) {
            info!(
                "http: refused {} {} from {}: unrecognised Host {:?}",
                head.method,
                redact_target(path),
                conn.peer.ip(),
                host.unwrap_or("")
            );
            let reply = Reply::text(421, "unrecognised Host header");
            let _ = write_reply(&mut conn.stream, head.minor, &reply, head_only, true);
            return false;
        }

        let mut body_read = false;
        let stream = StreamProfile::from_path(path);
        let reply = match (head.method.as_str(), path, stream) {
            ("GET", _, Some(profile)) => {
                if let Some(refusal) = self.check_stream_client(conn.peer.into(), head, path) {
                    refusal
                } else {
                    self.serve_stream(conn, head, profile);
                    return false;
                }
            }
            ("HEAD", _, Some(profile)) => {
                /* Sonos and other DLNA renderers HEAD-probe the URI before
                 * committing to GET, some of them checking its type. The
                 * answer is GET's head (see `write_stream_head` for the
                 * original stream's one difference). Without it Sonos
                 * gives up with "Couldn't connect" before ever trying the
                 * GET. */
                if let Some(refusal) = self.check_stream_client(conn.peer.into(), head, path) {
                    refusal
                } else {
                    let ok = write_stream_head(&mut conn.stream, head.minor, profile, StreamRequest::Head, from_start(head, profile)).is_ok();
                    return ok && head.keep_alive() && head.body == BodyKind::None;
                }
            }
            ("GET", "/healthz", _) => Reply::text(200, "ok"),
            // The test chime, for a speaker that plays it beside the place:
            // no sound of this PC's, so no stream gate.
            ("GET" | "HEAD", crate::app::CHIME_PATH, _) => {
                self.hub.chime_request(&head.method, query);
                let mut body = chime_wav();
                let gen = query.strip_prefix("play=").and_then(|s| s.parse().ok());
                if let Some(a) = self.hub.chime.lock().unwrap().as_ref().filter(|a| Some(a.gen) == gen) {
                    a.samples.apply_le(&mut body[44..]);
                }
                Reply {
                    status: 200,
                    content_type: Some("audio/wav"),
                    headers: vec![("Cache-Control", "no-store".into())],
                    body,
                }
            }
            // `/`, `/app.js` and everything under the link's prefix,
            // whatever the key.
            ("GET", p, _) if p == "/" || p == "/app.js" || p.starts_with(LINK_PREFIX) => self.page(p),
            ("GET", "/api/speakers" | "/api/status" | "/phone/status", _)
            | ("POST", "/phone/select" | "/phone/volume" | "/phone/delay" | "/phone/act", _)
            | ("POST", "/api/select" | "/api/resync" | "/api/latency/adjust" | "/api/volume" | "/api/delay" | "/api/act", _) => {
                self.api(conn, head, path, &mut body_read)
            }
            (m, _, _) if m.eq_ignore_ascii_case("NOTIFY") => self.notify(conn, head, path, &mut body_read),
            _ => Reply::text(404, "not found"),
        };

        // A body we didn't read leaves the connection mid-message, so it
        // can't carry another request.
        let reusable = head.keep_alive() && (head.body == BodyKind::None || body_read);
        let written = write_reply(&mut conn.stream, head.minor, &reply, head_only, !reusable);
        written.is_ok() && reusable
    }

    /// The web access state, while the web UI is on.
    fn web_on(&self) -> Option<&WebAccess> {
        self.web_access.as_deref().filter(|a| a.is_enabled())
    }

    /// The web page. It lives at `/r/<key>/`, its script at
    /// `/r/<key>/app.js`; `/`, `/app.js` and a wrong key get a page saying
    /// where the link is.
    fn page(&self, path: &str) -> Reply {
        let Some(access) = self.web_on() else {
            return Reply::html(404, WEB_UI_OFF_HTML);
        };
        let Some(rest) = path.strip_prefix(LINK_PREFIX) else {
            return Reply::link_needed();
        };
        let (key, sub) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if !access.path_key_ok(key) {
            return Reply::link_needed();
        }
        let reply = match sub {
            // The page's script is addressed relative to the page.
            "" => Reply {
                status: 308,
                content_type: None,
                headers: vec![("Location", format!("{LINK_PREFIX}{key}/"))],
                body: Vec::new(),
            },
            "/" => self.status_page(),
            "/app.js" => Reply {
                status: 200,
                content_type: Some("application/javascript; charset=utf-8"),
                headers: vec![("X-Content-Type-Options", "nosniff".into())],
                body: STATUS_PAGE_JS.as_bytes().to_vec(),
            },
            _ => Reply::text(404, "not found"),
        };
        reply.private()
    }

    /// Only the controls the phone page presents accept a phone credential.
    /// Both sets of routes apply the same origin and request-body checks.
    fn api(&self, conn: &mut Conn, head: &Head, path: &str, body_read: &mut bool) -> Reply {
        use crate::model::{phone::scripts_access_error, Lang};
        let auth = head.header("authorization");
        let (route, phone) = if let Some(route) = path.strip_prefix("/phone/") {
            let Some(access) = self.web_on() else { return Reply::text(404, "not found") };
            if !access.phone_bearer_ok(auth) {
                return Reply::unauthorized(&Lang::English.get(crate::model::text::Key::PhoneLinkGone, &[]));
            }
            (route, true)
        } else {
            let window = self.remote.as_ref().is_none_or(|remote| remote.has_window());
            let Some(access) = self.web_access.as_deref().filter(|a| a.api_enabled()) else {
                return Reply::error(404, &scripts_access_error(Lang::English, false, window));
            };
            if !access.bearer_ok(auth) {
                return Reply::unauthorized(&scripts_access_error(Lang::English, true, window));
            }
            (path.trim_start_matches("/api/"), false)
        };
        if head.method == "GET" {
            return if route == "status" { self.status_json() } else { self.speakers_json() };
        }
        if let Some(why) = cross_site_refusal(head) {
            info!("http: refused POST {} from {}: {}", path, conn.peer.ip(), why);
            return Reply::error(403, why);
        }
        match route {
            "select" => self.select(conn, head, body_read, phone),
            "resync" => self.resync(),
            "volume" => self.volume(conn, head, body_read, phone),
            "delay" => self.delay(conn, head, body_read, phone),
            "act" => self.act(conn, head, body_read, phone),
            "latency/adjust" => self.latency_adjust(&head.target),
            _ => Reply::text(404, "not found"),
        }
    }

    /// `GET /api/status`: the phone page's view of the app.
    fn status_json(&self) -> Reply {
        match self.remote.as_ref().and_then(|r| r.status()) {
            Some(status) => Reply::json(200, &status),
            None => Reply::error(503, "status unavailable"),
        }
    }

    fn check_phone_control(&self, offered: impl FnOnce(&crate::model::phone::Status) -> bool) -> Result<(), Reply> {
        let status = self.remote.as_ref().and_then(|r| r.status()).ok_or_else(|| Reply::error(503, "status unavailable"))?;
        if offered(&status) { Ok(()) } else {
            Err(Reply::error(409, &crate::model::phone::act_gone(crate::model::Lang::English)))
        }
    }

    /// The JSON body of a `POST`, read under the API's limits; `Err` is the
    /// reply that says what was wrong with it.
    fn json_body<T: serde::de::DeserializeOwned>(&self, conn: &mut Conn, head: &Head, body_read: &mut bool) -> Result<T, Reply> {
        if !is_json_content_type(head.header("content-type")) {
            return Err(Reply::error(415, "Content-Type must be application/json"));
        }
        let body = read_body(conn, head, MAX_API_BODY).map_err(|e| e.reply())?;
        *body_read = true;
        serde_json::from_slice(&body).map_err(|_| Reply::error(400, "the body isn't the JSON this route takes"))
    }

    /// `POST /api/volume`: `{"level": 0-100}` and/or `{"muted": bool}`,
    /// with the place they are for as `"place"` (optional).
    fn volume(&self, conn: &mut Conn, head: &Head, body_read: &mut bool, phone: bool) -> Reply {
        #[derive(serde::Deserialize)]
        struct Body {
            place: Option<String>,
            level: Option<u8>,
            muted: Option<bool>,
        }
        let body: Body = match self.json_body(conn, head, body_read) {
            Ok(b) => b,
            Err(reply) => return reply,
        };
        if body.level.is_some_and(|l| l > 100) {
            return Reply::error(400, "level must be from 0 to 100");
        }
        if body.level.is_none() && body.muted.is_none() {
            return Reply::error(400, "missing 'level' or 'muted' field");
        }
        if phone {
            if let Err(reply) = self.check_phone_control(|s| s.place.volume.as_ref()
                .is_some_and(|v| v.enabled && body.place.as_ref() == Some(&v.owner))) { return reply; }
        }
        let Some(remote) = &self.remote else {
            return Reply::error(503, "volume unavailable");
        };
        Self::done(remote.volume(body.place.as_deref(), body.level, body.muted))
    }

    /// `POST /api/delay`: one of `{"remove_ms": N}`, `{"add_ms": N}`,
    /// `{"delay_ms": N}` (the delay itself) and `{"use_default": true}`,
    /// with the speaker as `"speaker"` (optional: the place's speaker).
    fn delay(&self, conn: &mut Conn, head: &Head, body_read: &mut bool, phone: bool) -> Reply {
        #[derive(serde::Deserialize)]
        struct Body {
            speaker: Option<String>,
            connection: Option<String>,
            remove_ms: Option<u32>,
            add_ms: Option<u32>,
            delay_ms: Option<u32>,
            use_default: Option<bool>,
        }
        let body: Body = match self.json_body(conn, head, body_read) {
            Ok(b) => b,
            Err(reply) => return reply,
        };
        let ask = match (body.remove_ms, body.add_ms, body.delay_ms, body.use_default) {
            (Some(ms), None, None, None) if (1..=5000).contains(&ms) => DelayAsk::Step(crate::model::DelayStep::Remove(ms)),
            (None, Some(ms), None, None) if (1..=5000).contains(&ms) => DelayAsk::Step(crate::model::DelayStep::Add(ms)),
            (None, None, Some(ms), None) if phone => DelayAsk::Heard(ms),
            (None, None, Some(ms), None) if ms <= 60_000 => DelayAsk::To(ms),
            (None, None, None, Some(true)) => DelayAsk::Default,
            _ => {
                return Reply::error(
                    400,
                    "give one of 'remove_ms' or 'add_ms' (1 to 5000), 'delay_ms' (0 to 60000) and 'use_default': true",
                )
            }
        };
        if phone {
            if let Err(reply) = self.check_phone_control(|s| s.delay.as_ref().is_some_and(|d| {
                if body.speaker.as_ref() != Some(&d.speaker_id) || body.connection.as_ref() != Some(&d.connection) { return false; }
                if let Some(ms) = body.delay_ms { return d.exact.as_ref().is_some_and(|e| (e.min_ms..=e.max_ms).contains(&ms)); }
                d.columns.iter().filter(|c| c.enabled).flat_map(|c| &c.buttons).filter(|b| b.enabled).any(|b| match b.change {
                    "remove" => body.remove_ms == Some(b.ms),
                    "add" => body.add_ms == Some(b.ms),
                    _ => false,
                })
            })) { return reply; }
        }
        let Some(remote) = &self.remote else {
            return Reply::error(503, "delay unavailable");
        };
        Self::done(remote.delay(body.speaker.as_deref(), body.connection.as_deref(), ask))
    }

    /// `POST /api/act`: `{"act": "<name>"}`, a button the status offers.
    fn act(&self, conn: &mut Conn, head: &Head, body_read: &mut bool, phone: bool) -> Reply {
        #[derive(serde::Deserialize)]
        struct Body {
            act: String,
        }
        let body: Body = match self.json_body(conn, head, body_read) {
            Ok(b) => b,
            Err(reply) => return reply,
        };
        let Some(remote) = &self.remote else {
            return Reply::error(503, "acts unavailable");
        };
        Self::done(remote.act(&body.act, phone))
    }

    /// The answer to a request the app was asked to carry out.
    fn done(result: Result<(), Declined>) -> Reply {
        match result {
            Ok(()) => Reply::json(200, &ApiOk { ok: true }),
            Err(why) => why.reply(),
        }
    }

    /// The stream gate, the same for every stream path: `None` when the
    /// client may proceed, else the 403 to send, which says why, as the
    /// log does.
    fn check_stream_client(&self, peer: Peer, head: &Head, path: &str) -> Option<Reply> {
        let cb = self.stream_client_allowed.as_ref()?;
        let offer = head.target.split_once('?').and_then(|(_, q)| q.strip_prefix("connection=")).map(|n| n.parse().unwrap_or(0));
        let refusal = cb(peer, offer, head.method == "GET").err()?;
        let method = &head.method;
        info!("stream: refused {} {} from {}: {}", method, path, peer, refusal.reason());
        Some(Reply::text(403, &format!("forbidden: {}", refusal.reason())))
    }

    /// GENA event callback. Accepted only when the SID names a
    /// subscription we hold *and* the event comes from that
    /// subscription's publisher; anything else gets 412 (the UPnP
    /// answer for an unknown SID) without its body being read.
    fn notify(&self, conn: &mut Conn, head: &Head, path: &str, body_read: &mut bool) -> Reply {
        let peer = conn.peer.ip();
        let Some(sid) = head.header("sid").map(str::trim).filter(|s| !s.is_empty()) else {
            debug!("NOTIFY without SID from {}", peer);
            return Reply::text(412, "");
        };
        let registry = gena::registry();
        let live = match registry.check(sid, peer) {
            NotifyAdmission::Live => true,
            NotifyAdmission::Pending => registry.wait_live(sid, peer, NOTIFY_SUBSCRIBE_WAIT),
            NotifyAdmission::Unknown => false,
        };
        if !live {
            debug!("NOTIFY from {} for unknown subscription {:?}; refused", peer, sid);
            return Reply::text(412, "");
        }
        let body = match read_body(conn, head, MAX_NOTIFY_BODY) {
            Ok(b) => b,
            Err(e) => return e.reply(),
        };
        *body_read = true;
        let body = String::from_utf8_lossy(&body);
        // The path is only ever logged.
        let path = redact_target(path);
        if let Some(cb) = &self.gena_callback {
            let _serial = self.notify_lock.lock().unwrap();
            // The callback can tell which of the app's subscriptions this
            // event came on: the one just checked, from its own publisher.
            if registry.check(sid, peer) != NotifyAdmission::Live {
                return Reply::text(412, "");
            }
            gena::delivering(sid, peer, || cb(&path, &body));
        } else {
            debug!("NOTIFY received but no callback registered; path={}", path);
        }
        Reply::text(200, "")
    }

    /// The phone page. Its script asks `/phone/status` for what to show; the
    /// words it needs when it can't ask are put into the page here.
    fn status_page(&self) -> Reply {
        let lang = crate::model::Lang::English;
        let pc = crate::sendspin::machine_name();
        Reply {
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            headers: vec![
                ("Content-Security-Policy", STATUS_PAGE_CSP.into()),
                ("X-Content-Type-Options", "nosniff".into()),
                ("Referrer-Policy", "no-referrer".into()),
                ("Cache-Control", "no-store".into()),
            ],
            body: phone_page(lang, &pc, self.remote.as_ref().is_none_or(|remote| remote.has_window())).into_bytes(),
        }
    }

    fn speakers_json(&self) -> Reply {
        match &self.speaker_list {
            Some(cb) => Reply::json(200, &speaker_list(&cb())),
            None => Reply::json(
                200,
                &SpeakerList { speakers: Vec::new(), error: Some("discovery disabled") },
            ),
        }
    }

    fn select(&self, conn: &mut Conn, head: &Head, body_read: &mut bool, phone: bool) -> Reply {
        if !is_json_content_type(head.header("content-type")) {
            return Reply::error(415, "Content-Type must be application/json");
        }
        let body = match read_body(conn, head, MAX_API_BODY) {
            Ok(b) => b,
            Err(e) => return e.reply(),
        };
        *body_read = true;
        let body = String::from_utf8_lossy(&body);
        let Some(id) = extract_json_string(&body, "id") else {
            return Reply::error(400, "missing 'id' field");
        };
        if phone {
            if let Err(reply) = self.check_phone_control(|s| s.places.iter().any(|p| p.id == id && p.can_switch)) { return reply; }
        }
        // The app behind the phone page tells a switch it refuses (409) from
        // one that didn't happen (500).
        if let Some(remote) = &self.remote {
            return Self::done(remote.select(&id, phone));
        }
        let Some(cb) = &self.speaker_select else {
            return Reply::error(503, "speaker switching unavailable");
        };
        match cb(&id) {
            Ok(()) => Reply::json(200, &ApiOk { ok: true }),
            Err(msg) => Reply::error(500, &msg),
        }
    }

    fn resync(&self) -> Reply {
        let Some(cb) = &self.resync else {
            return Reply::error(503, "resync unavailable");
        };
        match cb() {
            Ok(()) => Reply::json(200, &ApiOk { ok: true }),
            Err(msg) => Reply::error(500, &msg),
        }
    }

    fn latency_adjust(&self, target: &str) -> Reply {
        let Some(cb) = &self.latency_adjust else {
            return Reply::error(503, "latency adjust unavailable");
        };
        let ms = extract_query_int(target, "ms").unwrap_or(0);
        if !(-5000..=5000).contains(&ms) {
            return Reply::error(400, "ms must be in [-5000, 5000]");
        }
        match cb(ms as i32) {
            Ok(pending) => Reply::json(200, &LatencyOk { ok: true, pending_frames: pending }),
            // No speaker's delay to change, say: as `/api/delay` answers it.
            Err(declined) => declined.reply(),
        }
    }

    /// Serve a single stream connection, in `profile`'s framing, until
    /// the stream ends or the client goes away.
    fn serve_stream(&self, conn: &mut Conn, head: &Head, profile: StreamProfile) {
        // Subscribe BEFORE we send headers so we don't miss the first
        // frame. Tagged with the peer IP so the stream gate can cut the
        // connection off later if this client stops being allowed.
        let peer = Peer::from(conn.peer);
        // The speaker that plays gets a queue sized in audio, and what was
        // removed from or added to its delay (each fetch from its own
        // start); anyone else gets the stream as it is.
        let speaker = self.catch_up.as_ref().filter(|_| conn.speaker)
            .map(|catch_up| (catch_up.listener(), FetchQueue::new(true)));
        let queue = speaker.as_ref().map_or_else(|| FetchQueue::new(false), |(_, q)| q.clone());
        let (rx, id) = self.hub.register(Some(peer), Some(queue.clone()));
        let live_gate = self.stream_goes_on.as_ref().or(self.stream_client_allowed.as_ref());
        if let Some(Err(denied)) = live_gate.map(|check| check(peer, None, false)) {
            self.hub.end_fetch(id);
            let _ = write_reply(&mut conn.stream, head.minor, &Reply::text(403, denied.reason()), false, true);
            return;
        }
        self.hub.note_fetch(peer.ip, profile);
        // The reader also re-asks the gate once a second while streaming,
        // so a listener that stops being allowed (streaming disabled,
        // speaker switched, privacy turned on) is cut within a second even
        // if no explicit prune ran.
        let recheck = self.stream_goes_on.clone().or_else(|| self.stream_client_allowed.clone()).map(|cb| (cb, peer));
        let mut reader = StreamReader::new(rx, recheck, profile);
        reader.samples = self.hub.levels.lock().unwrap().get(&peer.ip).and_then(|s| s.upgrade());
        reader.queue = speaker.is_none().then_some(queue);
        reader.speaker = speaker;

        // The active speaker may stop reading for as long as it is
        // paused and must find the stream still open afterwards. Any
        // other consumer that stays stalled is dropped, freeing its slot.
        let write_timeout = (!conn.speaker).then_some(STREAM_WRITE_TIMEOUT);
        let _ = conn.stream.set_write_timeout(write_timeout);
        let mut out = BufWriter::with_capacity(1024, &conn.stream);
        let result = write_stream_head(&mut out, head.minor, profile, StreamRequest::Get, from_start(head, profile))
            .and_then(|_| reader.write_audio(&mut out))
            .and_then(|_| out.flush());
        self.hub.end_fetch(id);
        if let Err(e) = result {
            debug!("stream client ended: {}", e);
        }
    }
}

// -----------------------------------------------------------------------------
// Host / cross-site checks
// -----------------------------------------------------------------------------

/// Which `Host` header values the server answers to. A DNS-rebinding
/// page reaches us under the attacker's domain name and its requests
/// carry that name, so only names that can't be an attacker's are
/// accepted: `localhost`, this machine's name, IP literals that belong
/// to this machine (or the configured bind / advertise addresses). A
/// request without `Host` (HTTP/1.0 tooling) can't come from a browser
/// and is let through.
struct HostPolicy {
    bind_ip: IpAddr,
    names: Vec<String>,
    ips: Vec<IpAddr>,
    is_local: fn(IpAddr) -> bool,
}

impl HostPolicy {
    fn new(bind_ip: IpAddr, extra: &[String], is_local: fn(IpAddr) -> bool) -> Self {
        let mut names = vec!["localhost".to_string()];
        for n in machine_names() {
            let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
            if n.is_empty() || names.contains(&n) {
                continue;
            }
            if !n.contains('.') {
                names.push(format!("{}.local", n));
            }
            names.push(n);
        }
        let mut ips = Vec::new();
        for e in extra {
            let e = e.trim().trim_start_matches('[').trim_end_matches(']');
            match e.parse::<IpAddr>() {
                Ok(ip) => ips.push(canonical_ip(ip)),
                Err(_) if !e.is_empty() => names.push(e.trim_end_matches('.').to_ascii_lowercase()),
                Err(_) => {}
            }
        }
        Self { bind_ip: canonical_ip(bind_ip), names, ips, is_local }
    }

    fn allows(&self, host: Option<&str>) -> bool {
        let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
            return true;
        };
        let Some(name) = host_without_port(host) else {
            return false;
        };
        let mut name = name.trim_end_matches('.').to_ascii_lowercase();
        // IPv6 zone id (`fe80::1%25eth0` in a URL): not part of the address.
        if name.contains(':') {
            if let Some(pct) = name.find('%') {
                name.truncate(pct);
            }
        }
        if let Ok(ip) = name.parse::<IpAddr>() {
            let ip = canonical_ip(ip);
            if ip.is_unspecified() || ip.is_multicast() {
                return false;
            }
            return ip.is_loopback()
                || (!self.bind_ip.is_unspecified() && ip == self.bind_ip)
                || self.ips.contains(&ip)
                || (self.is_local)(ip);
        }
        self.names.iter().any(|n| *n == name)
    }
}

/// This machine's names: NetBIOS name, DNS host name and fully
/// qualified DNS name (what a router's DNS hands out for it).
#[cfg(windows)]
fn machine_names() -> Vec<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsFullyQualified, ComputerNameDnsHostname, ComputerNameNetBIOS,
        GetComputerNameExW,
    };
    let mut out: Vec<String> = std::env::var("COMPUTERNAME").into_iter().collect();
    for kind in [ComputerNameNetBIOS, ComputerNameDnsHostname, ComputerNameDnsFullyQualified] {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `len` is the buffer's capacity in UTF-16 units; on
        // success it holds the length written, without the NUL.
        let ok = unsafe { GetComputerNameExW(kind, buf.as_mut_ptr(), &mut len) };
        if ok != 0 && (len as usize) <= buf.len() {
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
    }
    out
}

#[cfg(not(windows))]
fn machine_names() -> Vec<String> {
    let mut out: Vec<String> = std::env::var("HOSTNAME").into_iter().collect();
    if let Ok(n) = std::fs::read_to_string("/etc/hostname") {
        out.push(n);
    }
    out
}

/// `host[:port]` / `[v6][:port]` → host. None if malformed.
fn host_without_port(h: &str) -> Option<&str> {
    let valid_port = |p: &str| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = h.strip_prefix('[') {
        let end = rest.find(']')?;
        let after = &rest[end + 1..];
        if !after.is_empty() && !after.strip_prefix(':').is_some_and(valid_port) {
            return None;
        }
        return Some(&rest[..end]);
    }
    match h.split_once(':') {
        Some((name, port)) if valid_port(port) && !name.is_empty() => Some(name),
        Some(_) => None,
        None => Some(h),
    }
}

/// CSRF guard for the state-changing API: browsers label cross-site
/// requests (`Sec-Fetch-Site`, `Origin`); a page on another origin is
/// refused. Requests carrying neither header (curl, scripts) pass.
fn cross_site_refusal(head: &Head) -> Option<&'static str> {
    if let Some(site) = head.header("sec-fetch-site") {
        let site = site.trim();
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return Some("cross-site request refused");
        }
    }
    if let Some(origin) = head.header("origin") {
        let same = head
            .host()
            .map(|h| origin.trim().eq_ignore_ascii_case(&format!("http://{}", h.trim())))
            .unwrap_or(false);
        if !same {
            return Some("cross-origin request refused");
        }
    }
    None
}

fn is_json_content_type(ct: Option<&str>) -> bool {
    ct.and_then(|v| v.split(';').next())
        .map(|m| m.trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false)
}

// -----------------------------------------------------------------------------
// Request parsing
// -----------------------------------------------------------------------------

struct Conn {
    stream: TcpStream,
    peer: SocketAddr,
    /// From the active speaker's addresses when accepted.
    speaker: bool,
    /// Bytes received but not yet consumed.
    buf: Vec<u8>,
}

#[derive(Debug)]
enum ReadErr {
    Timeout,
    Io,
}

impl Conn {
    /// Read whatever arrives before `deadline` into `buf`. Ok(0) = EOF.
    fn fill(&mut self, deadline: Instant) -> Result<usize, ReadErr> {
        let mut tmp = [0u8; 4096];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(ReadErr::Timeout);
            }
            let wait = (deadline - now).max(Duration::from_millis(1));
            self.stream.set_read_timeout(Some(wait)).map_err(|_| ReadErr::Io)?;
            match self.stream.read(&mut tmp) {
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(e) => match e.kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                        return Err(ReadErr::Timeout)
                    }
                    _ => return Err(ReadErr::Io),
                },
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    None,
    Length(u64),
    Chunked,
}

#[derive(Debug)]
struct Head {
    method: String,
    /// In origin form (`/path?query`), whichever form it came in.
    target: String,
    /// The authority of an absolute-form target, which takes the place
    /// of `Host` (RFC 9112 3.2.2).
    authority: Option<String>,
    /// HTTP/1.x minor version (0 or 1).
    minor: u8,
    headers: Vec<(String, String)>,
    body: BodyKind,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The host the request is for: an absolute-form target's authority,
    /// else the `Host` header (RFC 9112 3.2.2).
    fn host(&self) -> Option<&str> {
        self.authority.as_deref().or(self.header("host"))
    }

    fn keep_alive(&self) -> bool {
        let close = self
            .header("connection")
            .map(|v| v.to_ascii_lowercase().contains("close"))
            .unwrap_or(false);
        self.minor == 1 && !close
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HeadErr {
    Closed,
    Timeout,
    Io,
    TooLarge,
    Bad,
    Version,
    NotImplemented,
}

impl From<ReadErr> for HeadErr {
    fn from(e: ReadErr) -> Self {
        match e {
            ReadErr::Timeout => HeadErr::Timeout,
            ReadErr::Io => HeadErr::Io,
        }
    }
}

fn find_crlfcrlf(buf: &[u8], from: usize) -> Option<usize> {
    buf.get(from..)?.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + from)
}

fn read_head(conn: &mut Conn, timeout: Duration) -> Result<Head, HeadErr> {
    let deadline = Instant::now() + timeout;
    let mut scanned = 0;
    loop {
        // Tolerate stray CRLFs between requests.
        while conn.buf.starts_with(b"\r\n") {
            conn.buf.drain(..2);
            scanned = 0;
        }
        if let Some(pos) = find_crlfcrlf(&conn.buf, scanned) {
            if pos > MAX_HEAD_BYTES {
                return Err(HeadErr::TooLarge);
            }
            let head: Vec<u8> = conn.buf.drain(..pos + 4).collect();
            return parse_head(&head[..pos]);
        }
        if conn.buf.len() > MAX_HEAD_BYTES {
            return Err(HeadErr::TooLarge);
        }
        scanned = conn.buf.len().saturating_sub(3);
        if conn.fill(deadline)? == 0 {
            return Err(if conn.buf.is_empty() { HeadErr::Closed } else { HeadErr::Bad });
        }
    }
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The head's lines, split at CRLF.
fn crlf_lines(mut bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    while let Some(p) = bytes.windows(2).position(|w| w == b"\r\n") {
        lines.push(&bytes[..p]);
        bytes = &bytes[p + 2..];
    }
    lines.push(bytes);
    lines
}

/// An absolute-form target (`http://host:port/path?query`, RFC 9112
/// 3.2.2) as its authority and the origin-form target it names. None if
/// it isn't one.
fn absolute_form(target: &str) -> Option<(&str, String)> {
    let scheme = target.get(..7).filter(|s| s.eq_ignore_ascii_case("http://"))?;
    let rest = &target[scheme.len()..];
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    Some((authority, path))
}

/// Parse a request head. The request line and field names are ASCII;
/// field values may carry other bytes (a device name in Latin-1, say),
/// which are read leniently.
fn parse_head(bytes: &[u8]) -> Result<Head, HeadErr> {
    let lines = crlf_lines(bytes);
    let request_line = std::str::from_utf8(lines[0]).ok().filter(|l| l.is_ascii()).ok_or(HeadErr::Bad)?;
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadErr::Bad);
    };
    if !is_token(method) || target.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(HeadErr::Bad);
    }
    let (target, authority) = if target.starts_with('/') {
        (target.to_string(), None)
    } else {
        let (authority, path) = absolute_form(target).ok_or(HeadErr::Bad)?;
        (path, Some(authority.to_string()))
    };
    let minor = match version {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        v if v.starts_with("HTTP/") => return Err(HeadErr::Version),
        _ => return Err(HeadErr::Bad),
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    for line in &lines[1..] {
        if headers.len() >= MAX_HEADERS {
            return Err(HeadErr::TooLarge);
        }
        let colon = line.iter().position(|&b| b == b':').ok_or(HeadErr::Bad)?;
        let name = std::str::from_utf8(&line[..colon]).map_err(|_| HeadErr::Bad)?;
        if !is_token(name) {
            // Also rejects obsolete line folding (leading whitespace).
            return Err(HeadErr::Bad);
        }
        let mut value = &line[colon + 1..];
        while let [b' ' | b'\t', rest @ ..] = value {
            value = rest;
        }
        while let [rest @ .., b' ' | b'\t'] = value {
            value = rest;
        }
        if value.iter().any(|&b| (b < b' ' && b != b'\t') || b == 0x7f) {
            return Err(HeadErr::Bad);
        }
        headers.push((name.to_string(), String::from_utf8_lossy(value).into_owned()));
    }

    let te = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
    let lengths: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.as_str())
        .collect();
    let body = if let Some((_, te)) = te {
        // Both framings at once is a request-smuggling shape.
        if !lengths.is_empty() {
            return Err(HeadErr::Bad);
        }
        if !te.trim().eq_ignore_ascii_case("chunked") {
            return Err(HeadErr::NotImplemented);
        }
        BodyKind::Chunked
    } else if let Some(first) = lengths.first() {
        let parse = |v: &str| -> Option<u64> {
            let v = v.trim();
            if v.is_empty() || v.len() > 19 || !v.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            v.parse().ok()
        };
        let n = parse(first).ok_or(HeadErr::Bad)?;
        if lengths.iter().any(|v| parse(v) != Some(n)) {
            return Err(HeadErr::Bad);
        }
        if n == 0 { BodyKind::None } else { BodyKind::Length(n) }
    } else {
        BodyKind::None
    };

    Ok(Head { method: method.to_string(), target, authority, minor, headers, body })
}

/// Path and query of a request target.
fn split_target(target: &str) -> (&str, &str) {
    target.split_once('?').unwrap_or((target, ""))
}

#[derive(Debug, PartialEq, Eq)]
enum BodyErr {
    TooLarge,
    Timeout,
    Bad,
    Expectation,
    Io,
}

impl BodyErr {
    fn reply(&self) -> Reply {
        match self {
            BodyErr::TooLarge => Reply::text(413, "request body too large"),
            BodyErr::Timeout => Reply::text(408, "request body timed out"),
            BodyErr::Bad | BodyErr::Io => Reply::text(400, "malformed request body"),
            BodyErr::Expectation => Reply::text(417, ""),
        }
    }
}

impl From<ReadErr> for BodyErr {
    fn from(e: ReadErr) -> Self {
        match e {
            ReadErr::Timeout => BodyErr::Timeout,
            ReadErr::Io => BodyErr::Io,
        }
    }
}

/// Read the request body, at most `cap` bytes, within [`BODY_TIMEOUT`].
fn read_body(conn: &mut Conn, head: &Head, cap: usize) -> Result<Vec<u8>, BodyErr> {
    if let BodyKind::Length(n) = head.body {
        if n > cap as u64 {
            return Err(BodyErr::TooLarge);
        }
    }
    match head.header("expect") {
        None => {}
        Some(v) if v.trim().eq_ignore_ascii_case("100-continue") => {
            if head.minor == 1 && head.body != BodyKind::None {
                let _ = conn.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
        }
        Some(_) => return Err(BodyErr::Expectation),
    }
    let deadline = Instant::now() + BODY_TIMEOUT;
    match head.body {
        BodyKind::None => Ok(Vec::new()),
        BodyKind::Length(n) => {
            let n = n as usize;
            while conn.buf.len() < n {
                if conn.fill(deadline)? == 0 {
                    return Err(BodyErr::Bad);
                }
            }
            Ok(conn.buf.drain(..n).collect())
        }
        BodyKind::Chunked => read_chunked(conn, cap, deadline),
    }
}

fn read_line(conn: &mut Conn, deadline: Instant, max: usize) -> Result<String, BodyErr> {
    let mut scanned = 0;
    loop {
        if let Some(p) = conn.buf[scanned..].windows(2).position(|w| w == b"\r\n") {
            let p = scanned + p;
            let line: Vec<u8> = conn.buf.drain(..p + 2).take(p).collect();
            return String::from_utf8(line).map_err(|_| BodyErr::Bad);
        }
        if conn.buf.len() > max {
            return Err(BodyErr::Bad);
        }
        scanned = conn.buf.len().saturating_sub(1);
        if conn.fill(deadline)? == 0 {
            return Err(BodyErr::Bad);
        }
    }
}

fn read_chunked(conn: &mut Conn, cap: usize, deadline: Instant) -> Result<Vec<u8>, BodyErr> {
    let mut out = Vec::new();
    loop {
        let line = read_line(conn, deadline, 1024)?;
        let size = line.split(';').next().unwrap_or("").trim();
        if size.is_empty() || size.len() > 8 || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BodyErr::Bad);
        }
        let size = usize::from_str_radix(size, 16).map_err(|_| BodyErr::Bad)?;
        if size == 0 {
            // Trailer section, up to the empty line.
            for _ in 0..MAX_HEADERS {
                if read_line(conn, deadline, 1024)?.is_empty() {
                    return Ok(out);
                }
            }
            return Err(BodyErr::Bad);
        }
        if out.len().saturating_add(size) > cap {
            return Err(BodyErr::TooLarge);
        }
        while conn.buf.len() < size + 2 {
            if conn.fill(deadline)? == 0 {
                return Err(BodyErr::Bad);
            }
        }
        if &conn.buf[size..size + 2] != b"\r\n" {
            return Err(BodyErr::Bad);
        }
        out.extend(conn.buf.drain(..size));
        conn.buf.drain(..2);
    }
}

// -----------------------------------------------------------------------------
// Responses
// -----------------------------------------------------------------------------

struct Reply {
    status: u16,
    content_type: Option<&'static str>,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: (!body.is_empty()).then_some("text/plain; charset=utf-8"),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    /// A JSON body, serialised by [`to_json`].
    fn json<T: Serialize + ?Sized>(status: u16, value: &T) -> Self {
        Self {
            status,
            content_type: Some("application/json; charset=utf-8"),
            headers: vec![
                ("X-Content-Type-Options", "nosniff".into()),
                ("Cache-Control", "no-store".into()),
            ],
            body: to_json(value).into_bytes(),
        }
    }

    /// `{"error": msg}`.
    fn error(status: u16, msg: &str) -> Self {
        Self::json(status, &ApiError { error: msg })
    }

    /// A 401 for an API request without the key.
    fn unauthorized(msg: &str) -> Self {
        let mut reply = Self::error(401, msg);
        reply.headers.push(("WWW-Authenticate", WWW_AUTHENTICATE.into()));
        reply
    }

    /// A short page under the status page's policy (no script at all).
    fn html(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: Some("text/html; charset=utf-8"),
            headers: vec![
                ("Content-Security-Policy", STATUS_PAGE_CSP.into()),
                ("X-Content-Type-Options", "nosniff".into()),
            ],
            body: body.as_bytes().to_vec(),
        }
        .private()
    }

    /// The page for `/`, `/app.js` and a wrong key: where to find the
    /// link.
    fn link_needed() -> Self {
        let guidance = crate::model::Lang::English.get(crate::model::text::Key::PhoneGetLink, &[]);
        let mut reply = Self::html(401, &LINK_NEEDED_HTML.replace("{guidance}", &html_escape(&guidance)));
        reply.headers.push(("WWW-Authenticate", WWW_AUTHENTICATE.into()));
        reply
    }

    /// For a reply to an address that may hold the key: no `Referer`
    /// carrying it anywhere, and nothing kept in caches.
    fn private(mut self) -> Self {
        for (name, value) in [("Referrer-Policy", "no-referrer"), ("Cache-Control", "no-store")] {
            if !self.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
                self.headers.push((name, value.into()));
            }
        }
        self
    }
}

/// The challenge a 401 names (RFC 7235 requires one); browsers show the
/// page's text for it rather than a password prompt.
const WWW_AUTHENTICATE: &str = "Bearer realm=\"Stream To Speaker\"";

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        421 => "Misdirected Request",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

fn write_reply(
    w: &mut impl Write,
    minor: u8,
    reply: &Reply,
    head_only: bool,
    close: bool,
) -> std::io::Result<()> {
    let mut out = format!(
        "HTTP/1.{} {} {}\r\nServer: stream-to-speaker\r\nDate: {}\r\n",
        minor,
        reply.status,
        reason_phrase(reply.status),
        http_date(SystemTime::now())
    );
    if let Some(ct) = reply.content_type {
        out.push_str(&format!("Content-Type: {}\r\n", ct));
    }
    for (k, v) in &reply.headers {
        out.push_str(&format!("{}: {}\r\n", k, v));
    }
    out.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
    if close {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    if !head_only {
        bytes.extend_from_slice(&reply.body);
    }
    w.write_all(&bytes)?;
    w.flush()
}

/// swyh-rs's StreamSize::U32maxNotChunked pattern — a fixed (fake)
/// Content-Length of u32::MAX-1 and never chunked transfer. Sonos
/// rejects WAV streams without Content-Length / with Transfer-Encoding,
/// even though both are technically legal HTTP.
const FAKE_CONTENT_LEN: u64 = (u32::MAX - 1) as u64;

/// Whether `head` asks for `profile`'s stream from its first byte with
/// `Range: bytes=0-`, as Linn streamers do (swyh-rs answers 206). Only
/// that form, and only on the new paths: the original stream answers as
/// it always has, which Sonos takes.
fn from_start(head: &Head, profile: StreamProfile) -> bool {
    profile != StreamProfile::Legacy
        && head.header("range").is_some_and(|r| {
            // Bytes, not string slices: the value came from the network
            // and may hold any character at any position.
            let r = r.trim().as_bytes();
            r.len() == 8 && r[..6].eq_ignore_ascii_case(b"bytes=") && &r[6..] == b"0-"
        })
}

/// Which request a stream head answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamRequest {
    Head,
    Get,
}

/// Status line + headers of a stream, for GET or HEAD. These are the
/// exact bytes (name, order, values) speakers have been receiving,
/// matching swyh-rs's stream responses: Sonos's DLNA stack is pedantic.
/// Only the `Content-Type` differs from one profile to the next. The
/// original stream (`/stream.raw`, the legacy profile) answers a HEAD
/// with `Content-Length: 0`, as it always has and as swyh-rs does; every
/// other profile gives HEAD exactly GET's head. The
/// `TransferMode.dlna.org: Streaming` header tells renderers the body is
/// a live stream they mustn't seek. Do NOT add Accept-Ranges or
/// contentFeatures.dlna.org — swyh-rs omits both.
///
/// `from_start`: the request asked for `Range: bytes=0-` (see
/// [`from_start`]): the same stream as a `206` with its `Content-Range`.
fn write_stream_head(
    w: &mut impl Write,
    minor: u8,
    profile: StreamProfile,
    request: StreamRequest,
    from_start: bool,
) -> std::io::Result<()> {
    let content_length = match (profile, request) {
        (StreamProfile::Legacy, StreamRequest::Head) => 0,
        _ => FAKE_CONTENT_LEN,
    };
    let (status, range) = if from_start {
        ("206 Partial Content", format!("Content-Range: bytes 0-{}/{}\r\n", FAKE_CONTENT_LEN - 1, FAKE_CONTENT_LEN))
    } else {
        ("200 OK", String::new())
    };
    let head = format!(
        "HTTP/1.{} {}\r\n\
         Date: {}\r\n\
         Server: stream-to-speaker tiny-http\r\n\
         Content-Type: {}\r\n\
         TransferMode.dlna.org: Streaming\r\n\
         {}Content-Length: {}\r\n\
         \r\n",
        minor,
        status,
        http_date(SystemTime::now()),
        profile.content_type(),
        range,
        content_length
    );
    w.write_all(head.as_bytes())?;
    w.flush()
}

/// RFC 7231 IMF-fixdate, e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    // Civil-from-days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        weekday,
        day,
        MONTHS[(month - 1) as usize],
        year,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// -----------------------------------------------------------------------------
// Web UI
// -----------------------------------------------------------------------------

/// The phone page, with `{lang}`, `{title}`, `{words}` and `{footer}` to
/// fill (see [`phone_page`]). It holds no script of its own and nothing
/// from the network: its script draws what `/api/status` says, as text.
const STATUS_PAGE_HTML: &str = include_str!("phone_page/page.html");

/// Served as `/r/<key>/app.js`. The API's key is the one in the page's own
/// address. Everything it shows from the app goes in as text, never as
/// markup.
const STATUS_PAGE_JS: &str = include_str!("phone_page/app.js");

/// The phone page in `lang`, for this PC, `pc`: the words its script needs
/// when the app can't be asked go into the page as attributes. `window`:
/// this run of the app has its window.
pub fn phone_page(lang: crate::model::Lang, pc: &str, window: bool) -> String {
    let w = crate::model::phone::page_words(lang, pc, window);
    let attribute = |name: &str, value: &str| format!(" data-{name}=\"{}\"", html_escape(value));
    let words = [
        attribute("cant-reach", &w.cant_reach),
        attribute("cant-reach-yet", &w.cant_reach_yet),
        attribute("no-answer", &w.no_answer),
        attribute("action-failed", &w.action_failed),
        attribute("waiting", &w.waiting),
        attribute("try-again", &w.try_again),
        attribute("link-gone", &w.link_gone),
        attribute("reload", &w.reload),
        attribute("close", &w.close),
    ]
    .concat();
    let footer = lang.join_parts(&[w.title.clone(), pc.to_string()]);
    STATUS_PAGE_HTML
        .replace("{lang}", w.code)
        .replace("{title}", &html_escape(&w.title))
        .replace("{words}", &words)
        .replace("{connecting}", &html_escape(&w.connecting))
        .replace("{footer}", &html_escape(&footer))
}

/// The answer for `/`, `/app.js` and a link whose key is wrong or was
/// replaced. Like the page for a link that is off, it is laid out for a
/// phone and loads its address again every half minute, as the phone page
/// asks again: once the link works, the phone page is back by itself.
const LINK_NEEDED_HTML: &str = r#"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="refresh" content="30">
<title>Stream To Speaker</title>
<style>body { font: 16px/1.4 -apple-system, system-ui, Segoe UI, sans-serif; max-width: 640px; margin: 2em auto; padding: 0 1em; overflow-wrap: anywhere; }</style>
</head><body>
<h1>Stream To Speaker</h1>
<p>This address doesn't hold the app's current key: part of the link is
missing, or <b>Make a new link</b> has replaced it. {guidance}</p>
<p>If the app runs without a window (<code>--headless</code>, or as a
service), run <code>stream-to-speaker.exe --web-link</code> as the Windows
account it runs under: that prints the link.</p>
</body></html>"#;

const WEB_UI_OFF_HTML: &str = r#"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="refresh" content="30">
<title>Stream To Speaker</title>
<style>body { font: 16px/1.4 -apple-system, system-ui, Segoe UI, sans-serif; max-width: 640px; margin: 2em auto; padding: 0 1em; overflow-wrap: anywhere; }</style>
</head><body>
<h1>Stream To Speaker</h1>
<p><b>Control from your phone</b> is off. Turn it on in Settings on the PC,
or start the app with <code>--web</code>, then open its link: Settings shows
it, and <code>stream-to-speaker.exe --web-link</code> prints it.</p>
</body></html>"#;

/// Pull an integer-valued query parameter from a request URL.
fn extract_query_int(url: &str, key: &str) -> Option<i64> {
    let q = url.split_once('?')?.1;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return v.parse::<i64>().ok();
            }
        }
    }
    None
}

// -----------------------------------------------------------------------------
// JSON replies
// -----------------------------------------------------------------------------

/// One row of `GET /api/speakers`. The field names and their order are the
/// API's wire format; `SpeakerInfo`'s other fields stay out of it.
#[derive(Serialize)]
struct ApiSpeaker<'a> {
    id: &'a str,
    name: &'a str,
    ip: &'a str,
    active: bool,
    manual: bool,
}

/// `GET /api/speakers`. `error` is present only when discovery is off.
#[derive(Serialize)]
struct SpeakerList<'a> {
    speakers: Vec<ApiSpeaker<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct ApiError<'a> {
    error: &'a str,
}

#[derive(Serialize)]
struct ApiOk {
    ok: bool,
}

#[derive(Serialize)]
struct LatencyOk {
    ok: bool,
    pending_frames: i64,
}

fn speaker_list(list: &[SpeakerInfo]) -> SpeakerList<'_> {
    SpeakerList {
        speakers: list
            .iter()
            .map(|sp| ApiSpeaker {
                id: &sp.id,
                name: &sp.friendly_name,
                ip: &sp.ip,
                active: sp.active,
                manual: sp.manual,
            })
            .collect(),
        error: None,
    }
}

/// What [`html_safe`] writes as `\u` escapes: `<` (it starts `</script`
/// and `<!--`), `>`, `&`, and U+2028 / U+2029 (line terminators inside a
/// JavaScript string in older engines). The set Go's encoding/json escapes
/// for the same reason.
const HTML_UNSAFE: [char; 5] = ['<', '>', '&', '\u{2028}', '\u{2029}'];

/// An API body as JSON text that is also safe inside an HTML `<script>`
/// element. Speaker names and ids come from devices on the network, so
/// they may hold any text; serde_json keeps them inside their strings, and
/// [`html_safe`] keeps them from ending a script element if this JSON is
/// ever embedded in a page.
fn to_json<T: Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_string(value) {
        Ok(s) => html_safe(s),
        // Our bodies are structs of strings, numbers and booleans, which
        // can't fail to serialise; this only keeps a panic out of a
        // `panic = "abort"` service.
        Err(_) => r#"{"error":"internal error"}"#.to_string(),
    }
}

/// Rewrites every [`HTML_UNSAFE`] character in JSON text as its
/// six-character `\uXXXX` escape. They can only occur inside string
/// literals in JSON, where the escape stands for the same character, so
/// every JSON parser reads the same value.
fn html_safe(json: String) -> String {
    if !json.contains(HTML_UNSAFE) {
        return json;
    }
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if HTML_UNSAFE.contains(&c) {
            // Built with format! from the code point: a hand-typed escape
            // for `<` is easy to end up as the character itself.
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn extract_json_string(body: &str, key: &str) -> Option<String> {
    // Forgiving extractor: looks for "key" : "value" pattern.
    let needle = format!("\"{}\"", key);
    let idx = body.find(&needle)?;
    let after_key = &body[idx + needle.len()..];
    let colon = after_key.find(':')?;
    let after_colon = &after_key[colon + 1..];
    let start = after_colon.find('"')? + 1;
    let rest = &after_colon[start..];
    let end = find_unescaped_quote(rest)?;
    Some(unescape_json_string(&rest[..end]))
}

fn find_unescaped_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn unescape_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        Some(ch) if hex.len() == 4 => out.push(ch),
                        _ => {
                            out.push_str("\\u");
                            out.push_str(&hex);
                        }
                    }
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// -----------------------------------------------------------------------------
// PCM stream body
// -----------------------------------------------------------------------------

/// How often an open stream re-asks the stream gate about its peer, so
/// one the gate stops admitting (streaming disabled, privacy mode turned
/// on, speaker switched) is cut within this long.
const GATE_RECHECK: Duration = Duration::from_secs(1);

/// `Read` adapter that pulls PCM frames from a crossbeam Receiver. Waits
/// up to 30 s for a frame; if none arrives it returns EOF, which closes
/// the stream.
struct StreamReader {
    samples: Option<Arc<crate::volume_sync::ReceiverAudio>>,
    rx: Receiver<PcmFrame>,
    /// Bytes not yet returned from the last received frame.
    leftover: Vec<u8>,
    /// Offset into `leftover` that has been served.
    leftover_pos: usize,
    /// The stream gate + this client's address; re-checked every
    /// [`GATE_RECHECK`]. `None` when the server has no gate (it then
    /// serves anyone).
    gate: Option<(StreamClientAllowedCallback, Peer)>,
    last_gate_check: std::time::Instant,
    /// Raw big-endian samples (L16) instead of the hub's little-endian WAV
    /// data.
    big_endian: bool,
    /// For the speaker that plays: its delay change, and its queue.
    speaker: Option<(crate::delay::catch_up::Listener, Arc<FetchQueue>)>,
    /// Anyone else's queue.
    queue: Option<Arc<FetchQueue>>,
    /// Frames the stream dropped for it, as last counted.
    dropped_seen: u64,
}

impl StreamReader {
    fn write_audio(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        // A GET and a WAV header alone do not establish delivery. Flush the first
        // captured frame through the socket before recording it for this session.
        if let Some(samples) = self.samples.clone().filter(|s| !s.has_delivered()) {
            let mut header = self.leftover.len();
            let mut buf = [0; 8192];
            loop {
                let n = self.read(&mut buf)?;
                if n == 0 { return Ok(()); }
                out.write_all(&buf[..n])?;
                if n > header {
                    out.flush()?;
                    samples.delivered();
                    break;
                }
                header -= n;
            }
        }
        std::io::copy(self, out).map(|_| ())
    }

    fn new(
        rx: Receiver<PcmFrame>,
        gate: Option<(StreamClientAllowedCallback, Peer)>,
        profile: StreamProfile,
    ) -> Self {
        Self {
            samples: None,
            rx,
            gate,
            last_gate_check: std::time::Instant::now(),
            // A WAV profile starts with a 44-byte RIFF/WAVE header so the
            // consumer (Sonos) sees a valid streaming WAV from byte 0.
            // swyh-rs does the same thing in audio/rwstream.rs.
            leftover: if profile.is_wav() { wav_header_streaming().to_vec() } else { Vec::new() },
            leftover_pos: 0,
            big_endian: !profile.is_wav(),
            speaker: None,
            queue: None,
            dropped_seen: 0,
        }
    }
}

/// Returns a 44-byte WAV/RIFF header configured for streaming "forever".
/// Field values match swyh-rs's create_wav_hdr (rwstream.rs) exactly:
///   - RIFF chunk size = u32::MAX = 0xFFFFFFFF
///   - data chunk size = u32::MAX - 36 = 0xFFFFFFDB  (36 = WAVE + fmt
///     header (8) + fmt payload (16) + data header (8))
/// Sonos parses these as "very large" without computing a finite length.
fn wav_header_streaming() -> [u8; 44] {
    let sample_rate: u32 = WIRE_SAMPLE_RATE;
    let channels:    u16 = WIRE_CHANNELS;
    let bits:        u16 = 16;
    let block_align: u16 = channels * (bits / 8);
    let byte_rate:   u32 = sample_rate * (block_align as u32);
    let riff_size:   u32 = u32::MAX;
    let data_size:   u32 = u32::MAX - 36;

    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());          // fmt chunk size
    h[20..22].copy_from_slice(&1u16.to_le_bytes());           // format = PCM
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&bits.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_size.to_le_bytes());
    h
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // A packet the delay change took whole leaves nothing to send: the
        // next one is taken.
        while self.leftover_pos >= self.leftover.len() {
            // Still allowed? EOF closes the connection if not.
            if let Some((cb, peer)) = &self.gate {
                if self.last_gate_check.elapsed() >= GATE_RECHECK {
                    self.last_gate_check = std::time::Instant::now();
                    if let Err(refusal) = cb(*peer, None, false) {
                        info!("stream: stopped serving {}: {}", peer, refusal.reason());
                        return Ok(0);
                    }
                }
            }
            // Need a new frame.  Wait up to 30 s; if nothing, signal EOF.
            let frame = WORKER_CANCEL.with(|cancel| crossbeam_channel::select! {
                recv(self.rx) -> frame => frame.ok(),
                recv(cancel.borrow()) -> _ => None,
                default(Duration::from_secs(30)) => None,
            });
            match frame {
                Some(frame) => {
                    self.leftover = (*frame.0).clone();
                    if let Some(samples) = &self.samples { samples.apply_le(&mut self.leftover); }
                    if let Some(queue) = &self.queue { queue.taken(frame.0.len() / 4); }
                    if let Some((listener, queue)) = self.speaker.as_mut() {
                        queue.taken(frame.0.len() / 4);
                        let dropped = queue.dropped_frames();
                        if dropped > self.dropped_seen {
                            debug!("stream: {} ms couldn't be queued for the speaker", crate::delay::frames_to_ms((dropped - self.dropped_seen) as i64));
                            listener.dropped(dropped - self.dropped_seen);
                            self.dropped_seen = dropped;
                        }
                        listener.edit(&mut self.leftover);
                    }
                    if self.big_endian {
                        // Frames hold whole 16-bit samples.
                        for sample in self.leftover.chunks_exact_mut(2) {
                            sample.swap(0, 1);
                        }
                    }
                    self.leftover_pos = 0;
                }
                None => return Ok(0),
            }
        }

        let available = self.leftover.len() - self.leftover_pos;
        let n = buf.len().min(available);
        buf[..n].copy_from_slice(&self.leftover[self.leftover_pos..self.leftover_pos + n]);
        self.leftover_pos += n;
        Ok(n)
    }
}

/// The test chime as a complete WAV file (the wire's format).
fn chime_wav() -> Vec<u8> {
    let data = samples_to_wav_le_bytes(&crate::app::chime_pcm(crate::WIRE_CHANNELS));
    let channels = crate::WIRE_CHANNELS as u32;
    let rate = crate::WIRE_SAMPLE_RATE;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * channels * 2).to_le_bytes());
    out.extend_from_slice(&((channels * 2) as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

/// Samples as WAV data: 16-bit little-endian, the byte order of a RIFF
/// file and of Windows' own `i16`. What the hub carries; the L16 profile
/// swaps each sample to network byte order as it serves it.
pub fn samples_to_wav_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    /// What this module writes to the log while the tests run, for tests
    /// of what a request leaves there. The tests share one process and one
    /// logger, so each picks out the lines its own requests caused.
    mod log_capture {
        use std::sync::{Mutex, Once};

        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        /// The lines logged at info or above (what a release build keeps).
        static INFO_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

        struct Capture;

        impl log::Log for Capture {
            fn enabled(&self, metadata: &log::Metadata) -> bool {
                metadata.target().starts_with("stream_to_speaker::http_server")
            }
            fn log(&self, record: &log::Record) {
                if self.enabled(record.metadata()) {
                    LINES.lock().unwrap().push(record.args().to_string());
                    if record.level() <= log::Level::Info {
                        INFO_LINES.lock().unwrap().push(record.args().to_string());
                    }
                }
            }
            fn flush(&self) {}
        }

        static CAPTURE: Capture = Capture;

        /// Capture from now on, at every level. A logger installed before
        /// this one would leave the tests looking at nothing, so that fails.
        pub(super) fn start() {
            static ONCE: Once = Once::new();
            ONCE.call_once(|| {
                log::set_logger(&CAPTURE).expect("no other logger in the tests");
                log::set_max_level(log::LevelFilter::Trace);
            });
        }

        pub(super) fn lines() -> Vec<String> {
            LINES.lock().unwrap().clone()
        }

        pub(super) fn info_lines() -> Vec<String> {
            INFO_LINES.lock().unwrap().clone()
        }
    }

    #[test]
    fn only_a_get_for_this_chime_counts_even_when_it_precedes_the_play_reply() {
        let (port, hub, _server) = minimal();
        *hub.chime.lock().unwrap() = Some(ChimeAttempt { level: None, muted: None, samples: Default::default(), gen: 17, speaker: crate::model::SpeakerId::new("kitchen"),
            evidence: ChimeEvidence::Unknown, fetched: false });
        for (method, play, expected) in [("HEAD", 17, false), ("GET", 16, false), ("GET", 17, true)] {
            let req = format!("{method} /chime.wav?play={play} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            assert!(exchange(port, req.as_bytes(), 256).starts_with("HTTP/1.1 200"));
            assert_eq!(hub.chime.lock().unwrap().as_ref().unwrap().fetched, expected);
        }
        hub.chime_evidence(17, ChimeEvidence::Play { accepted: Instant::now(), ip: IpAddr::from([192,0,2,10]) });
        assert!(hub.chime.lock().unwrap().as_ref().unwrap().fetched);
    }

    #[test]
    fn disconnect_clients_cuts_matching_http_peers_only() {
        let hub = StreamHub::new();
        let internal = hub.subscribe(); // e.g. an AirPlay sender
        let stranger = hub.subscribe_from("192.168.1.99".parse::<IpAddr>().unwrap());
        let speaker = hub.subscribe_from("192.168.1.50".parse::<IpAddr>().unwrap());
        assert_eq!(hub.subscriber_count(), 3);

        let cut = hub.disconnect_clients(|ip| ip.ip != "192.168.1.50".parse::<IpAddr>().unwrap());
        assert_eq!(cut, 1);
        assert_eq!(hub.subscriber_count(), 2);

        hub.publish(PcmFrame(Arc::new(vec![0u8; 4])));
        // The stranger's channel is dead — its reader sees EOF.
        assert!(matches!(
            stranger.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
        // The speaker and the internal consumer still get audio.
        assert!(speaker.try_recv().is_ok());
        assert!(internal.try_recv().is_ok());
    }

    // ---- pure helpers -------------------------------------------------

    fn policy() -> HostPolicy {
        fn local(ip: IpAddr) -> bool {
            ip == "192.168.1.10".parse::<IpAddr>().unwrap()
        }
        HostPolicy::new("0.0.0.0".parse().unwrap(), &["10.9.9.9".to_string()], local)
    }

    #[test]
    fn host_policy_accepts_own_addresses_and_rejects_foreign_names() {
        let p = policy();
        for ok in [
            "localhost", "LOCALHOST:5901", "127.0.0.1:5901", "[::1]:5901", "192.168.1.10:5901",
            "192.168.1.10", "10.9.9.9:5901", "[::ffff:192.168.1.10]:5901",
            "[::1%25eth0]:5901", "[::1%eth0]",
        ] {
            assert!(p.allows(Some(ok)), "{ok}");
        }
        assert!(p.allows(None));
        for bad in [
            "evil.example:5901", "evil.example", "192.168.1.99:5901", "0.0.0.0:5901",
            "localhost.evil.example", "127.0.0.1:abc", "[::1", "a:b:c",
        ] {
            assert!(!p.allows(Some(bad)), "{bad}");
        }
    }

    fn head(raw: &str) -> Result<Head, HeadErr> {
        let raw = raw.replace('\n', "\r\n");
        parse_head(raw.trim_end().as_bytes())
    }

    #[test]
    fn host_policy_accepts_this_machines_names() {
        let p = policy();
        for n in machine_names() {
            let n = n.trim().trim_end_matches('.');
            if !n.is_empty() {
                assert!(p.allows(Some(&format!("{}:5901", n.to_ascii_uppercase()))), "{n}");
                assert!(!p.allows(Some(&format!("{}.evil.example", n))), "{n}");
            }
        }
    }

    #[test]
    fn parse_head_framing() {
        let h = head("POST /api/select HTTP/1.1\nHost: x\nContent-Length: 12\n").unwrap();
        assert_eq!(h.body, BodyKind::Length(12));
        assert!(h.keep_alive());
        let h = head("NOTIFY /gena HTTP/1.1\nTransfer-Encoding: chunked\n").unwrap();
        assert_eq!(h.body, BodyKind::Chunked);
        let h = head("GET / HTTP/1.0\n").unwrap();
        assert!(!h.keep_alive());
        assert_eq!(head("GET / HTTP/1.1\nContent-Length: 1\nContent-Length: 2\n").unwrap_err(), HeadErr::Bad);
        assert_eq!(head("GET / HTTP/1.1\nContent-Length: 1\nTransfer-Encoding: chunked\n").unwrap_err(), HeadErr::Bad);
        assert_eq!(head("GET / HTTP/1.1\nContent-Length: -1\n").unwrap_err(), HeadErr::Bad);
        assert_eq!(head("GET / HTTP/1.1\nContent-Length: 99999999999999999999999\n").unwrap_err(), HeadErr::Bad);
        assert_eq!(head("GET / HTTP/1.1\nTransfer-Encoding: gzip\n").unwrap_err(), HeadErr::NotImplemented);
        assert_eq!(head("GET / HTTP/2.0\n").unwrap_err(), HeadErr::Version);
        assert_eq!(head("GET / HTTP/1.1\nX: a\n folded\n").unwrap_err(), HeadErr::Bad);
        assert_eq!(head("GET  / HTTP/1.1\n").unwrap_err(), HeadErr::Bad);
    }

    #[test]
    fn cross_site_checks() {
        let same = head("POST /api/resync HTTP/1.1\nHost: 192.168.1.10:5901\nOrigin: http://192.168.1.10:5901\nSec-Fetch-Site: same-origin\n").unwrap();
        assert_eq!(cross_site_refusal(&same), None);
        let tool = head("POST /api/resync HTTP/1.1\nHost: localhost:5901\n").unwrap();
        assert_eq!(cross_site_refusal(&tool), None);
        let evil = head("POST /api/resync HTTP/1.1\nHost: 192.168.1.10:5901\nOrigin: http://evil.example\n").unwrap();
        assert!(cross_site_refusal(&evil).is_some());
        let null = head("POST /api/resync HTTP/1.1\nHost: 192.168.1.10:5901\nOrigin: null\n").unwrap();
        assert!(cross_site_refusal(&null).is_some());
        let site = head("POST /api/resync HTTP/1.1\nHost: 192.168.1.10:5901\nSec-Fetch-Site: cross-site\n").unwrap();
        assert!(cross_site_refusal(&site).is_some());
        // An absolute-form target's authority is the request's host, here
        // as in the Host check.
        let absolute = head("POST http://192.168.1.10:5901/api/resync HTTP/1.1\nHost: other\nOrigin: http://192.168.1.10:5901\n").unwrap();
        assert_eq!(cross_site_refusal(&absolute), None);
        let absolute = head("POST http://other/api/resync HTTP/1.1\nHost: 192.168.1.10:5901\nOrigin: http://192.168.1.10:5901\n").unwrap();
        assert!(cross_site_refusal(&absolute).is_some());
        assert!(is_json_content_type(Some("application/json; charset=utf-8")));
        assert!(!is_json_content_type(Some("text/plain")));
        assert!(!is_json_content_type(None));
    }

    #[test]
    fn http_date_formats() {
        assert_eq!(http_date(UNIX_EPOCH), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            http_date(UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
            "Sun, 09 Sep 2001 01:46:40 GMT"
        );
        assert_eq!(
            http_date(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "Tue, 29 Feb 2000 00:00:00 GMT"
        );
    }

    /// A connected socket pair over loopback.
    fn socket_pair(listener: &TcpListener) -> (TcpStream, TcpStream) {
        let c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (s, _) = listener.accept().unwrap();
        (c, s)
    }

    /// Has the far end been shut down? (A live, quiet peer times out.)
    fn is_shut(c: &mut TcpStream) -> bool {
        c.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut b = [0u8; 1];
        match c.read(&mut b) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    }

    #[test]
    fn conn_limiter_evicts_within_budget_and_spares_the_speaker() {
        let l = Arc::new(ConnLimiter::default());
        let lst = TcpListener::bind("127.0.0.1:0").unwrap();
        let a: IpAddr = "192.168.1.99".parse().unwrap();
        let speaker: IpAddr = "192.168.1.50".parse().unwrap();

        let (mut sc, ss) = socket_pair(&lst);
        let _sp = l.admit(speaker, true, &ss).unwrap();
        // One host past its own budget displaces only its own oldest.
        let mut first = None;
        let mut permits = Vec::new();
        for i in 0..=MAX_CONNECTIONS_PER_PEER {
            let (c, s) = socket_pair(&lst);
            permits.push(l.admit(a, false, &s).unwrap());
            if i == 0 {
                first = Some(c);
            }
        }
        assert!(is_shut(first.as_mut().unwrap()));
        assert_eq!(l.count(), 2 + MAX_CONNECTIONS_PER_PEER);
        assert!(matches!(permits[0].cancel.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)));
        // Many hosts filling the shared budget never touch the speaker.
        for i in 0..MAX_CONNECTIONS + 8 {
            let (_c, s) = socket_pair(&lst);
            let ip = IpAddr::from([10, 0, (i / 200) as u8, (i % 200) as u8 + 1]);
            if let Some(permit) = l.admit(ip, false, &s) { permits.push(permit); }
        }
        assert_eq!(l.count(), 1 + MAX_CONNECTIONS + 8);
        let (_, s) = socket_pair(&lst);
        assert!(l.admit(a, false, &s).is_none());
        assert!(l.admit(speaker, true, &s).is_some());
        assert!(!is_shut(&mut sc));
    }

    #[test]
    fn eviction_wakes_a_worker_waiting_for_sound_and_counts_it_to_exit() {
        let limiter = Arc::new(ConnLimiter::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, socket) = socket_pair(&listener);
        let peer = IpAddr::from([192, 0, 2, 10]);
        let first = limiter.admit(peer, false, &socket).unwrap();
        let (waiting, started) = bounded(1);
        let (finished, stopped) = bounded(1);
        let (release, hold) = bounded(1);
        let worker = thread::spawn(move || first.serve(|| {
            let (_quiet, frames) = bounded(1);
            let mut reader = StreamReader::new(frames, None, StreamProfile::L16);
            waiting.send(()).unwrap();
            assert_eq!(reader.read(&mut [0u8]).unwrap(), 0);
            finished.send(()).unwrap();
            hold.recv().unwrap();
        }));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let peers: Vec<_> = (0..MAX_CONNECTIONS_PER_PEER)
            .map(|_| limiter.admit(peer, false, &socket).unwrap()).collect();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(limiter.count(), peers.len() + 1);
        assert!(limiter.admit(IpAddr::from([192, 0, 2, 20]), true, &socket).is_some());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(limiter.count(), peers.len());
    }

    // ---- live server --------------------------------------------------

    struct TestServer {
        address: SocketAddr,
        stopped: Arc<AtomicBool>,
        listener: Option<thread::JoinHandle<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            // Wake accept so the listening thread ends with this test.
            let _ = TcpStream::connect(self.address);
            if let Some(listener) = self.listener.take() {
                let _ = listener.join();
            }
        }
    }

    fn start(cfg: HttpServerConfig) -> (u16, TestServer) {
        let socket = TcpListener::bind(cfg.bind).unwrap();
        let address = socket.local_addr().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let stopping = stopped.clone();
        let listener = serve_on(socket, cfg, move || stopping.load(Ordering::Acquire)).unwrap();
        (address.port(), TestServer { address, stopped, listener: Some(listener) })
    }

    fn minimal() -> (u16, Arc<StreamHub>, TestServer) {
        let hub = StreamHub::new();
        let (port, server) = start(HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone()));
        (port, hub, server)
    }

    fn connect(port: u16) -> TcpStream {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    /// Send `req`, read until close or `n` bytes.
    fn exchange(port: u16, req: &[u8], n: usize) -> String {
        String::from_utf8_lossy(&exchange_raw(port, req, n)).to_string()
    }

    /// [`exchange`], returning the bytes as they arrived.
    fn exchange_raw(port: u16, req: &[u8], n: usize) -> Vec<u8> {
        let mut s = connect(port);
        s.write_all(req).unwrap();
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            match s.read(&mut buf[got..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => got += k,
            }
        }
        buf.truncate(got);
        buf
    }

    fn healthz(port: u16) -> String {
        exchange(port, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", 4096)
    }

    /// Connect to the server from a chosen loopback source address.
    fn connect_from(src: [u8; 4], port: u16) -> TcpStream {
        use socket2::{Domain, Socket, Type};
        let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        sock.bind(&SocketAddr::from((src, 0)).into()).unwrap();
        sock.connect(&SocketAddr::from(([127, 0, 0, 1], port)).into()).unwrap();
        let s: TcpStream = sock.into();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    #[test]
    fn stalled_stream_listeners_cannot_lock_out_the_speaker() {
        // When the system refuses the server a thread for a connection,
        // the server says so and closes the connection unanswered.
        log_capture::start();
        let refusals = || log_capture::lines().iter().filter(|l| l.starts_with("http: could not spawn connection thread")).count();
        let refused_before = refusals();
        let hub = StreamHub::new();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        let speaker: IpAddr = "127.0.0.1".parse().unwrap();
        cfg.speaker_peer = Some(Arc::new(move |ip| ip == Peer::from(speaker)));
        let (port, _server) = start(cfg);
        // The stream goes on throughout. Each frame notes how many
        // listeners had no room left for it in their queues.
        let no_room = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (h, n) = (hub.clone(), no_room.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let before = h.dropped_frames();
                h.publish(PcmFrame(Arc::new(vec![1u8; 4096])));
                n.store((h.dropped_frames() - before) as usize, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(2));
            }
        });
        // Many hosts open streams and never read them. (Loopback sources
        // are protected themselves; eviction of LAN hosts is covered by
        // the limiter test above.) Each takes a small window in small
        // segments, so it stalls after a few kilobytes and all of them
        // together hold little of the machine's memory.
        let open = |host: u8| {
            use socket2::{Domain, Socket, Type};
            let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            sock.set_recv_buffer_size(4096).unwrap();
            #[cfg(unix)]
            sock.set_mss(536).unwrap();
            sock.bind(&SocketAddr::from(([127, 0, 0, host], 0)).into()).unwrap();
            sock.connect(&SocketAddr::from(([127, 0, 0, 1], port)).into()).unwrap();
            let mut s: TcpStream = sock.into();
            s.write_all(b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
            (host, s)
        };
        let mut hogs = Vec::new();
        for host in 2..=12u8 {
            for _ in 0..MAX_CONNECTIONS_PER_PEER {
                hogs.push(open(host));
            }
        }
        // Closed without a word: the server never took the connection.
        let unanswered = |s: &TcpStream| {
            s.set_nonblocking(true).unwrap();
            let seen = s.peek(&mut [0u8; 1]);
            s.set_nonblocking(false).unwrap();
            match seen {
                Ok(n) => n == 0,
                Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
            }
        };
        // Nobody else asks before every listener has stalled: served,
        // with its socket full and its queue full. No fixed wait: on a
        // busy machine that comes later, never before.
        let mut opened_again = 0;
        let t = Instant::now();
        while hub.subscriber_count() != hogs.len() || no_room.load(Ordering::Relaxed) != hogs.len() {
            for hog in hogs.iter_mut() {
                if unanswered(&hog.1) {
                    *hog = open(hog.0);
                    opened_again += 1;
                }
            }
            assert!(
                t.elapsed() < STREAM_WRITE_TIMEOUT / 4,
                "{} of {} listeners served, {} stalled ({} threads refused)",
                hub.subscriber_count(),
                hogs.len(),
                no_room.load(Ordering::Relaxed),
                refusals() - refused_before
            );
            thread::sleep(Duration::from_millis(10));
        }
        // The speaker gets through, and so does a newcomer, on every path:
        // the stream's whole head.
        let probe = |src: [u8; 4], path: &str| {
            let mut s = connect_from(src, port);
            s.set_read_timeout(Some(STREAM_WRITE_TIMEOUT / 4)).unwrap();
            s.write_all(format!("HEAD {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).unwrap();
            let mut reply = Vec::new();
            let mut buf = [0u8; 512];
            while !reply.ends_with(b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => reply.extend_from_slice(&buf[..n]),
                }
            }
            String::from_utf8_lossy(&reply).into_owned()
        };
        for path in crate::stream_profile::ALL.map(|p| p.path()) {
            for src in [[127, 0, 0, 1], [127, 0, 0, 13]] {
                let reply = probe(src, path);
                let refused = refusals() - refused_before;
                assert!(reply.starts_with("HTTP/1.1 200"), "{src:?} {path}: {reply:?} ({refused} threads refused)");
            }
        }
        // Every listener stayed stalled while the two were answered, and a
        // listener was opened again only where the system had refused the
        // server its thread.
        assert_eq!(hub.subscriber_count(), hogs.len());
        assert_eq!(no_room.load(Ordering::Relaxed), hogs.len());
        let refused = refusals() - refused_before;
        assert!(opened_again <= refused, "{opened_again} listeners opened again, {refused} threads refused");
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn huge_content_length_is_refused_without_reading() {
        let (port, _hub, _server) = minimal();
        let r = exchange(
            port,
            b"NOTIFY /gena HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 99999999999999\r\n\r\n",
            4096,
        );
        assert!(r.starts_with("HTTP/1.1 412"), "{r}");
        let r = exchange(
            port,
            b"POST /nope HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 99999999999999\r\n\r\n",
            4096,
        );
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        assert!(r.contains("Connection: close"), "{r}");
        assert!(healthz(port).starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn stalled_clients_do_not_block_others() {
        let (port, hub, _server) = minimal();
        // Half a request head, and a body that never arrives.
        let mut a = connect(port);
        a.write_all(b"GET /stream.raw HTTP/1.1\r\nHo").unwrap();
        let mut b = connect(port);
        b.write_all(b"POST /api/select HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2000\r\n\r\n{").unwrap();
        let t = Instant::now();
        assert!(healthz(port).starts_with("HTTP/1.1 200"));
        assert!(t.elapsed() < Duration::from_secs(2));

        // The stream still starts promptly.
        let h = hub.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                h.publish(PcmFrame(Arc::new(vec![1u8; 64])));
                thread::sleep(Duration::from_millis(5));
            }
        });
        let r = exchange(port, b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1:5901\r\n\r\n", 220);
        stop.store(true, Ordering::Relaxed);
        assert!(r.starts_with("HTTP/1.1 200 OK\r\nDate: "), "{r}");
        assert!(r.contains(
            "\r\nServer: stream-to-speaker tiny-http\r\nContent-Type: audio/vnd.wave;codec=1\r\nTransferMode.dlna.org: Streaming\r\nContent-Length: 4294967294\r\n\r\nRIFF"
        ), "{r}");
        drop((a, b));
    }

    #[test]
    fn head_probe_then_get_on_one_connection() {
        let (port, hub, _server) = minimal();
        let mut s = connect(port);
        s.write_all(b"HEAD /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).unwrap();
        let r = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n") && r.ends_with("Content-Length: 0\r\n\r\n"), "{r}");
        assert!(!r.contains("Connection"), "{r}");
        hub.publish(PcmFrame(Arc::new(vec![0u8; 4])));
        s.write_all(b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK"));
    }

    #[test]
    fn revocation_between_admission_and_registration_sends_no_fresh_audio() {
        let hub = StreamHub::new();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        let (entered, wait) = bounded(1);
        let (resume, resume_rx) = bounded(1);
        cfg.stream_client_allowed = Some(Arc::new(move |_, _, _| {
            entered.send(()).unwrap();
            resume_rx.recv().unwrap();
            Ok(())
        }));
        let permitted = Arc::new(AtomicBool::new(true));
        let live = permitted.clone();
        cfg.stream_goes_on = Some(Arc::new(move |_, _, _| if live.load(Ordering::Acquire) { Ok(()) } else { Err(Refusal::NotGranted) }));
        let (port, _server) = start(cfg);
        let mut sock = connect(port);
        sock.write_all(b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        permitted.store(false, Ordering::Release);
        assert_eq!(hub.disconnect_clients(|_| true), 0);
        resume.send(()).unwrap();
        let stop = keep_publishing(&hub, b"fresh PCM".to_vec());
        let mut response = Vec::new();
        sock.read_to_end(&mut response).unwrap();
        stop.store(true, Ordering::Release);
        assert!(response.starts_with(b"HTTP/1.1 403"));
        assert!(!response.windows(9).any(|s| s == b"fresh PCM"));
        assert!(hub.listeners().is_empty());
    }

    #[test]
    fn an_open_stream_is_rechecked_by_its_own_callback() {
        // A request and the re-check of a stream that is already open ask
        // separately, so the app can note only a device that asked.
        let hub = StreamHub::new();
        let asked = Arc::new(AtomicU8::new(0));
        let open = Arc::new(AtomicBool::new(true));
        let (a, o) = (asked.clone(), open.clone());
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        cfg.stream_client_allowed = Some(Arc::new(move |_, _, _| {
            a.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }));
        cfg.stream_goes_on = Some(Arc::new(move |_, _, _| if o.load(Ordering::Acquire) { Ok(()) } else { Err(Refusal::NotGranted) }));
        let (port, _server) = start(cfg);
        let h = hub.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                h.publish(PcmFrame(Arc::new(vec![1u8; 256])));
                thread::sleep(Duration::from_millis(5));
            }
        });
        let mut s = connect(port);
        s.write_all(b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut buf = vec![0u8; 8192];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK"));
        open.store(false, Ordering::Release);
        let closed_at = Instant::now();
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => assert!(closed_at.elapsed() < Duration::from_secs(4), "still streaming"),
                Err(e) => panic!("stream didn't end: {e}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(asked.load(Ordering::Acquire), 1, "the request asked once; the open stream asked the other callback");
    }

    #[test]
    fn an_open_stream_ends_when_the_gate_closes() {
        // The gate closing for a listener — streaming disabled, say — ends
        // a stream already being served within about a second, and later
        // requests get a 403. Both, and the log, say which rule refused.
        log_capture::start();
        let hub = StreamHub::new();
        // 0: admitted; 1: streaming disabled; 2: privacy mode refuses.
        let state = Arc::new(AtomicU8::new(0));
        let gate = state.clone();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        cfg.stream_client_allowed = Some(Arc::new(move |_, _, _| match gate.load(Ordering::Acquire) {
            0 => Ok(()),
            1 => Err(Refusal::StreamingOff),
            _ => Err(Refusal::NotGranted),
        }));
        let (port, _server) = start(cfg);
        let h = hub.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                h.publish(PcmFrame(Arc::new(vec![1u8; 256])));
                thread::sleep(Duration::from_millis(5));
            }
        });
        let mut s = connect(port);
        s.write_all(b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut buf = vec![0u8; 8192];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK"));
        state.store(1, Ordering::Release);
        let closed_at = Instant::now();
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => assert!(closed_at.elapsed() < Duration::from_secs(4), "still streaming"),
                Err(e) => panic!("stream didn't end: {e}"),
            }
        }
        assert!(closed_at.elapsed() < Duration::from_millis(2500), "{:?}", closed_at.elapsed());
        let refused = |method: &str| {
            let r = exchange(
                port,
                format!("{method} /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
                4096,
            );
            assert!(r.starts_with("HTTP/1.1 403"), "{method}: {r}");
            r.split_once("\r\n\r\n").map(|(_, body)| body.to_string()).unwrap_or_default()
        };
        let streaming_off = "streaming is disabled on this PC";
        let privacy = "this device is not allowed to play the stream";
        assert_eq!(refused("HEAD"), "");
        assert_eq!(refused("GET"), format!("forbidden: {streaming_off}"));
        state.store(2, Ordering::Release);
        assert_eq!(refused("HEAD"), "");
        assert_eq!(refused("GET"), format!("forbidden: {privacy}"));
        stop.store(true, Ordering::Relaxed);
        let log = log_capture::lines();
        for line in [
            format!("stream: stopped serving 127.0.0.1: {streaming_off}"),
            format!("stream: refused HEAD /stream.raw from 127.0.0.1: {streaming_off}"),
            format!("stream: refused GET /stream.raw from 127.0.0.1: {streaming_off}"),
            format!("stream: refused GET /stream.raw from 127.0.0.1: {privacy}"),
        ] {
            assert!(log.contains(&line), "no {line:?} in {log:#?}");
        }
    }

    #[test]
    fn rebinding_host_is_refused() {
        let (port, _hub, _server) = minimal();
        let r = exchange(port, b"GET /stream.raw HTTP/1.1\r\nHost: evil.example:5901\r\n\r\n", 4096);
        assert!(r.starts_with("HTTP/1.1 421"), "{r}");
    }

    // ---- stream profiles ----------------------------------------------

    use crate::stream_profile::ALL as PROFILES;

    /// The profiles added beside the original `/stream.raw`.
    fn new_profiles() -> impl Iterator<Item = StreamProfile> {
        PROFILES.into_iter().filter(|p| *p != StreamProfile::Legacy)
    }

    /// A reply's head without its `Date` line, which changes by the second.
    fn head_without_date(reply: &[u8]) -> String {
        let at = reply.windows(4).position(|w| w == b"\r\n\r\n").expect("a complete head") + 4;
        String::from_utf8_lossy(&reply[..at]).split("\r\n").filter(|l| !l.starts_with("Date: ")).collect::<Vec<_>>().join("\r\n")
    }

    /// Publish frames until the returned flag is set.
    fn keep_publishing(hub: &Arc<StreamHub>, frame: Vec<u8>) -> Arc<AtomicBool> {
        let (h, stop) = (hub.clone(), Arc::new(AtomicBool::new(false)));
        let stop2 = stop.clone();
        thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                h.publish(PcmFrame(Arc::new(frame.clone())));
                thread::sleep(Duration::from_millis(5));
            }
        });
        stop
    }

    #[test]
    fn a_stalled_speaker_reader_keeps_the_newest_audio_when_its_queue_overflows() {
        let hub = StreamHub::new();
        let (rx, queue) = hub.subscribe_speaker("192.0.2.40".parse::<IpAddr>().unwrap());
        let reference = hub.subscribe();
        let catch_up = crate::delay::catch_up::CatchUp::new(Arc::new(std::sync::atomic::AtomicU32::new(4)));
        let mut reader = StreamReader::new(rx, None, StreamProfile::L16);
        reader.speaker = Some((catch_up.listener(), queue));
        for tag in 1..=320i16 {
            let frame = PcmFrame(Arc::new(tag.to_le_bytes().repeat(441 * 2)));
            hub.publish(frame.clone());
            assert_eq!(reference.try_recv().unwrap().0, frame.0);
        }
        let mut first_packet = [0; 441 * 4];
        reader.read_exact(&mut first_packet).unwrap();
        let resumed_at = i16::from_be_bytes([first_packet[0], first_packet[1]]);
        hub.publish(PcmFrame(Arc::new(321i16.to_le_bytes().repeat(441 * 2))));
        drop(hub);
        let mut bytes = first_packet.to_vec();
        reader.read_to_end(&mut bytes).unwrap();
        let mut tags = bytes.chunks_exact(4).map(|f| i16::from_be_bytes([f[0], f[1]]));
        assert_eq!(tags.next_back(), Some(321), "live input reaches the reader again");
        let before_live = tags.filter(|&tag| tag < 321).last();
        assert_eq!(before_live, Some(320), "reader resumed at {resumed_at} and jumped from {before_live:?} to 321");
    }

    /// Every reader of the stream that stalls until its queue is full, the
    /// speaker that plays (three seconds) and anyone else (128 packets),
    /// reads on with the newest audio its queue holds, and nothing is
    /// skipped after that.
    #[test]
    fn every_stalled_reader_reads_on_with_the_newest_audio_and_skips_nothing_after_it() {
        for of_speaker in [true, false] {
            let hub = StreamHub::new();
            let queue = FetchQueue::new(of_speaker);
            let peer: IpAddr = "192.0.2.40".parse().unwrap();
            let (rx, _) = hub.register(Some(peer.into()), Some(queue.clone()));
            let mut reader = StreamReader::new(rx, None, StreamProfile::L16);
            let held = if of_speaker {
                let catch_up = crate::delay::catch_up::CatchUp::new(Arc::new(std::sync::atomic::AtomicU32::new(4)));
                reader.speaker = Some((catch_up.listener(), queue));
                (SPEAKER_QUEUE_FRAMES / 441) as i16
            } else {
                reader.queue = Some(queue);
                QUEUE_PACKETS as i16
            };
            // Twenty 10 ms packets more than the queue holds, while nothing is read.
            for tag in 1..=held + 20 {
                hub.publish(PcmFrame(Arc::new(tag.to_le_bytes().repeat(441 * 2))));
            }
            assert_eq!(hub.subscriber_count(), 1);
            drop(hub);
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            let tags: Vec<i16> = bytes.chunks_exact(441 * 4).map(|p| i16::from_be_bytes([p[0], p[1]])).collect();
            assert_eq!(tags, (21..=held + 20).collect::<Vec<_>>(), "the speaker that plays: {of_speaker}");
        }
    }

    /// A fetch that ended is no longer fed, though the stream holds its
    /// queue's other end.
    #[test]
    fn a_fetch_that_ended_leaves_the_stream() {
        for of_speaker in [true, false] {
            let hub = StreamHub::new();
            let queue = FetchQueue::new(of_speaker);
            let peer: IpAddr = "192.0.2.40".parse().unwrap();
            let (rx, _) = hub.register(Some(peer.into()), Some(queue.clone()));
            hub.publish(PcmFrame(Arc::new(vec![0; 441 * 4])));
            assert_eq!(hub.subscriber_count(), 1);
            drop((rx, queue));
            hub.publish(PcmFrame(Arc::new(vec![0; 441 * 4])));
            assert_eq!(hub.subscriber_count(), 0, "the speaker that plays: {of_speaker}");
        }
    }

    #[test]
    fn a_speakers_fetch_queues_three_seconds_however_the_packets_are_cut() {
        let hub = StreamHub::new();
        let peer: IpAddr = "192.168.1.40".parse().unwrap();
        let (speaker, queue) = hub.subscribe_speaker(peer);
        let other = hub.subscribe_from("192.168.1.77".parse().unwrap());
        // 2 ms packets, as the driver hands them over, for four seconds.
        let packet = vec![1u8; 88 * 4];
        for _ in 0..2000 {
            hub.publish(PcmFrame(Arc::new(packet.clone())));
        }
        let held = SPEAKER_QUEUE_FRAMES / 88;
        assert_eq!(speaker.len(), held);
        assert_eq!(queue.dropped_frames(), (2000 - held) as u64 * 88);
        // Anyone else keeps the queue of 128 packets.
        assert_eq!(other.len(), 128);
        // What the speaker takes makes room again.
        let mut taken = 0;
        while let Ok(f) = speaker.try_recv() {
            queue.taken(f.0.len() / 4);
            taken += 1;
            if taken == 10 {
                break;
            }
        }
        hub.publish(PcmFrame(Arc::new(packet.clone())));
        assert_eq!(speaker.len(), held - 10 + 1);
    }

    #[test]
    fn the_speaker_gets_its_delay_change_and_anyone_else_the_stream_as_it_is() {
        use crate::delay::catch_up::CatchUp;
        let hub = StreamHub::new();
        let catch_up = CatchUp::new(Arc::new(std::sync::atomic::AtomicU32::new(4)));
        // 1 ms removed: 44 frames, the 4 quietest of each of the first 11
        // packets (the packets below rise, so those are their first 4).
        catch_up.begin_session(-1);
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        cfg.speaker_peer = Some(Arc::new(|ip: Peer| ip.ip == IpAddr::from([127, 0, 0, 2])));
        cfg.catch_up = Some(catch_up.clone());
        let (port, _server) = start(cfg);
        let request = b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let mut speaker = connect_from([127, 0, 0, 2], port);
        speaker.write_all(request).unwrap();
        let mut other = connect_from([127, 0, 0, 3], port);
        other.write_all(request).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while hub.subscriber_count() < 2 {
            assert!(Instant::now() < end, "never subscribed");
            thread::sleep(Duration::from_millis(1));
        }
        // 20 packets of 441 frames whose frames are all different.
        let packets: Vec<Vec<u8>> = (0..20u16)
            .map(|p| (0..441u16).flat_map(|f| {
                let v = (100 + p * 441 + f) as i16;
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            }).collect())
            .collect();
        for p in &packets {
            hub.publish(PcmFrame(Arc::new(p.clone())));
        }
        // The first `n` bytes of audio after the head and the WAV header.
        let audio = |s: &mut TcpStream, n: usize| {
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            let mut start = None;
            while start.is_none_or(|at| got.len() < at + n) {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => got.extend_from_slice(&buf[..k]),
                }
                if start.is_none() {
                    start = got.windows(4).position(|w| w == b"\r\n\r\n").map(|at| at + 4 + 44);
                }
            }
            got.split_off(start.expect("a head"))
        };
        let whole: Vec<u8> = packets.concat();
        let edited: Vec<u8> =
            packets.iter().enumerate().flat_map(|(i, p)| if i < 11 { p[4 * 4..].to_vec() } else { p.clone() }).collect();
        assert_eq!(audio(&mut other, whole.len()), whole);
        assert_eq!(audio(&mut speaker, edited.len()), edited);
        assert_eq!(catch_up.ms_to_go(), 0);
    }

    #[test]
    fn samples_become_little_endian_wav_data() {
        assert_eq!(samples_to_wav_le_bytes(&[0x0102, -2, 0]), [0x02, 0x01, 0xFE, 0xFF, 0, 0]);
    }

    #[test]
    fn every_profile_is_served_at_its_path_with_its_type_on_head_and_get_alike() {
        let (port, hub, _server) = minimal();
        let stop = keep_publishing(&hub, vec![1, 2, 3, 4]);
        for p in new_profiles() {
            let want = format!(
                "HTTP/1.1 200 OK\r\nServer: stream-to-speaker tiny-http\r\nContent-Type: {}\r\n\
                 TransferMode.dlna.org: Streaming\r\nContent-Length: 4294967294\r\n\r\n",
                p.content_type()
            );
            let head = exchange_raw(port, format!("HEAD {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n", p.path()).as_bytes(), 4096);
            assert_eq!(head_without_date(&head), want, "HEAD {p:?}");
            assert!(head.ends_with(b"\r\n\r\n"), "HEAD {p:?} has a body");
            let get = exchange_raw(port, format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", p.path()).as_bytes(), 1024);
            assert_eq!(head_without_date(&get), want, "GET {p:?}");
            let body = &get[get.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..];
            if p.is_wav() {
                assert_eq!(&body[..44], &wav_header_streaming()[..], "{p:?}");
                assert_eq!(&body[44..48], &[1, 2, 3, 4], "{p:?}");
            } else {
                // RFC 2586: network byte order, no header.
                assert_eq!(&body[..8], &[2, 1, 4, 3, 2, 1, 4, 3], "{p:?}");
            }
        }
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn every_stream_path_passes_the_same_host_check_and_gate() {
        log_capture::start();
        let hub = StreamHub::new();
        let open = Arc::new(AtomicBool::new(true));
        let gate = open.clone();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub.clone());
        cfg.stream_client_allowed =
            Some(Arc::new(move |_, _, _| if gate.load(Ordering::Acquire) { Ok(()) } else { Err(Refusal::NotGranted) }));
        let (port, _server) = start(cfg);
        let stop = keep_publishing(&hub, vec![0; 256]);
        // Streams already open on every path, cut together when the gate closes.
        let mut streams = Vec::new();
        for p in PROFILES {
            let r = exchange(port, format!("GET {} HTTP/1.1\r\nHost: evil.example:5901\r\n\r\n", p.path()).as_bytes(), 4096);
            assert!(r.starts_with("HTTP/1.1 421"), "{p:?}: {r}");
            let mut s = connect(port);
            s.write_all(format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", p.path()).as_bytes()).unwrap();
            let mut buf = [0u8; 512];
            let n = s.read(&mut buf).unwrap();
            assert!(buf[..n].starts_with(b"HTTP/1.1 200 OK"), "{p:?}");
            streams.push((p, s));
        }
        open.store(false, Ordering::Release);
        let closed_at = Instant::now();
        // Cut by the once-a-second recheck; ten times that is the margin.
        for (p, mut s) in streams {
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = vec![0u8; 8192];
            loop {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => assert!(closed_at.elapsed() < GATE_RECHECK * 10, "{p:?} still streaming"),
                    Err(e) => panic!("{p:?}: stream didn't end: {e}"),
                }
            }
        }
        assert!(closed_at.elapsed() < GATE_RECHECK * 10, "{:?}", closed_at.elapsed());
        let refused = "this device is not allowed to play the stream";
        for p in PROFILES {
            for method in ["HEAD", "GET"] {
                let r = exchange(port, format!("{method} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n", p.path()).as_bytes(), 4096);
                assert!(r.starts_with("HTTP/1.1 403"), "{method} {p:?}: {r}");
            }
        }
        stop.store(true, Ordering::Relaxed);
        let log = log_capture::lines();
        for p in PROFILES {
            let line = format!("stream: refused GET {} from 127.0.0.1: {refused}", p.path());
            assert!(log.contains(&line), "no {line:?} in {log:#?}");
        }
    }

    #[test]
    fn a_speakers_stream_fetch_is_seen_by_whoever_waits_for_it() {
        let (port, hub, _server) = minimal();
        let speaker: IpAddr = "127.0.0.1".parse().unwrap();
        let since = Instant::now();
        let wav = StreamProfile::Wav;
        // Nothing fetched yet: the wait ends at its timeout.
        assert!(hub.wait_for_fetch(&[speaker], wav, since, Duration::from_millis(100)).is_none());
        let waiter = {
            let hub = hub.clone();
            thread::spawn(move || hub.wait_for_fetch(&[speaker], wav, since, Duration::from_secs(10)))
        };
        // A HEAD is a probe, not a fetch.
        let _ = exchange(port, b"HEAD /wav/stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n", 4096);
        let mut s = connect(port);
        s.write_all(b"GET /wav/stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let fetch = waiter.join().unwrap().expect("the GET was seen");
        assert_eq!((fetch.peer, fetch.profile), (speaker, StreamProfile::Wav));
        assert!(fetch.at >= since);
        // Another address's fetches are not this speaker's, another
        // profile's not this one's, and earlier ones not later ones.
        assert!(hub.wait_for_fetch(&["192.168.1.50".parse().unwrap()], wav, since, Duration::from_millis(100)).is_none());
        assert!(hub.wait_for_fetch(&[speaker], StreamProfile::Legacy, since, Duration::from_millis(100)).is_none());
        assert!(hub.wait_for_fetch(&[speaker], wav, Instant::now(), Duration::from_millis(100)).is_none());
        drop(s);
    }

    // ---- request forms a server must accept ----------------------------

    #[test]
    fn an_absolute_form_target_is_served_when_its_authority_is_ours() {
        let (port, hub, _server) = minimal();
        let r = exchange(port, format!("GET http://127.0.0.1:{port}/healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(), 4096);
        assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("ok"), "{r}");
        // The target's authority is what counts (RFC 9112 3.2.2), whatever Host says.
        let r = exchange(port, b"GET HTTP://Evil.Example:5901/healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n", 4096);
        assert!(r.starts_with("HTTP/1.1 421"), "{r}");
        let r = exchange(port, b"GET http://localhost/healthz?x=1 HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n", 4096);
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        // A stream, too.
        let stop = keep_publishing(&hub, vec![1, 2, 3, 4]);
        let r = exchange_raw(port, format!("GET http://127.0.0.1:{port}/wav/stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(), 600);
        stop.store(true, Ordering::Relaxed);
        assert!(head_without_date(&r).contains("Content-Type: audio/wav\r\n"), "{}", String::from_utf8_lossy(&r));
        // Not a URL: still refused.
        for target in ["http://", "http:///healthz", "ftp://127.0.0.1/healthz", "healthz"] {
            let r = exchange(port, format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(), 4096);
            assert!(r.starts_with("HTTP/1.1 400"), "{target}: {r}");
        }
    }

    #[test]
    fn header_values_need_not_be_utf8() {
        let (port, _hub, _server) = minimal();
        let mut req = b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: Caf\xe9 Renderer/1.0\r\nConnection: close\r\n\r\n".to_vec();
        let r = String::from_utf8_lossy(&exchange_raw(port, &req, 4096)).into_owned();
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        // Names and the request line stay ASCII.
        req = b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nUs\xe9r: x\r\n\r\n".to_vec();
        assert!(String::from_utf8_lossy(&exchange_raw(port, &req, 4096)).starts_with("HTTP/1.1 400"));
        req = b"GET /h\xe9althz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec();
        assert!(String::from_utf8_lossy(&exchange_raw(port, &req, 4096)).starts_with("HTTP/1.1 400"));
        // Control characters in a value are still refused.
        req = b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nX: a\x01b\r\n\r\n".to_vec();
        assert!(String::from_utf8_lossy(&exchange_raw(port, &req, 4096)).starts_with("HTTP/1.1 400"));
        let h = head("GET / HTTP/1.1\nX: Caf\u{e9}\n").unwrap();
        assert_eq!(h.header("x"), Some("Caf\u{e9}"));
    }

    #[test]
    fn a_range_value_with_a_character_across_its_unit_is_just_another_range() {
        // Eight bytes long, with a character straddling byte 6: a UTF-8
        // "é", and an invalid byte read as U+FFFD (three bytes).
        let (port, hub, _server) = minimal();
        let stop = keep_publishing(&hub, vec![1, 2, 3, 4]);
        for range in [&b"12345\xc3\xa9x"[..], &b"1234\xffx"[..]] {
            for method in ["HEAD", "GET"] {
                let mut req = format!("{method} /wav/stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nRange: ").into_bytes();
                req.extend_from_slice(range);
                req.extend_from_slice(b"\r\n\r\n");
                let r = exchange_raw(port, &req, 300);
                assert!(r.starts_with(b"HTTP/1.1 200 OK\r\n"), "{method} {range:?}: {}", String::from_utf8_lossy(&r));
            }
        }
        stop.store(true, Ordering::Relaxed);
        assert!(healthz(port).starts_with("HTTP/1.1 200"));
        for value in ["12345\u{e9}x", "1234\u{fffd}x", "bytes=\u{e9}", "\u{e9}\u{e9}\u{e9}\u{e9}"] {
            let h = head(&format!("GET /wav/stream.wav HTTP/1.1\nRange: {value}\n")).unwrap();
            assert!(!from_start(&h, StreamProfile::Wav), "{value:?}");
        }
    }

    #[test]
    fn a_request_the_speaker_sends_that_is_refused_is_logged_where_it_is_seen() {
        log_capture::start();
        let hub = StreamHub::new();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub);
        let speaker: IpAddr = "127.0.0.1".parse().unwrap();
        cfg.speaker_peer = Some(Arc::new(move |ip| ip == Peer::from(speaker)));
        let (port, _server) = start(cfg);
        let bad = b"GET  /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let mut s = connect(port);
        s.write_all(bad).unwrap();
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 400"));
        let mut other = connect_from([127, 0, 0, 22], port);
        other.write_all(bad).unwrap();
        let n = other.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 400"));
        let info = log_capture::info_lines();
        assert!(info.contains(&"http: refused a request from the speaker at 127.0.0.1: 400".to_string()), "{info:#?}");
        // Anyone else's stays at debug.
        assert!(!info.iter().any(|l| l.contains("127.0.0.22")), "{info:#?}");
        assert!(log_capture::lines().iter().any(|l| l.starts_with("http: bad request from 127.0.0.22:")));
    }

    #[test]
    fn a_range_from_the_start_gets_206_on_the_new_paths_only() {
        let (port, hub, _server) = minimal();
        let stop = keep_publishing(&hub, vec![1, 2, 3, 4]);
        for p in new_profiles() {
            for method in ["HEAD", "GET"] {
                let r = exchange_raw(port, format!("{method} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n", p.path()).as_bytes(), 600);
                assert_eq!(
                    head_without_date(&r),
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nServer: stream-to-speaker tiny-http\r\nContent-Type: {}\r\n\
                         TransferMode.dlna.org: Streaming\r\nContent-Range: bytes 0-4294967293/4294967294\r\n\
                         Content-Length: 4294967294\r\n\r\n",
                        p.content_type()
                    ),
                    "{method} {p:?}"
                );
            }
            // Any other range: the whole stream, as before.
            for range in ["bytes=10-", "bytes=0-99", "bytes=-5", "items=0-"] {
                let r = exchange_raw(port, format!("HEAD {} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: {range}\r\nConnection: close\r\n\r\n", p.path()).as_bytes(), 600);
                assert!(r.starts_with(b"HTTP/1.1 200 OK\r\n"), "{range} {p:?}");
            }
        }
        // The original stream answers as it always has.
        let r = exchange_raw(port, b"GET /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-\r\n\r\n", 600);
        let head = head_without_date(&r);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n") && !head.contains("Content-Range"), "{head}");
        let r = exchange_raw(port, b"HEAD /stream.raw HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n", 600);
        assert!(head_without_date(&r).ends_with("Content-Length: 0\r\n\r\n"));
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn notify_requires_live_subscription_from_its_publisher() {
        let hub = StreamHub::new();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub);
        cfg.gena_callback = Some(Arc::new(move |_p: &str, body: &str| {
            seen2.lock().unwrap().push(body.to_string());
        }));
        let (port, _server) = start(cfg);
        let reg = gena::registry();
        let token = reg.begin_subscribe(vec!["127.0.0.1".parse().unwrap()]);
        reg.finish_subscribe(token, Some(("uuid:test-http-notify", std::time::Instant::now() + std::time::Duration::from_secs(60))));
        let token = reg.begin_subscribe(vec!["192.0.2.7".parse().unwrap()]);
        reg.finish_subscribe(token, Some(("uuid:test-http-elsewhere", std::time::Instant::now() + std::time::Duration::from_secs(60))));

        let send = |sid: &str, body: &str| {
            exchange(
                port,
                format!(
                    "NOTIFY /gena HTTP/1.1\r\nHost: 127.0.0.1\r\nSID: {sid}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
                4096,
            )
        };
        assert!(send("uuid:test-http-notify", "<a/>").starts_with("HTTP/1.1 200"));
        let token = reg.begin_subscribe(vec!["127.0.0.1".parse().unwrap()]);
        reg.finish_subscribe(token, Some(("uuid:expired", Instant::now())));
        assert!(send("uuid:expired", "<expired/>").starts_with("HTTP/1.1 412"));
        reg.remove("uuid:expired");
        assert!(send("uuid:forged", "<b/>").starts_with("HTTP/1.1 412"));
        // Right SID, wrong source address.
        assert!(send("uuid:test-http-elsewhere", "<c/>").starts_with("HTTP/1.1 412"));
        // Chunked body from the right publisher.
        let r = exchange(
            port,
            b"NOTIFY /gena HTTP/1.1\r\nHost: 127.0.0.1\r\nSID: uuid:test-http-notify\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n<d/\r\n1\r\n>\r\n0\r\n\r\n",
            4096,
        );
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert_eq!(*seen.lock().unwrap(), vec!["<a/>".to_string(), "<d/>".to_string()]);
        reg.remove("uuid:test-http-notify");
        assert!(send("uuid:test-http-notify", "<e/>").starts_with("HTTP/1.1 412"));
    }

    /// The web UI's key in the API tests.
    const KEY: &str = "0123456789abcdef0123456789abcdef";

    const SCRIPT_KEY: &str = "123456789abcdef0123456789abcdef0";

    fn auth() -> String {
        format!("Authorization: Bearer {SCRIPT_KEY}\r\n")
    }

    struct ApiServer {
        _server: TestServer,
        port: u16,
        picked: Arc<Mutex<Vec<String>>>,
        resyncs: Arc<Mutex<u32>>,
        access: Arc<WebAccess>,
        remote: Arc<FakeRemote>,
    }

    /// The app as the phone page's routes see it: a sample's status, and
    /// what was asked of it.
    #[derive(Default)]
    struct FakeRemote {
        asked: Mutex<Vec<String>>,
        /// The ids switched to, as the select callback keeps them.
        picked: Arc<Mutex<Vec<String>>>,
        refuse: Mutex<Option<Declined>>,
    }

    impl FakeRemote {
        fn answer(&self, asked: String) -> Result<(), Declined> {
            self.asked.lock().unwrap().push(asked);
            self.refuse.lock().unwrap().clone().map_or(Ok(()), Err)
        }
    }

    impl Remote for FakeRemote {
        fn status(&self) -> Option<crate::model::phone::Status> {
            let sample = crate::model::samples::named("kitchen-playing");
            Some(crate::model::phone::status(&crate::model::view::view(sample, None, false, 7)))
        }
        fn select(&self, id: &str, _from_phone: bool) -> Result<(), Declined> {
            let answer = self.refuse.lock().unwrap().clone().map_or(Ok(()), Err);
            if answer.is_ok() {
                self.picked.lock().unwrap().push(id.to_string());
            }
            answer
        }
        fn volume(&self, place: Option<&str>, level: Option<u8>, muted: Option<bool>) -> Result<(), Declined> {
            self.answer(format!("volume {place:?} {level:?} {muted:?}"))
        }
        fn delay(&self, speaker: Option<&str>, _connection: Option<&str>, ask: DelayAsk) -> Result<(), Declined> {
            self.answer(format!("delay {speaker:?} {ask:?}"))
        }
        fn act(&self, act: &str, phone: bool) -> Result<(), Declined> {
            self.answer(if phone { format!("act {act}") } else { format!("script act {act}") })
        }
    }

    #[test]
    fn first_requests_on_a_moved_port_refuse_old_keys_even_if_saving_fails() {
        use crate::app::App;
        use crate::settings::{real::AppSettings, SettingsPort};
        use crate::user_config::UserConfig;
        let mut saved = UserConfig::unsaveable();
        let script = "ffeeddccbbaa99887766554433221100";
        saved.phone_enabled = true;
        saved.web_secret = Some(KEY.into());
        saved.scripts_enabled = true;
        saved.scripts_key = Some(script.into());
        saved.stream_port = Some(1);
        let app = App::with_settings(App::test_config(), saved, None, None);
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), app.hub.clone());
        cfg.web_access = Some(app.web_access.clone());
        let mut queued = Vec::new();
        start_stream_server_with(cfg, |listening| {
            for (path, auth) in [(format!("/r/{KEY}/"), String::new()), ("/api/speakers".into(), format!("Authorization: Bearer {script}\r\n"))] {
                let mut client = connect(listening.port);
                write!(client, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}\r\n")?;
                client.set_read_timeout(Some(Duration::from_millis(100)))?;
                let err = client.peek(&mut [0]).expect_err("a request was served before the keys changed");
                assert!(matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
                client.set_read_timeout(Some(Duration::from_secs(5)))?;
                queued.push(client);
            }
            app.stream_server_started(listening)
        }).unwrap();
        for mut client in queued {
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        }
        let privacy = AppSettings::new(app.clone()).privacy();
        assert!(privacy.phone.unwrap().moved.unwrap().contains("But the new link couldn’t be saved: after a restart, the old link could work again."));
        assert!(privacy.api.unwrap().moved.unwrap().contains("But the new key couldn’t be saved: after a restart, the old key could work again."));
        let key = app.web_access.secret_hex().unwrap();
        assert!(get(app.stream_port(), &format!("/r/{key}/"), "").starts_with("HTTP/1.1 200"));
    }

    fn api_server() -> ApiServer {
        let hub = StreamHub::new();
        let picked = Arc::new(Mutex::new(Vec::new()));
        let picked2 = picked.clone();
        let resyncs = Arc::new(Mutex::new(0));
        let resyncs2 = resyncs.clone();
        let access = WebAccess::with_secret(crate::web_access::WebSecret::parse(KEY).unwrap());
        access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), hub);
        cfg.speaker_list = Some(Arc::new(|| {
            vec![SpeakerInfo {
                id: "uuid:x');alert(1);//\"><script>alert(2)</script>".into(),
                friendly_name: "<img src=x onerror=alert(3)>".into(),
                ip: "192.168.1.50".into(),
                active: true,
                note: None,
                manual: false,
                hidden: false,
            }]
        }));
        cfg.speaker_select = Some(Arc::new(move |id: &str| {
            picked2.lock().unwrap().push(id.to_string());
            Ok(())
        }));
        cfg.resync = Some(Arc::new(move || {
            *resyncs2.lock().unwrap() += 1;
            Ok(())
        }));
        cfg.latency_adjust = Some(Arc::new(|ms| Ok(ms as i64 * 10)));
        // Switches go to the app behind the phone page, which keeps them
        // where the callback would.
        let remote = Arc::new(FakeRemote { picked: picked.clone(), ..Default::default() });
        cfg.remote = Some(remote.clone());
        cfg.web_access = Some(access.clone());
        let (port, server) = start(cfg);
        ApiServer { port, _server: server, picked, resyncs, access, remote }
    }

    /// A `POST` of `body` to `path` with the key, as the phone page sends it.
    fn post_json(port: u16, path: &str, body: &str) -> String {
        exchange(
            port,
            format!(
                "POST {path} HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n{}\
                 Content-Type: application/json\r\nContent-Length: {}\r\nOrigin: http://localhost:5901\r\n\
                 Sec-Fetch-Site: same-origin\r\n\r\n{body}",
                auth(),
                body.len()
            )
            .as_bytes(),
            65536,
        )
    }

    fn json_of(reply: &str) -> serde_json::Value {
        serde_json::from_str(reply.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }

    fn get(port: u16, path: &str, extra: &str) -> String {
        exchange(
            port,
            format!("GET {path} HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n{extra}\r\n").as_bytes(),
            65536,
        )
    }

    fn header<'a>(reply: &'a str, name: &str) -> Option<&'a str> {
        let head = reply.split("\r\n\r\n").next()?;
        head.split("\r\n").find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    #[test]
    fn status_page_has_csp_and_no_inline_code() {
        let srv = api_server();
        let r = get(srv.port, &format!("/r/{KEY}/"), "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("Content-Security-Policy: default-src 'none'; script-src 'self'"), "{r}");
        // No inline handler (` onclick=`, ` oninput=`…) anywhere.
        let handler = r.match_indices(" on").any(|(at, _)| {
            let rest = &r[at + 3..];
            let name_len = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
            name_len > 0 && rest[name_len..].starts_with('=')
        });
        assert!(!handler, "an inline handler: {r}");
        assert!(!r.contains("<script>"));
        assert!(!r.contains("<img"));
        // Nothing from the network is in the page itself: its script asks
        // for it and draws it as text.
        assert!(!r.contains("uuid:x") && !r.contains("onerror"), "{r}");
        // Its script is addressed relative to the page, under the link.
        assert!(r.contains("<script src=\"app.js\" defer>"), "{r}");
        let js = get(srv.port, &format!("/r/{KEY}/app.js"), "");
        assert!(js.contains("application/javascript"), "{js}");
        assert!(js.contains("'Authorization': 'Bearer ' + key"), "{js}");
        for unsafe_sink in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "alert(", "location.reload"] {
            assert!(!js.contains(unsafe_sink), "the page's script uses {unsafe_sink}");
        }
    }

    #[test]
    fn the_phone_page_carries_the_words_it_needs_when_the_app_cant_be_asked() {
        let page = phone_page(crate::model::Lang::English, "DESK<TOP>-7Q", true);
        assert!(page.starts_with("<!doctype html>\n<html lang=\"en\">"), "{page}");
        assert!(page.contains("data-cant-reach=\"Can’t reach DESK&lt;TOP&gt;-7Q. Last update {time}.\""), "{page}");
        assert!(page.contains("data-try-again=\"Try DESK&lt;TOP&gt;-7Q again\""), "{page}");
        assert!(page.contains("data-link-gone=\"This link no longer works."), "{page}");
        // With a link that loads the page again (a page from before an
        // update has an older script).
        assert!(page.contains(r#"<a id="reload" class="reload" href="./"></a>"#) && page.contains("data-reload=\"Reload\""), "{page}");
        assert!(page.contains("data-close=\"Close\""), "{page}");
        assert!(page.contains("<footer>Stream To Speaker · DESK&lt;TOP&gt;-7Q</footer>"), "{page}");
        assert!(page.contains(r#"role="status"><p>Connecting to DESK&lt;TOP&gt;-7Q…</p>"#));
        for slot in ["{connecting}", "{lang}", "{title}", "{words}", "{footer}"] {
            assert!(!page.contains(slot), "{slot} left unfilled");
        }
        // The script reads every word the page gives it.
        for word in ["cantReach", "cantReachYet", "noAnswer", "actionFailed", "waiting", "tryAgain", "linkGone", "reload", "close"] {
            assert!(STATUS_PAGE_JS.contains(&format!("words.{word}")), "{word}");
        }
    }

    #[test]
    fn the_page_keeps_itself_current_in_place_and_says_when_it_cant() {
        let js = STATUS_PAGE_JS;
        // It asks the app what to show about once a second, instead of
        // loading the page again.
        assert!(js.contains("call('GET', '/phone/status'") && js.contains("setTimeout(poll, failures >= 2 ? 3000 : 1000)"), "{js}");
        // A link that was replaced, or phone control turned off: said, and
        // asked again slowly, as either can end.
        assert!(js.contains("r.status === 401 || r.status === 404") && js.contains("showGone()"), "{js}");
        assert!(js.contains("setTimeout(poll, GONE_RETRY_MS)") && js.contains("const GONE_RETRY_MS = 30000;"), "{js}");
        // The PC out of reach: said, with the controls frozen.
        assert!(js.contains("$('controls').disabled = on"), "{js}");
        // A refused tap shows the app's words in the page.
        assert!(js.contains("(await r.json()).error") && js.contains("showError(text)"), "{js}");
        // Taps go to the phone controls.
        for route in ["'/phone/select'", "'/phone/volume'", "'/phone/delay'", "'/phone/act'"] {
            assert!(js.contains(route), "{route}");
        }
    }

    #[test]
    fn the_status_route_gives_the_panel_on_a_phone() {
        let srv = api_server();
        let r = get(srv.port, "/api/status", &auth());
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert_eq!(header(&r, "Cache-Control"), Some("no-store"), "{r}");
        let doc = json_of(&r);
        assert_eq!(doc["version"], 7);
        assert_eq!(doc["place"]["name"], "Kitchen");
        assert_eq!(doc["places"][0]["id"], "pc-output:Speakers");
        assert_eq!(doc["delay"]["columns"][0]["buttons"][1]["label"], "25 ms less delay");
        // Without the app behind it: unavailable, not an empty page.
        let access = WebAccess::with_secret(crate::web_access::WebSecret::parse(KEY).unwrap());
        access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), StreamHub::new());
        cfg.web_access = Some(access);
        let (port, _server) = start(cfg);
        assert!(get(port, "/api/status", &auth()).starts_with("HTTP/1.1 503"));
    }

    #[test]
    fn the_volume_and_delay_routes_pass_on_what_they_were_asked() {
        let srv = api_server();
        for (path, body) in [
            ("/api/volume", r#"{"place":"this-pc","level":40}"#),
            ("/api/volume", r#"{"muted":true}"#),
            ("/api/delay", r#"{"speaker":"kitchen","remove_ms":25}"#),
            ("/api/delay", r#"{"add_ms":100}"#),
            ("/api/delay", r#"{"delay_ms":180}"#),
            ("/api/delay", r#"{"speaker":"kitchen","use_default":true}"#),
            ("/api/act", r#"{"act":"0123456789abcdef"}"#),
        ] {
            let r = post_json(srv.port, path, body);
            assert!(r.starts_with("HTTP/1.1 200"), "{path} {body}: {r}");
            assert_eq!(json_of(&r)["ok"], true);
        }
        assert_eq!(
            *srv.remote.asked.lock().unwrap(),
            [
                "volume Some(\"this-pc\") Some(40) None",
                "volume None None Some(true)",
                "delay Some(\"kitchen\") Step(Remove(25))",
                "delay None Step(Add(100))",
                "delay None To(180)",
                "delay Some(\"kitchen\") Default",
                "script act 0123456789abcdef",
            ]
        );
    }

    #[test]
    fn the_volume_and_delay_routes_refuse_what_they_cant_do_in_words() {
        let srv = api_server();
        for (path, body) in [
            ("/api/volume", r#"{"level":101}"#),
            ("/api/volume", r#"{"place":"kitchen"}"#),
            ("/api/volume", r#"{"level":"loud"}"#),
            ("/api/delay", r#"{"remove_ms":25,"add_ms":25}"#),
            ("/api/delay", r#"{"remove_ms":0}"#),
            ("/api/delay", r#"{"add_ms":5001}"#),
            ("/api/delay", r#"{"delay_ms":60001}"#),
            ("/api/delay", r#"{"delay_ms":100,"add_ms":5}"#),
            ("/api/delay", r#"{"use_default":false}"#),
            ("/api/delay", "not json"),
            ("/api/act", "{}"),
            ("/api/act", r#"{"act":7}"#),
        ] {
            let r = post_json(srv.port, path, body);
            assert!(r.starts_with("HTTP/1.1 400"), "{path} {body}: {r}");
            assert!(json_of(&r)["error"].as_str().is_some_and(|e| !e.is_empty()), "{r}");
        }
        assert!(srv.remote.asked.lock().unwrap().is_empty());
        // The app's own refusal reaches the asker as it was said, on every
        // route that asks the app, switching too.
        let refused = "Kitchen’s delay can’t be changed.";
        *srv.remote.refuse.lock().unwrap() = Some(Declined::Refused(refused.into()));
        for (path, body) in [
            ("/api/delay", r#"{"remove_ms":25}"#),
            ("/api/volume", r#"{"level":5}"#),
            ("/api/act", r#"{"act":"0123456789abcdef"}"#),
            ("/api/select", r#"{"id":"kitchen"}"#),
        ] {
            let r = post_json(srv.port, path, body);
            assert!(r.starts_with("HTTP/1.1 409"), "{path}: {r}");
            assert_eq!(json_of(&r)["error"], refused);
        }
        // What was tried and didn't happen is not a refusal.
        *srv.remote.refuse.lock().unwrap() = Some(Declined::Failed("Kitchen didn’t answer.".into()));
        let r = post_json(srv.port, "/api/select", r#"{"id":"kitchen"}"#);
        assert!(r.starts_with("HTTP/1.1 500"), "{r}");
        assert_eq!(json_of(&r)["error"], "Kitchen didn’t answer.");
        assert!(srv.picked.lock().unwrap().is_empty());
    }

    #[test]
    fn switching_works_as_before_without_the_phone_pages_app() {
        let picked = Arc::new(Mutex::new(Vec::new()));
        let picked2 = picked.clone();
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), StreamHub::new());
        let access = WebAccess::new();
        access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
        cfg.web_access = Some(access);
        cfg.speaker_select = Some(Arc::new(move |id: &str| {
            picked2.lock().unwrap().push(id.to_string());
            if id == "office" { Err("Office didn’t answer.".into()) } else { Ok(()) }
        }));
        let (port, _server) = start(cfg);
        assert!(post_json(port, "/api/select", r#"{"id":"kitchen"}"#).starts_with("HTTP/1.1 200"));
        assert!(post_json(port, "/api/select", r#"{"id":"office"}"#).starts_with("HTTP/1.1 500"));
        assert_eq!(*picked.lock().unwrap(), ["kitchen", "office"]);
    }

    #[test]
    fn the_phone_pages_routes_need_the_key_and_refuse_other_sites() {
        let srv = api_server();
        for (method, path) in [("GET", "/api/status"), ("POST", "/api/volume"), ("POST", "/api/delay"), ("POST", "/api/act")] {
            let r = exchange(
                srv.port,
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n\
                     Content-Type: application/json\r\nContent-Length: 14\r\n\r\n{{\"level\": 10 }}"
                )
                .as_bytes(),
                65536,
            );
            assert!(r.starts_with("HTTP/1.1 401"), "{method} {path}: {r}");
        }
        for path in ["/api/volume", "/api/delay", "/api/act"] {
            let body = r#"{"level":10}"#;
            let r = exchange(
                srv.port,
                format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n{}\
                     Origin: http://evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    auth(),
                    body.len()
                )
                .as_bytes(),
                65536,
            );
            assert!(r.starts_with("HTTP/1.1 403"), "{path}: {r}");
        }
        assert!(srv.remote.asked.lock().unwrap().is_empty());
    }

    #[test]
    fn the_page_opens_only_from_its_link() {
        let srv = api_server();
        let page = format!("/r/{KEY}/");
        for r in [get(srv.port, &page, ""), get(srv.port, &format!("{page}app.js"), "")] {
            assert!(r.starts_with("HTTP/1.1 200"), "{r}");
            assert_eq!(header(&r, "Referrer-Policy"), Some("no-referrer"), "{r}");
            assert_eq!(header(&r, "Cache-Control"), Some("no-store"), "{r}");
        }
        // `/`, `/app.js`, a wrong key, a key of the wrong length.
        for path in [
            "/".to_string(),
            "/app.js".to_string(),
            "/r/00000000000000000000000000000000/".to_string(),
            format!("/r/{}/", &KEY[..31]),
            format!("/r/{}/app.js", KEY.replace('0', "1")),
            "/r//".to_string(),
        ] {
            let r = get(srv.port, &path, "");
            assert!(r.starts_with("HTTP/1.1 401"), "{path}: {r}");
            assert!(header(&r, "WWW-Authenticate").is_some(), "{r}");
            // Where the link is: the window, or --web-link without one.
            assert!(r.contains("doesn't hold the app's current key") && r.contains("Copy link") && r.contains("scan the code") && r.contains("Show the code and link") && r.contains("--web-link"), "{r}");
            assert!(!r.contains("data-select") && !r.contains("192.168.1.50"), "{path}: {r}");
            assert_eq!(header(&r, "Referrer-Policy"), Some("no-referrer"), "{r}");
        }
        // Without the trailing slash: sent to the page.
        let r = get(srv.port, &format!("/r/{KEY}"), "");
        assert!(r.starts_with("HTTP/1.1 308"), "{r}");
        assert_eq!(header(&r, "Location"), Some(page.as_str()), "{r}");
        assert!(get(srv.port, &format!("{page}nothing-here"), "").starts_with("HTTP/1.1 404"));
        // The key in the address is not a key for the API...
        assert!(get(srv.port, &format!("{page}api/speakers"), "").starts_with("HTTP/1.1 404"));
        // ...and a bearer token doesn't open `/`.
        assert!(get(srv.port, "/", &auth()).starts_with("HTTP/1.1 401"));
    }

    #[test]
    fn the_phone_and_scripts_switches_authorize_only_their_own_controls() {
        let srv = api_server();
        let phone = format!("Authorization: Bearer {KEY}\r\n");
        let scripts = auth();
        let post = |route: &str, auth: &str, body: &str, origin: &str| exchange(srv.port,
            format!("POST {route} HTTP/1.1\r\nHost: localhost\r\nOrigin: {origin}\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(), 65536);
        let select = r#"{"id":"pc-output:Headphones"}"#;
        for phone_on in [false, true] {
            for scripts_on in [false, true] {
                srv.access.set_enabled(phone_on);
                srv.access.set_scripts_key(scripts_on.then(|| crate::web_access::WebSecret::parse(SCRIPT_KEY).unwrap()));
                for (path, on, allowed, other) in [("/phone/status", phone_on, &phone, &scripts), ("/api/status", scripts_on, &scripts, &phone)] {
                    assert!(get(srv.port, path, allowed).starts_with(if on { "HTTP/1.1 200" } else { "HTTP/1.1 404" }));
                    assert!(get(srv.port, path, other).starts_with(if on { "HTTP/1.1 401" } else { "HTTP/1.1 404" }));
                }
                assert!(post("/api/resync", &phone, "", "http://localhost").starts_with(if scripts_on { "HTTP/1.1 401" } else { "HTTP/1.1 404" }));
                assert!(post("/phone/resync", &phone, "", "http://localhost").starts_with("HTTP/1.1 404"));
            }
        }
        assert!(post("/phone/select", &phone, select, "http://other.example").starts_with("HTTP/1.1 403"));
        assert!(post("/phone/select", &scripts, select, "http://localhost").starts_with("HTTP/1.1 401"));
        for (route, body) in [("/phone/select", r#"{"id":"unlisted"}"#), ("/phone/delay", r#"{"delay_ms":100}"#), ("/phone/volume", r#"{"level":50}"#)] {
            assert!(post(route, &phone, body, "http://localhost").starts_with("HTTP/1.1 409"));
        }
        assert!(srv.picked.lock().unwrap().is_empty() && srv.remote.asked.lock().unwrap().is_empty());
        assert!(post("/phone/select", &phone, select, "http://localhost").starts_with("HTTP/1.1 200"));
        let status = srv.remote.status().unwrap();
        let d = status.delay.unwrap();
        let delay = serde_json::json!({"remove_ms":25,"speaker":d.speaker_id,"connection":d.connection}).to_string();
        for (route, body) in [("/phone/delay", delay.as_str()), ("/phone/volume", r#"{"place":"kitchen","level":50}"#), ("/phone/act", r#"{"act":"offered"}"#)] {
            assert!(post(route, &phone, body, "http://localhost").starts_with("HTTP/1.1 200"));
        }
        // The phone's act is the phone's, not a script's.
        assert_eq!(srv.remote.asked.lock().unwrap().last().map(String::as_str), Some("act offered"));
    }

    #[test]
    fn every_api_route_needs_the_key() {
        let srv = api_server();
        let request = |line: &str, extra: &str| {
            exchange(
                srv.port,
                format!(
                    "{line} HTTP/1.1\r\nHost: 127.0.0.1:5901\r\nConnection: close\r\n\
                     Content-Type: application/json\r\nContent-Length: 17\r\n{extra}\r\n{{\"id\":\"uuid:abc\"}}"
                )
                .as_bytes(),
                65536,
            )
        };
        let routes = ["GET /api/speakers", "POST /api/select", "POST /api/resync", "POST /api/latency/adjust?ms=25"];
        let wrong = [
            String::new(),
            "Authorization: Bearer 00000000000000000000000000000000\r\n".to_string(),
            format!("Authorization: Basic {KEY}\r\n"),
            format!("Authorization: {KEY}\r\n"),
            format!("Authorization: Bearer {KEY}0\r\n"),
            format!("X-Api-Key: {KEY}\r\n"),
        ];
        for line in routes {
            for extra in &wrong {
                let r = request(line, extra);
                assert!(r.starts_with("HTTP/1.1 401"), "{line} {extra:?}: {r}");
                assert!(header(&r, "Content-Type").is_some_and(|c| c.starts_with("application/json")), "{r}");
                assert!(header(&r, "WWW-Authenticate").is_some(), "{r}");
                let body = r.split("\r\n\r\n").nth(1).unwrap();
                let doc: serde_json::Value = serde_json::from_str(body).unwrap();
                assert!(doc["error"].as_str().unwrap().contains("Authorization: Bearer"), "{body}");
                assert!(!r.contains(KEY), "a reply names the key: {r}");
            }
        }
        // Nothing reached the app.
        assert!(srv.picked.lock().unwrap().is_empty());
        assert_eq!(*srv.resyncs.lock().unwrap(), 0);
        // With it, every route works.
        for line in routes {
            assert!(request(line, &auth()).starts_with("HTTP/1.1 200"), "{line}");
        }
        assert!(request("POST /api/resync", &format!("authorization: bearer {SCRIPT_KEY}\r\n")).starts_with("HTTP/1.1 200"));
        assert_eq!(*srv.picked.lock().unwrap(), vec!["uuid:abc".to_string()]);
        assert_eq!(*srv.resyncs.lock().unwrap(), 2);
    }

    #[test]
    fn a_script_without_the_key_is_told_what_to_send_in_plain_text() {
        // Script authors meet this body raw (curl prints it as it comes),
        // so it must hold nothing JSON or `html_safe` would escape: the
        // angle brackets of a `<key>` placeholder arrive as six-character
        // escapes, quotes with a backslash.
        let expected = r#"{"error":"Send Authorization: Bearer followed by a space and the scripts key. In Settings, use Copy key under Let scripts and home automation control this app."}"#;
        let srv = api_server();
        for req in [
            "GET /api/speakers HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n\r\n".to_string(),
            "POST /api/resync HTTP/1.1\r\nHost: localhost:5901\r\nConnection: close\r\n\
             Authorization: Bearer 00000000000000000000000000000000\r\nContent-Length: 0\r\n\r\n"
                .to_string(),
        ] {
            let raw = exchange_raw(srv.port, req.as_bytes(), 65536);
            let text = String::from_utf8_lossy(&raw);
            assert!(raw.starts_with(b"HTTP/1.1 401 Unauthorized\r\n"), "{text}");
            let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a complete reply");
            let body = &raw[at + 4..];
            assert!(body.is_ascii() && !body.contains(&b'\\'), "{text}");
            assert_eq!(body, expected.as_bytes(), "{text}");
        }
    }

    #[test]
    fn a_new_secret_retires_the_old_link_and_key_at_once() {
        let srv = api_server();
        let new = crate::web_access::WebSecret::generate().unwrap();
        let new_key = new.to_hex();
        srv.access.set_secret(new);
        assert!(get(srv.port, &format!("/r/{KEY}/"), "").starts_with("HTTP/1.1 401"));
        assert!(get(srv.port, "/phone/status", &format!("Authorization: Bearer {KEY}\r\n")).starts_with("HTTP/1.1 401"));
        assert!(get(srv.port, &format!("/r/{new_key}/"), "").starts_with("HTTP/1.1 200"));
        let bearer = format!("Authorization: Bearer {new_key}\r\n");
        assert!(get(srv.port, "/phone/status", &bearer).starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn link_keys_never_reach_the_log() {
        // Every line that logs a request path replaces the key after /r/,
        // the right one or not: the line each request gets, the one for a
        // request refused for its Host, and an event callback's path.
        log_capture::start();
        let srv = api_server();
        let marker = format!("log-probe-{}", srv.port);
        let wrong = "fedcba9876543210fedcba9876543210";
        let request = |method: &str, key: &str, extra: &str| {
            exchange(
                srv.port,
                format!(
                    "{method} /r/{key}/{marker}?q=1 HTTP/1.1\r\nConnection: close\r\n{}{extra}\r\n",
                    auth()
                )
                .as_bytes(),
                65536,
            )
        };
        assert!(request("GET", KEY, "Host: localhost:5901\r\n").starts_with("HTTP/1.1 404"));
        assert!(request("GET", wrong, "Host: localhost:5901\r\n").starts_with("HTTP/1.1 401"));
        assert!(request("GET", KEY, "Host: evil.example\r\n").starts_with("HTTP/1.1 421"));
        let sid = format!("uuid:{marker}");
        let reg = gena::registry();
        let token = reg.begin_subscribe(vec!["127.0.0.1".parse().unwrap()]);
        reg.finish_subscribe(token, Some((&sid, std::time::Instant::now() + std::time::Duration::from_secs(60))));
        let notify = request("NOTIFY", KEY, &format!("Host: 127.0.0.1\r\nSID: {sid}\r\nContent-Length: 0\r\n"));
        reg.remove(&sid);
        assert!(notify.starts_with("HTTP/1.1 200"), "{notify}");

        let log = log_capture::lines();
        let ours: Vec<&String> = log.iter().filter(|l| l.contains(&marker)).collect();
        let redacted = format!("/r/<key>/{marker}");
        for expected in [
            format!("http request: GET {redacted}?q=1"),
            format!("http request: NOTIFY {redacted}?q=1"),
            format!("http: refused GET {redacted} from 127.0.0.1: unrecognised Host \"evil.example\""),
            format!("NOTIFY received but no callback registered; path={redacted}"),
        ] {
            assert!(ours.iter().any(|l| **l == expected), "no {expected:?} in {ours:#?}");
        }
        assert_eq!(ours.iter().filter(|l| l.starts_with("http request: GET")).count(), 3, "{ours:#?}");
        // Nor anywhere else, from any test's requests.
        for line in &log {
            assert!(!line.contains(KEY) && !line.contains(wrong), "{line}");
        }
    }

    #[test]
    fn reloading_the_phone_link_while_control_is_off_keeps_automatic_recovery() {
        let srv = api_server();
        let path = format!("/r/{KEY}/");
        let live = get(srv.port, &path, "");
        assert!(live.starts_with("HTTP/1.1 200"));
        srv.access.set_enabled(false);
        // Reload is a normal link back to this URL. After navigation only the
        // returned document can arrange another request.
        let reloaded = get(srv.port, &path, "").to_ascii_lowercase();
        srv.access.set_enabled(true);
        assert!(get(srv.port, &path, "").starts_with("HTTP/1.1 200"));
        let still_navigates = live.contains(r#"id="reload" class="reload" href="./""#);
        let can_retry = reloaded.contains("refresh") || reloaded.contains("<script");
        assert!(!still_navigates || can_retry,
            "Reload navigates away and its disabled-link response has no automatic retry");
    }

    #[test]
    fn disabled_and_replaced_phone_links_use_the_width_of_the_phone() {
        let srv = api_server();
        let replaced = get(srv.port, "/r/retired/", "");
        assert!(replaced.starts_with("HTTP/1.1 401"));
        srv.access.set_enabled(false);
        let off = get(srv.port, &format!("/r/{KEY}/"), "");
        assert!(off.starts_with("HTTP/1.1 404"));
        let missing: Vec<_> = [("disabled", off), ("replaced", replaced)].into_iter()
            .filter(|(_, response)| !response.to_ascii_lowercase().split('<').any(|part| {
                let tag = part.split('>').next().unwrap_or_default();
                tag.starts_with("meta ") && tag.contains("viewport") && tag.contains("width=device-width")
            }))
            .map(|(state, _)| state).collect();
        assert!(missing.is_empty(), "recovery pages missing a device-width viewport: {missing:?}");
    }

    #[test]
    fn with_the_web_ui_off_nothing_answers_even_with_the_key() {
        let srv = api_server();
        srv.access.set_enabled(false);
        let page = get(srv.port, &format!("/r/{KEY}/"), "");
        assert!(page.starts_with("HTTP/1.1 404") && page.contains("<b>Control from your phone</b> is off"), "{page}");
        assert!(page.contains("--web-link"), "{page}");
        assert!(!page.contains("data-select"));
        assert!(get(srv.port, "/api/speakers", &auth()).starts_with("HTTP/1.1 200"));
        srv.access.set_scripts_key(None);
        let api = get(srv.port, "/api/speakers", &auth());
        assert!(api.starts_with("HTTP/1.1 404") && api.contains("API access is off"), "{api}");
        // No web access configured at all: the same.
        let (port, _hub, _server) = minimal();
        assert!(get(port, &format!("/r/{KEY}/"), "").starts_with("HTTP/1.1 404"));
        assert!(get(port, "/api/speakers", &auth()).starts_with("HTTP/1.1 404"));
    }

    #[test]
    fn select_api_checks_origin_and_content_type() {
        let srv = api_server();
        let post = |extra: &str, body: &str| {
            exchange(
                srv.port,
                format!(
                    "POST /api/select HTTP/1.1\r\nHost: 127.0.0.1:5901\r\nConnection: close\r\n{}{extra}Content-Length: {}\r\n\r\n{body}",
                    auth(),
                    body.len()
                )
                .as_bytes(),
                4096,
            )
        };
        let body = r#"{"id":"uuid:abc"}"#;
        assert!(post("Content-Type: text/plain\r\n", body).starts_with("HTTP/1.1 415"));
        // The key doesn't make another site's page welcome.
        assert!(post("Content-Type: application/json\r\nOrigin: http://evil.example\r\n", body)
            .starts_with("HTTP/1.1 403"));
        assert!(post("Content-Type: application/json\r\nSec-Fetch-Site: cross-site\r\n", body)
            .starts_with("HTTP/1.1 403"));
        assert!(post(
            "Content-Type: application/json\r\nOrigin: http://127.0.0.1:5901\r\nSec-Fetch-Site: same-origin\r\n",
            body
        )
        .starts_with("HTTP/1.1 200"));
        assert!(post("Content-Type: application/json\r\n", body).starts_with("HTTP/1.1 200"));
        assert_eq!(*srv.picked.lock().unwrap(), vec!["uuid:abc".to_string(), "uuid:abc".to_string()]);
    }

    #[test]
    fn the_legacy_delay_route_reports_the_same_no_speaker_refusal_as_delay() {
        use crate::model::{samples, view::view, PortCore};
        let app = crate::app::App::for_tests();
        let port = Arc::new(PortCore::new(view(samples::named("pc-plain"), None, false, 1)));
        assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), app.hub.clone());
        let access = WebAccess::with_secret(crate::web_access::WebSecret::parse(KEY).unwrap());
        access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
        cfg.web_access = Some(access);
        cfg.remote = Some(crate::remote::for_app(app.clone()));
        cfg.latency_adjust = Some(Arc::new(move |ms| app.adjust_latency(ms)));
        let (http, _server) = start(cfg);
        let current = post_json(http, "/api/delay", r#"{"remove_ms":25}"#);
        assert!(current.starts_with("HTTP/1.1 409"), "{current}");
        let legacy = post_json(http, "/api/latency/adjust?ms=25", "");
        assert!(legacy.starts_with("HTTP/1.1 409"), "legacy delay replied {}", legacy.lines().next().unwrap());
        assert_eq!(json_of(&legacy)["error"], json_of(&current)["error"]);
    }

    /// Every way to change a delay over HTTP says that there is no speaker
    /// whose delay could change, in the engine's words: a script's routes,
    /// the phone page's, and the older one.
    #[test]
    fn every_delay_route_passes_on_that_there_is_no_speaker_to_adjust() {
        use crate::model::{samples, view::view, PortCore};
        let app = crate::app::App::for_tests();
        let port = Arc::new(PortCore::new(view(samples::named("pc-plain"), None, false, 1)));
        assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
        let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), app.hub.clone());
        let access = WebAccess::with_secret(crate::web_access::WebSecret::parse(KEY).unwrap());
        access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
        cfg.web_access = Some(access);
        cfg.remote = Some(crate::remote::for_app(app.clone()));
        cfg.latency_adjust = Some(Arc::new(move |ms| app.adjust_latency(ms)));
        let (http, _server) = start(cfg);
        let post = |route: &str, key: &str, body: &str| exchange(http,
            format!("POST {route} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nConnection: close\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(), 65536);
        let engine_says = json_of(&post("/api/delay", SCRIPT_KEY, r#"{"remove_ms":25}"#))["error"].as_str().unwrap().to_string();
        assert!(engine_says.ends_with("no speaker delay to change."), "{engine_says}");
        let mut asked = 0;
        for (route, key, body) in [
            ("/api/delay", SCRIPT_KEY, r#"{"remove_ms":25}"#),
            ("/api/delay", SCRIPT_KEY, r#"{"add_ms":25}"#),
            ("/api/delay", SCRIPT_KEY, r#"{"delay_ms":100}"#),
            ("/api/delay", SCRIPT_KEY, r#"{"use_default":true}"#),
            ("/api/latency/adjust?ms=25", SCRIPT_KEY, ""),
            ("/api/latency/adjust?ms=-25", SCRIPT_KEY, ""),
            // The phone page has no delay control to press here: its routes
            // say that, before the engine is asked.
            ("/phone/delay", KEY, r#"{"remove_ms":25}"#),
            ("/phone/delay", KEY, r#"{"delay_ms":100}"#),
        ] {
            let reply = post(route, key, body);
            assert!(reply.starts_with("HTTP/1.1 409"), "{route} {body}: {}", reply.lines().next().unwrap());
            let said = json_of(&reply)["error"].as_str().unwrap().to_string();
            let expected = if route.starts_with("/phone/") { "That is no longer offered." } else { engine_says.as_str() };
            assert_eq!(said, expected, "{route} {body}");
            asked += 1;
        }
        assert_eq!(asked, 8);
    }

    /// A script without access is sent to Settings by a run that has its
    /// window, and told that there is none by a run without one.
    #[test]
    fn a_script_without_access_is_sent_to_settings_only_by_a_run_with_a_window() {
        for has_window in [true, false] {
            let config = crate::app::AppConfig { has_window, ..crate::app::App::test_config() };
            let app = crate::app::App::with_settings(config, crate::user_config::UserConfig::in_memory(), None, None);
            let mut cfg = HttpServerConfig::minimal("127.0.0.1:0".parse().unwrap(), app.hub.clone());
            let access = WebAccess::with_secret(crate::web_access::WebSecret::parse(KEY).unwrap());
            cfg.web_access = Some(access.clone());
            cfg.remote = Some(crate::remote::for_app(app));
            let (port, _server) = start(cfg);
            let said = |reply: String| json_of(&reply)["error"].as_str().unwrap().to_string();
            let off = get(port, "/api/status", "");
            assert!(off.starts_with("HTTP/1.1 404"), "{off}");
            access.set_scripts_key(crate::web_access::WebSecret::parse(SCRIPT_KEY));
            let no_key = get(port, "/api/status", "");
            assert!(no_key.starts_with("HTTP/1.1 401"), "{no_key}");
            let (off, no_key) = (said(off), said(no_key));
            if has_window {
                assert_eq!(off, "API access is off. In Settings, turn on Let scripts and home automation control this app.");
                assert_eq!(no_key, "Send Authorization: Bearer followed by a space and the scripts key. In Settings, use Copy key under Let scripts and home automation control this app.");
            } else {
                assert_eq!(off, "API access is off. This run of Stream To Speaker has no window (it was started with --headless). To turn on Let scripts and home automation control this app, stop it, start it without --headless and open Settings.");
                assert_eq!(no_key, "Send Authorization: Bearer followed by a space and the scripts key. This run of Stream To Speaker has no window (it was started with --headless). To copy the key, stop it, start it without --headless and use Copy key in Settings, under Let scripts and home automation control this app.");
            }
        }
    }

    /// The pages for a link that is off or was replaced are laid out for a
    /// phone and load their address again every half minute, as the phone
    /// page asks again: whichever of them a phone has open, also after
    /// Reload, the phone page is back by itself once the link works.
    #[test]
    fn the_pages_for_a_link_that_is_off_or_replaced_fit_a_phone_and_come_back_by_themselves() {
        let srv = api_server();
        let link = format!("/r/{KEY}/");
        let fits_and_returns = |page: &str, what: &str| {
            let page = page.to_ascii_lowercase();
            assert!(page.contains(r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#), "{what}: {page}");
            assert!(page.contains(r#"<meta http-equiv="refresh" content="30">"#), "{what}: {page}");
            // Nothing in them is a script: the pages' policy allows none of their own.
            assert!(!page.contains("<script"), "{what}: {page}");
        };
        // Replaced, or no key at all.
        for path in ["/r/retired/", "/r/retired/app.js", "/", "/app.js"] {
            let page = get(srv.port, path, "");
            assert!(page.starts_with("HTTP/1.1 401"), "{path}: {page}");
            fits_and_returns(&page, path);
        }
        // Off: every address, the link's own included (where Reload goes).
        srv.access.set_enabled(false);
        for path in [link.as_str(), "/", "/r/retired/"] {
            let page = get(srv.port, path, "");
            assert!(page.starts_with("HTTP/1.1 404"), "{path}: {page}");
            fits_and_returns(&page, path);
        }
        // On again: the address the off page loads again is the phone page.
        srv.access.set_enabled(true);
        let back = get(srv.port, &link, "");
        assert!(back.starts_with("HTTP/1.1 200") && back.contains(r#"<script src="app.js" defer></script>"#), "{back}");
        // The phone page asks by itself, and doesn't load itself again.
        assert!(!back.contains("http-equiv"), "{back}");
    }

    #[test]
    fn latency_route_matches_with_query() {
        let srv = api_server();
        let r = exchange(
            srv.port,
            format!(
                "POST /api/latency/adjust?ms=25 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{}\r\n",
                auth()
            )
            .as_bytes(),
            4096,
        );
        assert!(r.starts_with("HTTP/1.1 200") && r.contains(r#""pending_frames":250"#), "{r}");
    }

    // ---- JSON replies -------------------------------------------------

    /// Names a LAN device can announce (an SSDP friendlyName, an mDNS
    /// instance label): markup, JSON-breaking quotes, control characters,
    /// JavaScript line terminators, non-ASCII.
    const HOSTILE_NAMES: &[&str] = &[
        "</script><script>alert(1)</script>",
        "</SCRIPT ><img src=x onerror=alert(1)>",
        "<!--<script>",
        "\"},{\"id\":\"evil\",\"name\":\"x",
        "back\\slash\\\"quote\\",
        "nul\u{0}bell\u{7}bs\u{8}ff\u{c}esc\u{1b}us\u{1f}del\u{7f}",
        "line\u{2028}para\u{2029}end",
        "Living & Dining <Kitchen>",
        "Küche \u{1F50A} Гостиная",
        "",
    ];

    /// `\u` and four hex digits, built at run time so no escape literal in
    /// this file can turn into the character it stands for.
    fn esc(c: char) -> String {
        format!("\\u{:04x}", c as u32)
    }

    fn speaker(id: &str, name: &str) -> SpeakerInfo {
        SpeakerInfo {
            id: id.into(),
            friendly_name: name.into(),
            ip: "192.168.1.50".into(),
            active: true,
            note: Some("not in the API".into()),
            manual: false,
            hidden: false,
        }
    }

    #[test]
    fn html_safe_writes_six_character_escapes() {
        let e = esc('<');
        assert_eq!(e.as_bytes(), [b'\\', b'u', b'0', b'0', b'3', b'c']);
        assert_eq!(html_safe("\"<\"".to_string()).as_bytes(), b"\"\\u003c\"");
        assert_eq!(
            html_safe("\"a<b>c&d\u{2028}e\u{2029}\"".to_string()),
            format!("\"a{}b{}c{}d{}e{}\"", esc('<'), esc('>'), esc('&'), esc('\u{2028}'), esc('\u{2029}'))
        );
        // Valid on any JSON text, keys included.
        let v = serde_json::json!({ "</script>": ["<!--", { "a&b": "x\u{2028}y>z" }], "n": 1.5 });
        let text = html_safe(serde_json::to_string(&v).unwrap());
        assert!(!text.contains(HTML_UNSAFE), "{text}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), v);
    }

    #[test]
    fn speaker_json_is_html_safe_and_carries_the_names_exactly() {
        for name in HOSTILE_NAMES {
            let list = [speaker(name, name), speaker("uuid:2", "Kitchen")];
            let body = to_json(&speaker_list(&list));
            assert!(!body.contains(HTML_UNSAFE), "{body}");
            assert!(!body.to_ascii_lowercase().contains("</script"), "{body}");
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(doc.as_object().unwrap().len(), 1, "{body}");
            let rows = doc["speakers"].as_array().unwrap();
            assert_eq!(rows.len(), 2, "{body}");
            assert_eq!(rows[0]["id"], *name);
            assert_eq!(rows[0]["name"], *name);
            assert_eq!(rows[1]["name"], "Kitchen");
            assert!(rows[0].get("note").is_none() && rows[0].get("hidden").is_none());
        }
    }

    #[test]
    fn json_bodies_keep_their_field_names_and_order() {
        let list = [
            speaker("uuid:RINCON_000E58A0123401400", "Living Room + Kitchen"),
            SpeakerInfo { manual: true, active: false, ..speaker("manual:192.168.1.77:7000", "Den \"quoted\" back\\slash\ttab") },
        ];
        assert_eq!(
            to_json(&speaker_list(&list)),
            concat!(
                r#"{"speakers":[{"id":"uuid:RINCON_000E58A0123401400","name":"Living Room + Kitchen","#,
                r#""ip":"192.168.1.50","active":true,"manual":false},"#,
                r#"{"id":"manual:192.168.1.77:7000","name":"Den \"quoted\" back\\slash\ttab","#,
                r#""ip":"192.168.1.50","active":false,"manual":true}]}"#,
            )
        );
        assert_eq!(to_json(&speaker_list(&[])), r#"{"speakers":[]}"#);
        assert_eq!(
            to_json(&SpeakerList { speakers: Vec::new(), error: Some("discovery disabled") }),
            r#"{"speakers":[],"error":"discovery disabled"}"#
        );
        assert_eq!(to_json(&ApiOk { ok: true }), r#"{"ok":true}"#);
        assert_eq!(to_json(&LatencyOk { ok: true, pending_frames: -441 }), r#"{"ok":true,"pending_frames":-441}"#);
        assert_eq!(
            to_json(&ApiError { error: "Still connecting to <b>Den</b> — try again" }),
            format!("{{\"error\":\"Still connecting to {0}b{1}Den{0}/b{1} — try again\"}}", esc('<'), esc('>'))
        );
    }

    /// Random strings over an alphabet of the characters that matter: every
    /// error body parses back to exactly the text it carries.
    #[test]
    fn json_error_bodies_round_trip_any_text() {
        const ALPHABET: &[char] = &[
            '<', '>', '&', '"', '\\', '/', '\'', '!', '-', 's', 'c', 'r', 'i', 'p', 't', 'S',
            ' ', '\n', '\r', '\t', '\u{0}', '\u{8}', '\u{c}', '\u{1f}', '\u{7f}', '\u{e9}',
            '\u{2028}', '\u{2029}', '\u{feff}', '\u{1F50A}', 'u', '0',
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 24) as usize;
            let s: String =
                (0..len).map(|_| ALPHABET[(next() % ALPHABET.len() as u64) as usize]).collect();
            let body = to_json(&ApiError { error: &s });
            assert!(!body.contains(HTML_UNSAFE), "{body}");
            let back: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(back["error"], s);
        }
    }

    #[test]
    fn speakers_api_escapes_names_from_the_network() {
        let srv = api_server();
        let r = get(srv.port, "/api/speakers", &auth());
        let (head, body) = r.split_once("\r\n\r\n").expect("a complete reply");
        assert!(head.starts_with("HTTP/1.1 200"), "{r}");
        assert!(head.contains("Content-Type: application/json; charset=utf-8"), "{head}");
        assert!(head.contains("X-Content-Type-Options: nosniff"), "{head}");
        assert!(!body.contains(HTML_UNSAFE), "{body}");
        let doc: serde_json::Value = serde_json::from_str(body).unwrap();
        let row = &doc["speakers"][0];
        assert_eq!(row["id"], "uuid:x');alert(1);//\"><script>alert(2)</script>");
        assert_eq!(row["name"], "<img src=x onerror=alert(3)>");
        assert_eq!(row["active"], true);
    }

    // ---- the stream port ----------------------------------------------

    /// A bind that refuses the ports in `refused` with `kind` and binds any
    /// other on loopback (wherever the system puts it), and every port it
    /// was asked for, in order.
    fn refusing_bind(
        refused: &'static [u16],
        kind: std::io::ErrorKind,
    ) -> (impl Fn(SocketAddr) -> std::io::Result<TcpListener>, Arc<Mutex<Vec<u16>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let bind = move |addr: SocketAddr| {
            seen.lock().unwrap().push(addr.port());
            if refused.contains(&addr.port()) {
                Err(std::io::Error::from(kind))
            } else {
                TcpListener::bind("127.0.0.1:0")
            }
        };
        (bind, asked)
    }

    fn any_ip(port: u16) -> SocketAddr {
        SocketAddr::from(([0, 0, 0, 0], port))
    }

    #[test]
    fn without_a_port_asked_for_the_server_takes_the_next_free_one() {
        let nobody = |_: u16| None::<String>;
        // The default in use: the next one, the same at every start, and
        // why the default wasn't had, with the program when it is known.
        let (bind, asked) = refusing_bind(&[5901], std::io::ErrorKind::AddrInUse);
        let vnc = |port: u16| (port == 5901).then(|| "vncserver.exe (process 3120)".to_string());
        let (_, refused) = bind_stream_listener(any_ip(DEFAULT_PORT), false, &bind, &vnc).unwrap();
        assert_eq!(*asked.lock().unwrap(), [5901, 5902]);
        assert_eq!(refused, Some((5901, PortRefused::InUse(Some("vncserver.exe (process 3120)".into())))));
        // Ports Windows keeps for other uses are passed over the same way.
        let (bind, asked) = refusing_bind(&[5901, 5902, 5903], std::io::ErrorKind::PermissionDenied);
        let (_, refused) = bind_stream_listener(any_ip(DEFAULT_PORT), false, &bind, &nobody).unwrap();
        assert_eq!(*asked.lock().unwrap(), [5901, 5902, 5903, 5904]);
        assert_eq!(refused, Some((5901, PortRefused::Kept)));
        // Free: nothing to say.
        let (bind, _) = refusing_bind(&[], std::io::ErrorKind::AddrInUse);
        assert_eq!(bind_stream_listener(any_ip(DEFAULT_PORT), false, &bind, &nobody).unwrap().1, None);
        // All of them taken: one the system picks.
        const ALL: &[u16] = &[5901, 5902, 5903, 5904, 5905, 5906, 5907, 5908, 5909, 5910];
        let (bind, asked) = refusing_bind(ALL, std::io::ErrorKind::AddrInUse);
        assert!(bind_stream_listener(any_ip(DEFAULT_PORT), false, &bind, &nobody).is_ok());
        let tried = asked.lock().unwrap().clone();
        assert_eq!(tried, ALL.iter().copied().chain([0]).collect::<Vec<_>>());
        assert_eq!(default_ports().collect::<Vec<_>>(), ALL);
    }

    #[test]
    fn a_port_asked_for_is_used_or_the_app_says_what_has_it() {
        let (bind, asked) = refusing_bind(&[5901], std::io::ErrorKind::AddrInUse);
        let vnc = |port: u16| (port == 5901).then(|| "vncserver.exe (process 3120)".to_string());
        let said = bind_stream_listener(any_ip(5901), true, &bind, &vnc).unwrap_err().to_string();
        assert_eq!(*asked.lock().unwrap(), [5901], "no other port is tried");
        assert!(
            said.starts_with(
                "Port 5901, which --port asks for, is in use by vncserver.exe (process 3120). Close that \
                 program, or choose another port with --port. Details: "
            ),
            "{said}"
        );
        // When Windows doesn't say which program has it.
        let said = bind_stream_listener(any_ip(5901), true, &bind, &|_| None).unwrap_err().to_string();
        assert!(said.starts_with("Port 5901, which --port asks for, is in use by another program."), "{said}");
        // A port Windows keeps for other uses.
        let (bind, _) = refusing_bind(&[5950], std::io::ErrorKind::PermissionDenied);
        let said = bind_stream_listener(any_ip(5950), true, &bind, &|_| None).unwrap_err().to_string();
        assert!(
            said.starts_with("Port 5950, which --port asks for, can't be used: Windows keeps it for other uses"),
            "{said}"
        );
    }

    #[test]
    fn a_port_the_app_cant_have_is_said_in_its_couldnt_start_window_as_here() {
        use crate::watcher::{start_failure, StartFailure};
        // The error as the app's start meets it.
        let failure = |err: anyhow::Error| start_failure(&err.context("starting the stream server"));
        let (bind, _) = refusing_bind(&[5901], std::io::ErrorKind::AddrInUse);
        let vnc = |port: u16| (port == 5901).then(|| "vncserver.exe (process 3120)".to_string());
        let err = bind_stream_listener(any_ip(5901), true, &bind, &vnc).unwrap_err();
        assert!(err.to_string().ends_with(&format!("Details: {}", std::io::Error::from(std::io::ErrorKind::AddrInUse))), "{err}");
        assert_eq!(
            failure(err),
            StartFailure::Port {
                port: 5901,
                said: "Port 5901, which --port asks for, is in use by vncserver.exe (process 3120). Close that \
                       program, or choose another port with --port."
                    .into()
            }
        );
        let err = bind_stream_listener(any_ip(5901), true, &bind, &|_| None).unwrap_err();
        assert_eq!(
            failure(err),
            StartFailure::Port {
                port: 5901,
                said: "Port 5901, which --port asks for, is in use by another program. Close that program, or \
                       choose another port with --port."
                    .into()
            }
        );
        let (bind, _) = refusing_bind(&[5950], std::io::ErrorKind::PermissionDenied);
        let err = bind_stream_listener(any_ip(5950), true, &bind, &|_| None).unwrap_err();
        let StartFailure::Port { port: 5950, said } = failure(err) else { panic!("a kept port reads as a port") };
        assert!(said.starts_with("Port 5950, which --port asks for, can't be used: Windows keeps it"), "{said}");
        // Anything else is told in the details.
        let (bind, _) = refusing_bind(&[5901], std::io::ErrorKind::AddrNotAvailable);
        let err = bind_stream_listener(SocketAddr::from(([192, 0, 2, 7], 5901)), false, &bind, &|_| None).unwrap_err();
        assert_eq!(failure(err), StartFailure::Other);
    }

    #[test]
    fn an_address_this_pc_lacks_is_no_reason_to_try_other_ports() {
        let (bind, asked) = refusing_bind(&[5901], std::io::ErrorKind::AddrNotAvailable);
        let at = SocketAddr::from(([192, 0, 2, 7], 5901));
        let said = bind_stream_listener(at, false, &bind, &|_| None).unwrap_err().to_string();
        assert_eq!(*asked.lock().unwrap(), [5901]);
        assert!(said.starts_with("HTTP server bind 192.0.2.7:5901 failed"), "{said}");
    }
}
