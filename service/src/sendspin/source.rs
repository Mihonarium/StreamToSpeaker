//! Our Sendspin **source** client: Music Assistant's "Sendspin Source"
//! plugin exposes every paired client with the `source@v1` role as a Live
//! Input that can play on any Music Assistant player. We advertise
//! `_sendspin._tcp`, the server connects to us (server-initiated is the
//! recommended mode), and when it sends `server/command {source: start}`
//! we stream what Windows plays: PCM, 44.1 kHz / 16-bit / stereo — the
//! server resamples to its own 48 kHz pipeline, so we send the native rate
//! untouched.
//!
//! Music Assistant only activates `source@v1` on a **paired** connection,
//! so the first connection is unpaired (Sentinel PSK) and parks at empty
//! activities until the user pairs from Music Assistant's device settings
//! with either our pairing token or the 6-digit code we display.
//!
//! Signal presence (`line_sense`) is reported from the audio itself:
//! present while the PC plays something audible, absent after a few
//! seconds of digital silence — Music Assistant can use it to start the
//! input automatically on a chosen player.

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::{Receiver, RecvTimeoutError};
use log::{debug, info, warn};
use serde_json::Value;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::channel::{msg_type, payload, ChannelWriter};
use super::handshake::{self, ResolvedPsk};
use super::keys::{self, b64url, b64url_32, PskCategory};
use super::mdns;
use super::noise::{x25519_public, Suite};
use super::pairing::{self, PairOutcome, PairingCtx};
use super::proto::{self, Activation, AudioFormat, Dialect, PairMethod};
use super::pump::{spawn_pump, Event, Events};
use super::store::{SendspinConfig, ServerPairing};
use super::time_filter::TimeFilter;
use super::{instant_to_us, now_us, unix_now, SendspinStore};
use crate::http_server::{PcmFrame, StreamHub};
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};

/// Our capture chunks: 20 ms (spec bounds 5–150 ms).
const CHUNK_FRAMES: usize = WIRE_SAMPLE_RATE as usize / 50;
const BYTES_PER_FRAME: usize = WIRE_CHANNELS as usize * 2;
/// Absolute sample value counted as "audible" for line sensing.
const SIGNAL_THRESHOLD: i16 = 32;
const SIGNAL_ABSENT_AFTER: Duration = Duration::from_secs(8);
/// Dynamic pairing code length we accept/offer.
const MIN_CODE_DIGITS: u32 = 6;
/// How often the connection looks for a message from the server.
const POLL: Duration = Duration::from_millis(200);
/// Polls without a word from a server that was asked for its time, after
/// which it counts as gone: ten seconds. A server answers a time request
/// at once and one goes out at least every three seconds. Without this a
/// server that vanished (this PC moved to another network, the server lost
/// power) stays "connected" for as long as Windows keeps the connection.
/// Polls are counted, not time: a PC that slept didn't wait for anything.
/// Only a server that has answered a time request on this connection is
/// held to it: one that never answers them isn't judged by its silence.
const SILENT_POLLS: u32 = if cfg!(test) { 15 } else { 50 };
/// Wrong pairing codes (across connections and restarts) after which
/// code pairing is paused until the user allows it again.
pub const PAIRING_FAILURE_LIMIT: u32 = 10;
/// Most simultaneous connections on the listener (one Music Assistant
/// server needs one, plus reconnect overlap). A connection beyond it
/// takes over the slot of one that hasn't been admitted (see
/// `ConnectionSlots`).
const MAX_CONNECTIONS: usize = 8;
/// Most simultaneous connections from one address. Connections are taken
/// before anyone is authenticated; with this, one address alone can't
/// fill the listener, and its further connections are refused at once
/// (a host using more addresses: see `ConnectionSlots`). A server needs
/// one plus reconnect overlap; this leaves room for a second server on
/// that host.
const MAX_CONNECTIONS_PER_ADDRESS: usize = 4;
/// Time a connection gets to finish the handshake and be activated.
const ADMISSION_DEADLINE: Duration = Duration::from_secs(30);

/// What the GUI shows for the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// Advertised; no server connected.
    Waiting,
    /// A server is connected but has not paired with us yet.
    NeedsPairing { server: String },
    /// Authenticated, with no source role active on this connection.
    PairedIdle { server: String },
    /// Paired and connected; `streaming` while the input is playing.
    Connected { server: String, streaming: bool },
    /// Could not start (port, mDNS).
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct SourceOptions {
    pub name: String,
    pub port: u16,
    pub software_version: String,
    /// Announce via mDNS (off only for tests that dial the port directly).
    pub advertise: bool,
    /// Number of live "Music Assistant is the output" selections; only
    /// while it is non-zero does the input report itself available and
    /// send audio.
    pub output_selected: Arc<AtomicUsize>,
    /// The level sent, 0–100: the samples are scaled on the way out (100
    /// leaves them as they are).
    pub level: Arc<std::sync::atomic::AtomicU8>,
}

struct Admitted {
    conn: Arc<Conn>,
    pc_name: String,
    conn_id: u64,
    rank: u8,
    server_id: String,
    pairing_attempt: bool,
    category: PskCategory,
    peer: std::net::IpAddr,
}

struct Shared {
    opts: SourceOptions,
    name: Mutex<String>,
    /// The listening socket, until `stop` takes it: dropping it there gives
    /// the port back before `stop` returns.
    listener: Mutex<Option<TcpListener>>,
    hub: Arc<StreamHub>,
    store: Arc<dyn SendspinStore>,
    stop: AtomicBool,
    next_conn: AtomicU64,
    /// How many times a paired server has connected.
    arrivals: AtomicU64,
    /// Open connections on the listener.
    slots: Arc<ConnectionSlots>,
    state: Mutex<SourceState>,
    /// Code on display for an in-progress dynamic pairing: its connection,
    /// the code, the server, and when the attempt ends at the latest.
    code: Mutex<Option<(u64, String, String, Instant)>>,
    admitted: Mutex<Option<Admitted>>,
    last_event: Mutex<Option<(String, Instant)>>,
}

/// A running source service. Dropping it stops everything.
pub struct SourceService {
    shared: Arc<Shared>,
    mdns_fullname: Option<String>,
    port: u16,
    /// Why it doesn't listen on the port it was asked for, if it doesn't.
    refused: Option<PortRefusal>,
}

/// How long after this app gave a port back it counts as its own: Windows
/// can take a moment to be done with a connection that was just closed.
const OWN_PORT_GRACE: Duration = Duration::from_secs(2);

/// How long a start waits for a port this app gave back within
/// [`OWN_PORT_GRACE`] while it is still in use.
const OWN_PORT_WAIT: Duration = Duration::from_millis(250);

/// Ports this process stopped listening on lately, and when.
static GIVEN_BACK: Mutex<Vec<(u16, Instant)>> = Mutex::new(Vec::new());

/// Note that this process stopped listening on `port`.
fn note_given_back(port: u16) {
    let now = Instant::now();
    let mut given = GIVEN_BACK.lock().unwrap_or_else(|e| e.into_inner());
    given.retain(|(p, at)| *p != port && now.saturating_duration_since(*at) < OWN_PORT_GRACE);
    given.push((port, now));
}

/// Whether this process gave `port` back less than [`OWN_PORT_GRACE`]
/// before `now`.
fn given_back_lately(port: u16, now: Instant) -> bool {
    let given = GIVEN_BACK.lock().unwrap_or_else(|e| e.into_inner());
    given.iter().any(|(p, at)| *p == port && now.saturating_duration_since(*at) < OWN_PORT_GRACE)
}

/// A listener on `port`; when that port can't be bound, one on a port the
/// system picks, so the input keeps working for a Music Assistant that
/// finds it through mDNS, and why `port` couldn't be had. A port in use is
/// waited for only when this app itself gave it back a moment ago (see
/// [`OWN_PORT_GRACE`]); `stop` gives the port back before it returns, so
/// otherwise a port that is taken is another program's.
fn bind_listener(port: u16) -> std::io::Result<(TcpListener, Option<PortRefusal>)> {
    let ours = given_back_lately(port, Instant::now());
    bind_listener_with(port, &|p| TcpListener::bind(("0.0.0.0", p)), ours)
}

/// [`bind_listener`] with `bind`; `ours`: this app gave `port` back a
/// moment ago.
fn bind_listener_with(
    port: u16,
    bind: &dyn Fn(u16) -> std::io::Result<TcpListener>,
    ours: bool,
) -> std::io::Result<(TcpListener, Option<PortRefusal>)> {
    let in_use = |e: &std::io::Error| e.kind() == std::io::ErrorKind::AddrInUse;
    let mut error = match bind(port) {
        Ok(listener) => return Ok((listener, None)),
        Err(e) if port == 0 => return Err(e),
        Err(e) => e,
    };
    let mut still_closing = false;
    if in_use(&error) && ours {
        let deadline = Instant::now() + OWN_PORT_WAIT;
        while in_use(&error) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            match bind(port) {
                Ok(listener) => return Ok((listener, None)),
                Err(e) => error = e,
            }
        }
        still_closing = in_use(&error);
    }
    warn!(
        "Sendspin source: port {port} isn't available ({error}); listening on another port, which \
         Music Assistant finds on this network but can't be given by address"
    );
    let why = if still_closing {
        PortRefusal::StillClosing
    } else if in_use(&error) {
        PortRefusal::InUse
    } else {
        PortRefusal::Unavailable(error.to_string())
    };
    Ok((bind(0)?, Some(why)))
}

/// Why the input doesn't listen on the port it was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortRefusal {
    /// Another program listens on it.
    InUse,
    /// This input listened on it a moment ago, and Windows wasn't done with
    /// it yet.
    StillClosing,
    /// Binding it failed otherwise (Windows reserves port ranges for
    /// Hyper-V and the like, say); the system's words.
    Unavailable(String),
}

impl SourceService {
    pub(crate) fn output_changed(&self, selected: bool) {
        let admitted = self.shared.admitted.lock().unwrap().as_ref().map(|a| (a.conn_id, a.conn.clone()));
        if let Some((id, conn)) = admitted {
            if !selected { conn.stop_stream(&self.shared, id); }
            if conn.source_active.load(Ordering::SeqCst) && conn.synced() && !conn.quiet.load(Ordering::SeqCst) {
                conn.send_state();
            }
        }
    }

    /// Bind the listener, advertise, and start accepting servers.
    pub fn start(opts: SourceOptions, hub: Arc<StreamHub>, store: Arc<dyn SendspinStore>) -> Result<SourceService> {
        // Make sure our identity + pairing PSK exist before advertising.
        store.update(&mut |c: &mut SendspinConfig| {
            let (_, a) = c.ensure_client_key();
            let (_, b) = c.ensure_pairing_psk();
            a || b
        });
        let (listener, refused) = bind_listener(opts.port).context("binding the Sendspin source listener")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            name: Mutex::new(opts.name.clone()),
            opts: opts.clone(),
            listener: Mutex::new(Some(listener)),
            hub,
            store,
            stop: AtomicBool::new(false),
            next_conn: AtomicU64::new(1),
            arrivals: AtomicU64::new(0),
            slots: Arc::new(ConnectionSlots::default()),
            state: Mutex::new(SourceState::Waiting),
            code: Mutex::new(None),
            admitted: Mutex::new(None),
            last_event: Mutex::new(None),
        });
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("sendspin-source-accept".into())
            .spawn(move || accept_loop(sh))?;
        let mdns_fullname = match opts.advertise.then(|| mdns::register_client(&opts.name, &opts.name, port)) {
            None => None,
            Some(Ok(f)) => Some(f),
            Some(Err(e)) => {
                warn!("Sendspin source: mDNS advertisement failed: {:#}", e);
                *shared.state.lock().unwrap() = SourceState::Failed(format!("mDNS advertisement failed: {:#}", e));
                None
            }
        };
        info!("Sendspin source listening on port {} as {:?}", port, opts.name);
        Ok(SourceService {
            shared,
            mdns_fullname,
            port,
            refused,
        })
    }

    /// The name given in our hello, and the identity and address of its recipient.
    pub fn connected_names(&self) -> Option<(String, String, std::net::IpAddr)> {
        self.shared.admitted.lock().unwrap().as_ref().map(|a| (a.pc_name.clone(), a.server_id.clone(), a.peer))
    }

    /// Update discovery in place. An established session keeps its socket,
    /// and the next hello carries the new name.
    pub fn rename(&mut self, name: &str) {
        *self.shared.name.lock().unwrap() = name.to_string();
        if self.shared.opts.advertise {
            match mdns::register_client(&self.shared.opts.name, name, self.port) {
                Ok(fullname) => self.mdns_fullname = Some(fullname),
                Err(e) => warn!("couldn't update the Music Assistant discovery name: {e}"),
            }
        }
    }

    /// The port it listens on: the one asked for, unless another program
    /// held that one.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The port it was asked to listen on.
    pub fn wanted_port(&self) -> u16 {
        self.shared.opts.port
    }

    /// Why it doesn't listen on [`wanted_port`](Self::wanted_port), if it
    /// doesn't.
    pub fn port_refusal(&self) -> Option<PortRefusal> {
        self.refused.clone()
    }

    pub fn state(&self) -> SourceState {
        self.shared.state.lock().unwrap().clone()
    }

    /// How many times a paired server has connected. A new number while
    /// the state stays connected says the server connected again.
    pub fn arrivals(&self) -> u64 {
        self.shared.arrivals.load(Ordering::SeqCst)
    }

    /// Tests that need no server say what the input's state is. Saying it
    /// is connected counts as a server connecting.
    #[cfg(test)]
    pub(crate) fn set_state(&self, state: SourceState) {
        if matches!(state, SourceState::Connected { .. }) {
            self.shared.arrivals.fetch_add(1, Ordering::SeqCst);
        }
        *self.shared.state.lock().unwrap() = state;
    }

    /// The 6-digit code to show while a server is pairing with us: the
    /// code, the server, and when the attempt ends at the latest.
    pub fn pairing_code(&self) -> Option<(String, String, Instant)> {
        self.shared.code.lock().unwrap().as_ref().filter(|(_, _, _, until)| *until > Instant::now()).map(|(_, c, s, until)| (c.clone(), s.clone(), *until))
    }

    /// Puts a code on display as a pairing attempt does.
    #[cfg(test)]
    pub(crate) fn set_pairing_code(&self, code: Option<(String, String, Instant)>) {
        *self.shared.code.lock().unwrap() = code.map(|(c, s, until)| (0, c, s, until));
    }

    /// A short status note (pairing results etc.), with its time.
    pub fn last_event(&self) -> Option<(String, Instant)> {
        self.shared.last_event.lock().unwrap().clone()
    }

    /// Address of the paired server currently connected, if any.
    pub fn paired_server_ip(&self) -> Option<std::net::IpAddr> {
        self.shared
            .admitted
            .lock()
            .unwrap()
            .as_ref()
            .filter(|a| a.category == PskCategory::LongTerm)
            .map(|a| a.peer)
    }

    /// Forget this server and end its connection while admission is locked.
    pub fn unpair(&self, id: &str) -> bool {
        let sh = &self.shared;
        let mut admitted = sh.admitted.lock().unwrap();
        sh.store.update(&mut |c| c.forget_server(id));
        if admitted.as_ref().is_some_and(|a| a.server_id == id) {
            let a = admitted.take().unwrap();
            *sh.state.lock().unwrap() = SourceState::Waiting;
            let _ = a.conn.writer.send_json(&proto::client_goodbye("unpaired"));
            a.conn.writer.close();
            return true;
        }
        false
    }

    /// The pairing token to paste into Music Assistant.
    pub fn pairing_token(&self) -> String {
        pairing_token(&*self.shared.store)
    }

    /// Stop accepting and advertising, and end the connection. The port
    /// is free again when this returns.
    pub fn stop(&self) {
        if self.shared.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.shared.listener.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
            note_given_back(self.port);
        }
        if let Some(f) = &self.mdns_fullname {
            mdns::unregister(f);
        }
        if let Some(a) = self.shared.admitted.lock().unwrap().take() {
            let _ = a.conn.writer.send_json(&proto::client_goodbye("shutdown"));
            a.conn.writer.close();
        }
    }
}

impl Drop for SourceService {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The pairing token for our client identity + pairing PSK.
pub fn pairing_token(store: &dyn SendspinStore) -> String {
    let mut token = String::new();
    store.update(&mut |c: &mut SendspinConfig| {
        let (k, a) = c.ensure_client_key();
        let (p, b) = c.ensure_pairing_psk();
        token = keys::encode_pairing_token(&x25519_public(&k), &p);
        a || b
    });
    token
}

/// Closes a connection's socket.
type Close = Box<dyn FnOnce() + Send>;

/// The listener's connection slots: [`MAX_CONNECTIONS`] in all, at most
/// [`MAX_CONNECTIONS_PER_ADDRESS`] of them for one address.
///
/// Slots are taken before anyone is authenticated, and one host can use
/// several addresses, so the per-address share alone can't keep the
/// listener from filling up with connections that are reopened before
/// the admission deadline. When it is full, a new connection takes over
/// the slot of one that hasn't been admitted, which is closed: the oldest
/// such connection of the address holding the most of them. A flood that
/// holds two or more slots from any one address therefore replaces its
/// own connections, and a server's single connection stays. A flood with
/// a different address for each connection ranks every address alike, and
/// then the oldest goes, which can be a server's handshake still in
/// progress: nothing tells the two apart before the handshake ends.
#[derive(Default)]
struct ConnectionSlots {
    held: Mutex<Vec<Held>>,
}

/// One open connection's slot.
struct Held {
    conn_id: u64,
    addr: std::net::IpAddr,
    since: Instant,
    /// Closes the connection when its slot goes to a newer one.
    close: Close,
}

impl ConnectionSlots {
    /// A slot for connection `conn_id` from `addr`, which `close` closes,
    /// or None while that address holds its share. `admitted` is the
    /// connection admitted now, if any. While the listener is full the
    /// slot is taken over from a connection that hasn't been admitted,
    /// which is returned for the caller to close. The slot is given back
    /// when the returned [`Slot`] drops, however the connection ends.
    fn take(
        self: &Arc<Self>,
        conn_id: u64,
        addr: std::net::IpAddr,
        close: Close,
        admitted: Option<u64>,
    ) -> Option<(Slot, Option<Held>)> {
        let addr = crate::stream_gate::canonical_ip(addr);
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.iter().filter(|h| h.addr == addr).count() >= MAX_CONNECTIONS_PER_ADDRESS {
            return None;
        }
        let replaced = if held.len() >= MAX_CONNECTIONS {
            let i = make_way(&held, admitted)?;
            Some(held.swap_remove(i))
        } else {
            None
        };
        held.push(Held { conn_id, addr, since: Instant::now(), close });
        Some((Slot { slots: self.clone(), conn_id }, replaced))
    }

    /// Whether connection `conn_id` still holds its slot: false once a
    /// newer connection has taken it over.
    fn holds(&self, conn_id: u64) -> bool {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|h| h.conn_id == conn_id)
    }
}

/// A slot for connection `conn_id` from `addr` (see
/// [`ConnectionSlots::take`]), taken while admission can't change, so the
/// connection admitted at that moment is never the one that makes way.
/// [`admit`] admits only a connection that still holds its slot, so the
/// one that made way isn't admitted afterwards either, even when its
/// handshake ends before the caller has closed it.
fn take_slot(sh: &Shared, conn_id: u64, addr: std::net::IpAddr, close: Close) -> Option<(Slot, Option<Held>)> {
    let admitted = sh.admitted.lock().unwrap();
    sh.slots.take(conn_id, addr, close, admitted.as_ref().map(|a| a.conn_id))
}

/// Which connection in `held` gives up its slot to a new one: among those
/// not `admitted`, the oldest of the address holding the most of them.
fn make_way(held: &[Held], admitted: Option<u64>) -> Option<usize> {
    let open = |h: &Held| Some(h.conn_id) != admitted;
    let share = |addr: std::net::IpAddr| held.iter().filter(|h| open(h) && h.addr == addr).count();
    held.iter()
        .enumerate()
        .filter(|(_, h)| open(h))
        .max_by_key(|(_, h)| (share(h.addr), std::cmp::Reverse((h.since, h.conn_id))))
        .map(|(i, _)| i)
}

/// A connection slot held by one connection.
struct Slot {
    slots: Arc<ConnectionSlots>,
    conn_id: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut held = self.slots.held.lock().unwrap_or_else(|e| e.into_inner());
        // Gone already if a newer connection took the slot over.
        let gone = held.iter().position(|h| h.conn_id == self.conn_id).map(|i| held.swap_remove(i));
        drop(held);
        drop(gone);
    }
}

fn accept_loop(sh: Arc<Shared>) {
    while !sh.stop.load(Ordering::SeqCst) {
        // The lock is held only for the accept, which doesn't block.
        let accepted = match sh.listener.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(listener) => listener.accept(),
            None => break,
        };
        match accepted {
            Ok((stream, peer)) => {
                // Handed out in accept order, so they also order connections by age.
                let conn_id = sh.next_conn.fetch_add(1, Ordering::SeqCst);
                let Ok(handle) = stream.try_clone() else {
                    debug!("Sendspin source: refusing {} (can't keep a handle on the connection)", peer);
                    continue;
                };
                let close: Close = Box::new(move || {
                    let _ = handle.shutdown(std::net::Shutdown::Both);
                });
                let Some((slot, replaced)) = take_slot(&sh, conn_id, peer.ip(), close) else {
                    debug!("Sendspin source: refusing {} (too many connections from that address)", peer);
                    drop(stream);
                    continue;
                };
                if let Some(old) = replaced {
                    debug!(
                        "Sendspin source: all {} connections are taken; closing connection {} from {} \
                         (open {:?}, not admitted) for one from {}",
                        MAX_CONNECTIONS,
                        old.conn_id,
                        old.addr,
                        old.since.elapsed(),
                        peer
                    );
                    (old.close)();
                }
                let _ = stream.set_nonblocking(false);
                let sh2 = sh.clone();
                // The thread owns the slot. If the thread can't start, the
                // closure is dropped and the slot with it.
                let spawned = std::thread::Builder::new()
                    .name("sendspin-source-conn".into())
                    .spawn(move || {
                        let _slot = slot;
                        if let Err(e) = handle_socket(&sh2, conn_id, stream, peer) {
                            debug!("Sendspin source connection from {} ended: {:#}", peer, e);
                        }
                    });
                if let Err(e) = spawned {
                    warn!("Sendspin source: can't start a thread for {}: {}", peer, e);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                warn!("Sendspin source accept failed: {}", e);
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn handle_socket(sh: &Arc<Shared>, conn_id: u64, stream: TcpStream, peer: SocketAddr) -> Result<()> {
    let ended = Arc::new(AtomicBool::new(false));
    if let Ok(s) = stream.try_clone() {
        spawn_admission_deadline(sh.clone(), conn_id, s, ended.clone());
    }
    let result = match super::ws::accept(stream, mdns::DEFAULT_PATH, Duration::from_secs(10)) {
        Ok(super::ws::Accepted::WebSocket(r, w)) => run_connection(sh, conn_id, r, w, peer),
        Ok(super::ws::Accepted::Rejected(what)) => Err(anyhow!("not a Sendspin request: {}", what)),
        Err(e) => Err(e),
    };
    ended.store(true, Ordering::SeqCst);
    // Release admission (if we held it) and reset the GUI state.
    {
        let mut adm = sh.admitted.lock().unwrap();
        if adm.as_ref().map(|a| a.conn_id) == Some(conn_id) {
            *adm = None;
            *sh.state.lock().unwrap() = SourceState::Waiting;
        }
    }
    {
        let mut code = sh.code.lock().unwrap();
        if code.as_ref().map(|(id, ..)| *id) == Some(conn_id) {
            *code = None;
        }
    }
    result
}

/// Close a connection that has not been admitted (handshake plus first
/// activation) within [`ADMISSION_DEADLINE`], so idle or trickling peers
/// cannot hold the listener's connection slots.
fn spawn_admission_deadline(sh: Arc<Shared>, conn_id: u64, stream: TcpStream, ended: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("sendspin-source-deadline".into()).spawn(move || {
        let deadline = Instant::now() + ADMISSION_DEADLINE;
        while Instant::now() < deadline {
            if ended.load(Ordering::SeqCst) || sh.stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let admitted = sh.admitted.lock().unwrap().as_ref().map(|a| a.conn_id) == Some(conn_id);
        if !admitted && !ended.load(Ordering::SeqCst) {
            debug!("Sendspin source: closing connection {} (not admitted in time)", conn_id);
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
}

fn note(sh: &Shared, msg: impl Into<String>) {
    let m = msg.into();
    info!("Sendspin source: {}", m);
    *sh.last_event.lock().unwrap() = Some((m, Instant::now()));
}

/// Resolve a `psk_id` against our pairing PSK and long-term records.
fn make_resolver(store: Arc<dyn SendspinStore>) -> impl Fn(&str, Option<PskCategory>) -> Option<(ResolvedPsk, Option<String>)> + Send + Sync + Clone {
    move |psk_id: &str, cat: Option<PskCategory>| {
        let cfg = store.snapshot();
        if let Some(p) = cfg.pairing_psk.as_deref().and_then(|s| b64url_32(s).ok()) {
            let r = ResolvedPsk::new(p, PskCategory::Pairing);
            if r.psk_id == psk_id && cat.map(|c| c == PskCategory::Pairing).unwrap_or(true) {
                return Some((r, None));
            }
        }
        if cat.map(|c| c == PskCategory::LongTerm).unwrap_or(true) {
            for rec in &cfg.server_pairings {
                if let Ok(p) = b64url_32(&rec.psk) {
                    let r = ResolvedPsk::new(p, PskCategory::LongTerm);
                    if r.psk_id == psk_id {
                        return Some((r, Some(rec.server_id.clone())));
                    }
                }
            }
        }
        None
    }
}

/// Mutable per-connection state shared with helper threads.
struct Conn {
    writer: Arc<ChannelWriter>,
    filter: Mutex<TimeFilter>,
    alive: AtomicBool,
    /// Suppress time-sync sends (pairing exchange in progress).
    quiet: AtomicBool,
    /// A time request went out and nothing has come from the server since.
    asked: AtomicBool,
    dialect: Dialect,
    /// Source role active on this connection.
    source_active: AtomicBool,
    /// Initial client/state sent for the current activation.
    state_sent: AtomicBool,
    stream: Mutex<StreamCtl>,
    /// Latest signal estimate (None until the first audio frame).
    signal: Mutex<Option<bool>>,
    /// Shared with [`SourceOptions::output_selected`].
    selected: Arc<AtomicUsize>,
}

#[derive(Default)]
struct StreamCtl {
    delivered: bool,
    start_pending: bool,
    open: bool,
    /// Bumped on every (re)start so the sender re-anchors timestamps.
    generation: u64,
}

impl Conn {
    fn new(writer: Arc<ChannelWriter>, dialect: Dialect, selected: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            writer,
            filter: Mutex::new(TimeFilter::default()),
            alive: AtomicBool::new(true),
            quiet: AtomicBool::new(false),
            asked: AtomicBool::new(false),
            dialect,
            source_active: AtomicBool::new(false),
            state_sent: AtomicBool::new(false),
            stream: Mutex::new(StreamCtl::default()),
            signal: Mutex::new(None),
            selected,
        })
    }

    fn synced(&self) -> bool {
        self.filter.lock().unwrap().is_synchronized()
    }

    fn is_selected(&self) -> bool {
        self.selected.load(Ordering::SeqCst) > 0
    }

    fn send_state(&self) {
        let selected = self.is_selected();
        let signal = selected && self.signal.lock().unwrap().unwrap_or(false);
        let _ = self.writer.send_json(&proto::client_state_source(selected, Some(signal)));
        self.state_sent.store(true, Ordering::SeqCst);
    }

    fn start_stream(&self, st: &mut StreamCtl) -> Result<()> {
        if !self.is_selected() { return Ok(()); }
        if st.open {
            return Ok(());
        }
        let fmt = AudioFormat {
            codec: "pcm".into(),
            sample_rate: WIRE_SAMPLE_RATE,
            channels: WIRE_CHANNELS,
            bit_depth: 16,
        };
        self.writer.send_json(&proto::client_stream_start(self.dialect, &fmt, None))?;
        st.delivered = false;
        st.open = true;
        st.generation += 1;
        Ok(())
    }

    fn stop_stream(&self, sh: &Shared, id: u64) {
        let mut st = self.stream.lock().unwrap();
        st.start_pending = false;
        if st.open {
            st.open = false;
            st.delivered = false;
            let admitted = sh.admitted.lock().unwrap();
            if admitted.as_ref().is_some_and(|a| a.conn_id == id) {
                if let SourceState::Connected { streaming, .. } = &mut *sh.state.lock().unwrap() {
                    *streaming = false;
                }
            }
            let _ = self.writer.send_json(&proto::client_stream_end(self.dialect));
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_connection(sh: &Arc<Shared>, conn_id: u64, r: super::ws::WsReader, w: Arc<super::ws::WsWriter>, peer: SocketAddr) -> Result<()> {
    let cfg = sh.store.snapshot();
    let client_priv = cfg
        .client_key
        .as_deref()
        .and_then(|k| b64url_32(k).ok())
        .ok_or_else(|| anyhow!("no client identity"))?;
    let resolver = make_resolver(sh.store.clone());
    let hs = handshake::client_handshake(r, w, &client_priv, Suite::ChaChaPoly, &resolver, Duration::from_secs(30))
        .context("handshake")?;
    let dialect = if hs.server_sends_psk_category { Dialect::Spec } else { Dialect::V9 };
    let server_id = hs.server_id.clone();
    let suite = hs.suite;
    info!(
        "Sendspin source: server {} connected from {} (key: {:?}, dialect {:?})",
        server_id.chars().take(8).collect::<String>(),
        peer,
        hs.psk.category,
        dialect
    );
    if hs.psk.category == PskCategory::LongTerm {
        let sid = server_id.clone();
        sh.store.update(&mut |c: &mut SendspinConfig| {
            c.touch_server_pairing(&sid, unix_now());
            true
        });
    }

    let mut category = hs.psk.category;
    let mut matched_psk_id = hs.psk.psk_id.clone();
    let h_shared = Arc::new(Mutex::new(hs.handshake_hash));
    let writer = hs.writer.clone();

    // The pump performs re-handshakes inline (key switch point).
    let hook = {
        let writer = writer.clone();
        let h_shared = h_shared.clone();
        let server_id = server_id.clone();
        let resolver = resolver.clone();
        Box::new(move |reader: &mut super::channel::ChannelReader, msg: &Value| {
            let prev = *h_shared.lock().unwrap();
            // No application messages from now until the next activation.
            writer.set_rekeying(true);
            let res = handshake::client_rehandshake(reader, &writer, msg, &prev, &server_id, &client_priv, suite, &resolver);
            Some(Event::Rehandshake(match res {
                Ok((psk, h)) => {
                    *h_shared.lock().unwrap() = h;
                    Ok((psk, h))
                }
                Err(e) => Err(format!("{:#}", e)),
            }))
        })
    };
    let events = spawn_pump(hs.reader, "source", hook);

    let conn = Conn::new(writer.clone(), dialect, sh.opts.output_selected.clone());
    let _alive_guard = AliveGuard(conn.clone());
    let _close_guard = CloseGuard(writer.clone());

    let pc_name = sh.name.lock().unwrap().clone();

    // server/hello → client/hello.
    let hello = expect(&events, "server/hello", Duration::from_secs(10))?;
    let mut server_name =
        proto::peer_name(payload(&hello).get("name").and_then(Value::as_str).unwrap_or("Sendspin server"));
    send_hello(sh, &conn, category == PskCategory::LongTerm, &pc_name)?;

    let mut active_roles: Vec<String> = Vec::new();
    let mut admitted = false;
    let mut pairing_index: u32 = 0;
    let mut helpers_started = false;
    let mut silent = 0;
    // Whether the server has answered a time request on this connection.
    let mut answers = false;
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            let _ = writer.send_json(&proto::client_goodbye("shutdown"));
            writer.close();
            return Ok(());
        }
        let ev = match events.recv_timeout(POLL) {
            Ok(ev) => {
                silent = 0;
                conn.asked.store(false, Ordering::SeqCst);
                ev
            }
            Err(RecvTimeoutError::Timeout) => {
                silent = if answers && conn.asked.load(Ordering::SeqCst) { silent + 1 } else { 0 };
                if silent >= SILENT_POLLS {
                    info!("Sendspin source: {} stopped answering; closing the connection", server_name);
                    writer.close();
                    return Ok(());
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match ev {
            Event::Closed(err) => {
                if let Some(e) = err {
                    debug!("Sendspin source connection closed: {}", e);
                }
                return Ok(());
            }
            Event::Rehandshake(Err(e)) => bail!("re-handshake failed: {}", e),
            Event::Rehandshake(Ok((psk, _h))) => {
                category = psk.category;
                matched_psk_id = psk.psk_id.clone();
                pairing_index = 0;
                debug!("Sendspin source: re-handshake complete ({:?})", category);
            }
            Event::Binary { .. } => {}
            Event::Json { value, received_at } => match msg_type(&value) {
                "server/hello" => {
                    writer.set_rekeying(false);
                    // aiosendspin 9.x re-exchanges hellos after a re-handshake.
                    if let Some(n) = payload(&value).get("name").and_then(Value::as_str) {
                        server_name = proto::peer_name(n);
                    }
                    send_hello(sh, &conn, category == PskCategory::LongTerm, &pc_name)?;
                }
                "server/activate" => {
                    writer.set_rekeying(false);
                    let mut pending = Some(value);
                    while let Some(v) = pending.take() {
                        let act = proto::parse_activation(payload(&v));
                        if let Err(reason) = check_activation(category, &act) {
                            warn!("Sendspin source: refusing activation from {} ({})", server_name, reason);
                            let _ = writer.send_json(&proto::client_goodbye(reason));
                            writer.close();
                            return Ok(());
                        }
                        if !admitted {
                            if !admit(sh, conn_id, &act, category, &server_id, &pc_name, &conn, peer.ip()) {
                                let _ = writer.send_json(&proto::client_goodbye("concurrent_attempt"));
                                writer.close();
                                return Ok(());
                            }
                            admitted = true;
                        } else {
                            update_rank(sh, conn_id, &act, category);
                        }
                        if act.playback && category == PskCategory::LongTerm {
                            let sid = server_id.clone();
                            sh.store.update(&mut |c: &mut SendspinConfig| {
                                if c.last_playback_server.as_deref() != Some(sid.as_str()) {
                                    c.last_playback_server = Some(sid.clone());
                                    true
                                } else {
                                    false
                                }
                            });
                        }
                        if let Some(roles) = &act.active_roles {
                            active_roles = roles.clone();
                        }
                        let source_now = active_roles.iter().any(|r| r.starts_with("source@"));
                        let was = conn.source_active.swap(source_now, Ordering::SeqCst);
                        if was && !source_now {
                            conn.stop_stream(sh, conn_id);
                        }
                        if !source_now {
                            conn.state_sent.store(false, Ordering::SeqCst);
                        }
                        if act.pairing {
                            pairing_index += 1;
                            set_state(sh, conn_id, connection_state(category, &server_name, source_now, false));
                            let res = run_pairing(sh, conn_id, &conn, &events, &act, category, pairing_index, &h_shared, suite, &server_id, &server_name);
                            // The attempt is over, however it ended: it no
                            // longer holds off other servers.
                            end_pairing_attempt(sh, conn_id);
                            pending = res?;
                            continue;
                        }
                        // Steady state: helpers + availability.
                        if !helpers_started {
                            helpers_started = true;
                            spawn_time_sync(conn.clone());
                            spawn_audio(sh.clone(), conn.clone(), conn_id);
                        }
                        if source_now && conn.synced() {
                            conn.send_state();
                        }
                        let stream = conn.stream.lock().unwrap();
                        let st = connection_state(category, &server_name, source_now, stream.delivered);
                        set_state(sh, conn_id, st);
                    }
                }
                "server/time" => {
                    answers = true;
                    let p = payload(&value);
                    let (Some(t1), Some(t2), Some(t3)) = (
                        p.get("client_transmitted").and_then(Value::as_i64),
                        p.get("server_received").and_then(Value::as_i64),
                        p.get("server_transmitted").and_then(Value::as_i64),
                    ) else {
                        continue;
                    };
                    let t4 = instant_to_us(received_at);
                    let became_synced = {
                        let mut f = conn.filter.lock().unwrap();
                        let was = f.is_synchronized();
                        f.update_from_exchange(t1, t2, t3, t4);
                        !was && f.is_synchronized()
                    };
                    if became_synced && conn.source_active.load(Ordering::SeqCst) && !conn.state_sent.load(Ordering::SeqCst) {
                        conn.send_state();
                    }
                    let mut stream = conn.stream.lock().unwrap();
                    if became_synced && stream.start_pending && conn.source_active.load(Ordering::SeqCst) && conn.is_selected() {
                        stream.start_pending = false;
                        conn.start_stream(&mut stream)?;
                    }
                }
                "server/command" => {
                    if let Some(cmd) = payload(&value).get("source").and_then(|s| s.get("command")).and_then(Value::as_str) {
                        match cmd {
                            "start" if !conn.is_selected() => {
                                // Audio goes to Music Assistant only while it is the
                                // selected output; it is told the input is unavailable.
                                debug!("ignoring source start: Music Assistant is not the selected output");
                            }
                            "start" => {
                                if conn.source_active.load(Ordering::SeqCst) && conn.synced() {
                                    conn.start_stream(&mut conn.stream.lock().unwrap())?;
                                } else if conn.source_active.load(Ordering::SeqCst) {
                                    // Start as soon as the clock has synced.
                                    conn.stream.lock().unwrap().start_pending = conn.is_selected();
                                } else {
                                    debug!("ignoring source start: source role not active");
                                }
                            }
                            "stop" => {
                                conn.stop_stream(sh, conn_id);
                            }
                            _ => {}
                        }
                    }
                }
                "server/unpair" => {
                    if category == PskCategory::LongTerm {
                        let id = matched_psk_id.clone();
                        sh.store.update(&mut |c: &mut SendspinConfig| c.remove_server_pairing_by_psk_id(&id));
                        note(sh, format!("{} removed its pairing", server_name));
                        let _ = writer.send_json(&proto::client_goodbye("unpaired"));
                        writer.close();
                        return Ok(());
                    }
                }
                "pair/abort" | "server/pair-finalize" | "server/pair-init" | "server/pair-auth" | "server/pair-confirm" => {
                    // Leftovers from an attempt that already ended: discard.
                }
                other => debug!("Sendspin source: ignoring {}", other),
            },
        }
    }
}

/// Closes the socket when the handler returns on any path (the reader
/// thread would otherwise keep it open until the peer sends something).
struct CloseGuard(Arc<ChannelWriter>);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Marks the connection dead when the handler returns (helpers exit).
struct AliveGuard(Arc<Conn>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.alive.store(false, Ordering::SeqCst);
    }
}

fn send_hello(sh: &Shared, conn: &Conn, paired: bool, pc_name: &str) -> Result<()> {
    let params = proto::ClientHelloParams {
        name: pc_name,
        product_name: crate::PRODUCT_NAME,
        manufacturer: crate::PRODUCT_NAME,
        software_version: &sh.opts.software_version,
        paired,
        offer_dynamic_code: true,
        min_code_length: MIN_CODE_DIGITS,
    };
    conn.writer.send_json(&proto::client_hello_source(conn.dialect, &params))
}

fn expect(events: &Events, ty: &str, timeout: Duration) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Json { value, .. }) if msg_type(&value) == ty => return Ok(value),
            Ok(Event::Json { value, .. }) => bail!("expected {}, got {}", ty, msg_type(&value)),
            Ok(Event::Closed(e)) => bail!("closed while awaiting {}: {:?}", ty, e),
            Ok(_) => continue,
            Err(_) => bail!("timed out awaiting {}", ty),
        }
    }
}

/// Activation admissibility for our client (unpaired access disabled).
/// Returns the goodbye reason on rejection.
pub fn check_activation(category: PskCategory, act: &Activation) -> std::result::Result<(), &'static str> {
    if !act.other_activities.is_empty() {
        return Err("unauthorized");
    }
    if act.pairing && act.playback && category == PskCategory::LongTerm {
        return Err("unauthorized");
    }
    let has_roles = act.active_roles.as_ref().map(|r| !r.is_empty()).unwrap_or(false);
    if (act.playback || has_roles) && category != PskCategory::LongTerm {
        return Err(if category == PskCategory::Sentinel { "pairing_required" } else { "unauthorized" });
    }
    Ok(())
}

fn rank(act: &Activation) -> u8 {
    if act.playback {
        2
    } else if act.pairing {
        1
    } else {
        0
    }
}

/// One side of an admission decision.
struct Contender<'a> {
    conn_id: u64,
    rank: u8,
    category: PskCategory,
    server_id: &'a str,
    pairing_attempt: bool,
}

/// Multi-server admission (server-initiated rules, simplified): an
/// incoming connection whose first activation ranks at least as high as
/// the current one displaces it; a running pairing attempt is not
/// displaced, except that a paired server always displaces an unpaired
/// (Sentinel-keyed) connection and is never displaced by one, so a
/// stranger cannot lock Music Assistant out or kick it; between two idle connections the last-playback server wins.
fn may_displace(cur: &Contender<'_>, new: &Contender<'_>, last_playback: Option<&str>) -> bool {
    if cur.server_id == new.server_id || cur.conn_id == new.conn_id {
        // Same server reconnecting: replace silently.
        return true;
    }
    if new.category == PskCategory::LongTerm && cur.category == PskCategory::Sentinel {
        return true;
    }
    if cur.category == PskCategory::LongTerm && new.category != PskCategory::LongTerm {
        return false;
    }
    if cur.pairing_attempt || new.rank < cur.rank {
        return false;
    }
    if new.rank == 0 && cur.rank == 0 {
        let incoming_is_last = last_playback == Some(new.server_id);
        let current_is_last = last_playback == Some(cur.server_id);
        return incoming_is_last && !current_is_last;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn admit(sh: &Shared, conn_id: u64, act: &Activation, category: PskCategory, server_id: &str, pc_name: &str, conn: &Arc<Conn>, peer: std::net::IpAddr) -> bool {
    let mut adm = sh.admitted.lock().unwrap();
    // Its slot went to a newer connection, which is closing it (see
    // `take_slot`): it takes admission from no one.
    if !sh.slots.holds(conn_id) || (category == PskCategory::LongTerm && !sh.store.snapshot().server_pairings.iter().any(|p| p.server_id == server_id)) {
        return false;
    }
    let new_rank = rank(act);
    if let Some(cur) = adm.as_ref() {
        let current = Contender {
            conn_id: cur.conn_id,
            rank: cur.rank,
            category: cur.category,
            server_id: &cur.server_id,
            pairing_attempt: cur.pairing_attempt,
        };
        let new = Contender {
            conn_id,
            rank: new_rank,
            category,
            server_id,
            pairing_attempt: act.pairing,
        };
        let last = sh.store.snapshot().last_playback_server;
        if !may_displace(&current, &new, last.as_deref()) {
            return false;
        }
        if cur.conn_id != conn_id {
            let _ = cur.conn.writer.send_json(&proto::client_goodbye("another_server"));
            cur.conn.writer.close();
        }
    }
    let arrived = category == PskCategory::LongTerm && adm.as_ref().map(|a| a.conn_id) != Some(conn_id);
    *adm = Some(Admitted {
        conn: conn.clone(),
        pc_name: pc_name.into(),
        conn_id,
        rank: new_rank,
        server_id: server_id.to_string(),
        pairing_attempt: act.pairing,
        category,
        peer,
    });
    if arrived {
        sh.arrivals.fetch_add(1, Ordering::SeqCst);
    }
    true
}

fn update_rank(sh: &Shared, conn_id: u64, act: &Activation, category: PskCategory) {
    if let Some(a) = sh.admitted.lock().unwrap().as_mut() {
        if a.conn_id == conn_id {
            a.rank = rank(act);
            a.pairing_attempt = act.pairing;
            a.category = category;
        }
    }
}

fn end_pairing_attempt(sh: &Shared, conn_id: u64) {
    if let Some(a) = sh.admitted.lock().unwrap().as_mut() {
        if a.conn_id == conn_id && a.pairing_attempt {
            a.pairing_attempt = false;
            a.rank = 0;
        }
    }
}

fn connection_state(category: PskCategory, server: &str, source: bool, delivered: bool) -> SourceState {
    if category != PskCategory::LongTerm { return SourceState::NeedsPairing { server: server.into() }; }
    if source { SourceState::Connected { server: server.into(), streaming: delivered } }
    else { SourceState::PairedIdle { server: server.into() } }
}

fn set_state(sh: &Shared, conn_id: u64, st: SourceState) {
    let admitted = sh.admitted.lock().unwrap();
    if admitted.as_ref().is_some_and(|a| a.conn_id == conn_id) {
        *sh.state.lock().unwrap() = st;
    }
}

/// Run one pairing attempt. Returns a follow-up `server/activate` to
/// process (when the server left pairing without finalizing).
#[allow(clippy::too_many_arguments)]
fn run_pairing(
    sh: &Shared,
    conn_id: u64,
    conn: &Conn,
    events: &Events,
    act: &Activation,
    category: PskCategory,
    pairing_index: u32,
    h_shared: &Mutex<[u8; 32]>,
    suite: Suite,
    server_id: &str,
    server_name: &str,
) -> Result<Option<Value>> {
    let method = act.pairing_method;
    let fits = match method {
        Some(PairMethod::PairingPsk) => category == PskCategory::Pairing,
        Some(PairMethod::DynamicCode) => category != PskCategory::Pairing,
        _ => false,
    };
    if !fits {
        let _ = conn.writer.send_json(&super::channel::envelope("pair/abort", serde_json::json!({"reason": "method_not_supported"})));
        return Ok(None);
    }
    if method == Some(PairMethod::DynamicCode) && sh.store.snapshot().pairing_code_failures >= PAIRING_FAILURE_LIMIT {
        // Too many wrong codes: no code is derived or shown until the user
        // allows pairing again (the pairing token still works).
        let _ = conn.writer.send_json(&super::channel::envelope("pair/abort", serde_json::json!({"reason": "method_not_supported"})));
        note(sh, format!("Refused a pairing code attempt from {}: code pairing is paused after too many wrong codes", server_name));
        return Ok(None);
    }
    conn.quiet.store(true, Ordering::SeqCst);
    let ctx = PairingCtx {
        dialect: conn.dialect,
        writer: &conn.writer,
        events,
        handshake_hash: *h_shared.lock().unwrap(),
        pairing_index,
        suite,
    };
    let outcome = match method {
        Some(PairMethod::PairingPsk) => pairing::client_pairing_psk(&ctx),
        _ => {
            let digits = act.pin_length.unwrap_or(MIN_CODE_DIGITS).max(MIN_CODE_DIGITS);
            let show = |code: Option<(String, Instant)>| {
                if let Some((c, _)) = &code {
                    // Single-use and only valid for this attempt; logged so
                    // a headless install can still be paired.
                    info!("Sendspin source: pairing code for {} is {}", server_name, c);
                }
                *sh.code.lock().unwrap() = code.map(|(c, until)| (conn_id, c, server_name.to_string(), until));
            };
            pairing::client_dynamic_code(&ctx, digits, &show)
        }
    };
    conn.quiet.store(false, Ordering::SeqCst);
    match outcome? {
        PairOutcome::Finalized { long_term_psk } => {
            let rec = ServerPairing {
                server_id: server_id.to_string(),
                psk: b64url(&long_term_psk),
                server_name: Some(server_name.to_string()),
                last_used_unix: unix_now(),
            };
            sh.store.update(&mut |c: &mut SendspinConfig| {
                c.store_server_pairing(rec.clone());
                c.pairing_code_failures = 0;
                true
            });
            note(sh, format!("Paired with {}", server_name));
            Ok(None)
        }
        PairOutcome::CodeMismatch => {
            let mut failures = 0;
            sh.store.update(&mut |c: &mut SendspinConfig| {
                c.pairing_code_failures = c.pairing_code_failures.saturating_add(1);
                failures = c.pairing_code_failures;
                true
            });
            note(sh, format!("Pairing with {} failed: the code entered was wrong", server_name));
            if failures >= PAIRING_FAILURE_LIMIT {
                warn!("Sendspin source: {} wrong pairing codes; code pairing paused", failures);
            }
            // Each guess needs a new connection.
            bail!("wrong pairing code")
        }
        PairOutcome::Left(v) => Ok(Some(v)),
        PairOutcome::Aborted(reason) => {
            note(sh, format!("Pairing with {} ended: {}", server_name, reason.replace('_', " ")));
            Ok(None)
        }
    }
}

fn spawn_time_sync(conn: Arc<Conn>) {
    let _ = std::thread::Builder::new().name("sendspin-source-time".into()).spawn(move || {
        while conn.alive.load(Ordering::SeqCst) {
            // Nothing is sent, so nothing is owed, during a pairing exchange
            // or a change of keys.
            if !conn.quiet.load(Ordering::SeqCst) && !conn.writer.is_rekeying() {
                // Marked before the request goes out, so that its answer
                // can't be counted before the request is.
                conn.asked.store(true, Ordering::SeqCst);
                if conn.writer.send_json(&proto::client_time(now_us())).is_err() {
                    // A connection that can't carry a message is over.
                    conn.writer.close();
                    return;
                }
            }
            let wait = conn.filter.lock().unwrap().next_interval_ms();
            let until = Instant::now() + Duration::from_millis(wait);
            while Instant::now() < until {
                if !conn.alive.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
}

/// Capture timestamps. Servers expect them to be sample-continuous —
/// aiosendspin's source bridge inserts silence when a timestamp runs more
/// than a few milliseconds past the expected position and resets on a
/// large jump — so the timeline is the sample count since an anchor.
/// Frame arrival (jittery by scheduling) only steers it: a low-passed
/// error slews the anchor in sub-millisecond steps, which absorbs drift
/// between the audio clock and ours, and only a real stall (half a second)
/// re-anchors.
struct CaptureClock {
    anchor_us: Option<f64>,
    frames: u64,
    err_ema_us: f64,
}

const CLOCK_REANCHOR_US: f64 = 500_000.0;
const CLOCK_SLEW_THRESHOLD_US: f64 = 15_000.0;
const CLOCK_SLEW_STEP_US: f64 = 200.0;

impl CaptureClock {
    fn new() -> Self {
        Self {
            anchor_us: None,
            frames: 0,
            err_ema_us: 0.0,
        }
    }

    fn position_us(&self) -> f64 {
        self.anchor_us.unwrap_or(0.0) + self.frames as f64 * 1e6 / WIRE_SAMPLE_RATE as f64
    }

    /// `measured_start_us`: local time the first sample of the next chunk
    /// was (approximately) captured. Returns that chunk's timestamp.
    fn next(&mut self, measured_start_us: i64, chunk_frames: usize) -> i64 {
        let measured = measured_start_us as f64;
        match self.anchor_us {
            None => self.reanchor(measured),
            Some(_) => {
                let err = measured - self.position_us();
                if err.abs() > CLOCK_REANCHOR_US {
                    self.reanchor(measured);
                } else {
                    self.err_ema_us = self.err_ema_us * 0.98 + err * 0.02;
                    if self.err_ema_us.abs() > CLOCK_SLEW_THRESHOLD_US {
                        let step = CLOCK_SLEW_STEP_US.copysign(self.err_ema_us);
                        self.anchor_us = self.anchor_us.map(|a| a + step);
                        self.err_ema_us -= step;
                    }
                }
            }
        }
        let out = self.position_us().round() as i64;
        self.frames += chunk_frames as u64;
        out
    }

    /// Frames dropped before sending: the timeline moves on by exactly
    /// their duration (a true gap the server fills with silence).
    fn skip(&mut self, frames: usize) {
        if self.anchor_us.is_some() {
            self.frames += frames as u64;
        }
    }

    fn reanchor(&mut self, measured: f64) {
        self.anchor_us = Some(measured);
        self.frames = 0;
        self.err_ema_us = 0.0;
    }
}

/// Scale 16-bit little-endian samples to `level` (0–100) on the same
/// curve as Windows' slider for this app's output; 100 leaves them as they
/// are.
pub(crate) fn scale_to_level(bytes: &mut [u8], level: u8) {
    if level >= 100 {
        return;
    }
    let gain = if level == 0 {
        0.0
    } else {
        10f32.powf(crate::volume_sync::sonos_to_millibels(level as u32) as f32 / 2000.0)
    };
    for s in bytes.chunks_exact_mut(2) {
        let v = i16::from_le_bytes([s[0], s[1]]) as f32 * gain;
        s.copy_from_slice(&(v.round() as i16).to_le_bytes());
    }
}

fn spawn_audio(sh: Arc<Shared>, conn: Arc<Conn>, conn_id: u64) {
    let _ = std::thread::Builder::new().name("sendspin-source-audio".into()).spawn(move || {
        let rx: Receiver<PcmFrame> = sh.hub.subscribe();
        let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_FRAMES * BYTES_PER_FRAME * 2);
        let mut clock = CaptureClock::new();
        let mut generation = 0u64;
        let mut last_loud: Option<Instant> = None;
        let mut reported_signal: Option<(bool, bool)> = None;
        while conn.alive.load(Ordering::SeqCst) {
            let frame = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(f) => f,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let arrived = now_us();
            let bytes = &frame.0[..];
            // Line sensing.
            let loud = bytes
                .chunks_exact(2)
                .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > SIGNAL_THRESHOLD as u16);
            if loud {
                last_loud = Some(Instant::now());
            }
            let present = last_loud.map(|t| t.elapsed() < SIGNAL_ABSENT_AFTER).unwrap_or(false);
            *conn.signal.lock().unwrap() = Some(present);
            let selected = conn.is_selected();
            let reported = (selected, selected && present);
            if reported_signal != Some(reported) && conn.source_active.load(Ordering::SeqCst) && conn.synced() && !conn.quiet.load(Ordering::SeqCst) {
                reported_signal = Some(reported);
                conn.send_state();
            }

            // Streaming: audio goes to Music Assistant only while it is the
            // selected output.
            let mut st = conn.stream.lock().unwrap();
            if !st.open || !conn.is_selected() {
                pending.clear();
                continue;
            }
            if st.generation != generation {
                generation = st.generation;
                pending.clear();
                clock = CaptureClock::new();
            }
            let frame_frames = bytes.len() / BYTES_PER_FRAME;
            // Local time of the first sample still pending.
            let pending_frames = pending.len() / BYTES_PER_FRAME;
            pending.extend_from_slice(&bytes[..frame_frames * BYTES_PER_FRAME]);
            let first_sample_us = arrived - ((pending_frames + frame_frames) as i64 * 1_000_000 / WIRE_SAMPLE_RATE as i64);
            // Bound backlog after a stall (spec: drop stale audio rather than
            // bursting it): keep at most ~300 ms.
            let max_bytes = (WIRE_SAMPLE_RATE as usize * 3 / 10) * BYTES_PER_FRAME;
            let mut start_us = first_sample_us;
            if pending.len() > max_bytes {
                let drop = pending.len() - max_bytes;
                let drop = drop - drop % BYTES_PER_FRAME;
                pending.drain(..drop);
                start_us += (drop / BYTES_PER_FRAME) as i64 * 1_000_000 / WIRE_SAMPLE_RATE as i64;
                clock.skip(drop / BYTES_PER_FRAME);
            }
            while pending.len() >= CHUNK_FRAMES * BYTES_PER_FRAME {
                let mut chunk: Vec<u8> = pending.drain(..CHUNK_FRAMES * BYTES_PER_FRAME).collect();
                scale_to_level(&mut chunk, sh.opts.level.load(Ordering::Relaxed));
                let local_ts = clock.next(start_us, CHUNK_FRAMES);
                start_us += CHUNK_FRAMES as i64 * 1_000_000 / WIRE_SAMPLE_RATE as i64;
                let server_ts = conn.filter.lock().unwrap().compute_server_time(local_ts);
                if conn.writer.send_binary(&proto::source_chunk(server_ts, &chunk)).is_err() {
                    return;
                }
                if !st.delivered {
                    let admitted = sh.admitted.lock().unwrap();
                    if admitted.as_ref().is_some_and(|a| a.conn_id == conn_id) {
                        if let SourceState::Connected { server, streaming } = &mut *sh.state.lock().unwrap() {
                            *streaming = true;
                            note(&sh, format!("{} started playing this PC's audio", server));
                        }
                        sh.store.update(&mut |c| c.note_played(unix_now()));
                    }
                    st.delivered = true;
                }
            }
            drop(st);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_on(port: u16) -> SourceService {
        let opts = SourceOptions {
            name: "PC".into(),
            port,
            software_version: "test".into(),
            advertise: false,
            output_selected: Arc::new(AtomicUsize::new(0)),
            level: Arc::new(std::sync::atomic::AtomicU8::new(100)),
        };
        SourceService::start(opts, StreamHub::new(), Arc::new(super::super::MemoryStore::default()))
            .unwrap()
    }

    fn free_port() -> u16 {
        TcpListener::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn a_port_another_program_holds_is_left_to_it() {
        let held = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let svc = start_on(port);
        assert_eq!(svc.wanted_port(), port);
        assert_ne!(svc.port(), port, "listens elsewhere");
        // And works there.
        TcpStream::connect(("127.0.0.1", svc.port())).unwrap();
        assert_eq!(svc.port_refusal(), Some(PortRefusal::InUse));
        svc.stop();
    }

    #[test]
    fn a_port_that_cannot_be_bound_for_another_reason_is_told_as_such() {
        // Windows refuses a port inside a range it reserved (os error 10013).
        let refuse = |p: u16| {
            if p == 8928 {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "reserved"))
            } else {
                TcpListener::bind(("127.0.0.1", p))
            }
        };
        let (listener, why) = bind_listener_with(8928, &refuse, true).unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), 8928);
        assert_eq!(why, Some(PortRefusal::Unavailable("reserved".into())));
        // A port that binds: no reason.
        let (_, why) = bind_listener_with(0, &refuse, false).unwrap();
        assert_eq!(why, None);
    }

    /// A bind that refuses the wanted port as in use `refusals` times,
    /// and counts its calls.
    fn in_use(refusals: usize) -> (std::cell::Cell<usize>, impl Fn(&std::cell::Cell<usize>, u16) -> std::io::Result<TcpListener>) {
        let bind = move |calls: &std::cell::Cell<usize>, p: u16| {
            calls.set(calls.get() + 1);
            if p == 8928 && calls.get() <= refusals {
                Err(std::io::Error::from(std::io::ErrorKind::AddrInUse))
            } else {
                TcpListener::bind(("127.0.0.1", if p == 8928 { 0 } else { p }))
            }
        };
        (std::cell::Cell::new(0), bind)
    }

    #[test]
    fn a_port_this_app_just_gave_back_is_waited_for_briefly() {
        // Windows may not be done with it yet (a connection that was just
        // closed): tried again, and taken.
        let (calls, bind) = in_use(2);
        let (_, why) = bind_listener_with(8928, &|p| bind(&calls, p), true).unwrap();
        assert_eq!((why, calls.get()), (None, 3));
        // Still not free after the wait: another port for now, and not
        // blamed on another program.
        let (calls, bind) = in_use(usize::MAX);
        let started = Instant::now();
        let (_, why) = bind_listener_with(8928, &|p| bind(&calls, p), true).unwrap();
        assert_eq!(why, Some(PortRefusal::StillClosing));
        assert!(started.elapsed() < Duration::from_secs(2));
        // A port this app didn't hold a moment ago: one try, then another
        // port at once.
        let (calls, bind) = in_use(usize::MAX);
        let (_, why) = bind_listener_with(8928, &|p| bind(&calls, p), false).unwrap();
        assert_eq!((why, calls.get()), (Some(PortRefusal::InUse), 2));
    }

    #[test]
    fn stopping_notes_the_port_it_gave_back() {
        let port = free_port();
        let svc = start_on(port);
        svc.stop();
        let now = Instant::now();
        assert!(given_back_lately(port, now));
        assert!(!given_back_lately(port, now + Duration::from_secs(3)));
        assert!(!given_back_lately(port.wrapping_add(1), now));
    }

    #[test]
    fn stopping_gives_the_port_back_before_it_returns() {
        let port = free_port();
        for i in 0..100 {
            let svc = start_on(port);
            assert_eq!(svc.port(), port, "start {i}");
            svc.stop();
            // Free the moment `stop` returns: turning the input off and on
            // lands on the same port.
            drop(TcpListener::bind(("0.0.0.0", port)).unwrap_or_else(|e| panic!("after stop {i}: {e}")));
        }
    }

    fn act(playback: bool, pairing: bool, roles: Option<Vec<&str>>) -> Activation {
        Activation {
            playback,
            pairing,
            active_roles: roles.map(|r| r.into_iter().map(String::from).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn activation_rules() {
        use PskCategory::*;
        assert!(check_activation(Sentinel, &act(false, false, Some(vec![]))).is_ok());
        assert!(check_activation(Sentinel, &act(false, true, Some(vec![]))).is_ok());
        assert_eq!(check_activation(Sentinel, &act(true, false, Some(vec!["source@v1"]))), Err("pairing_required"));
        assert_eq!(check_activation(Sentinel, &act(false, false, Some(vec!["source@v1"]))), Err("pairing_required"));
        assert_eq!(check_activation(Pairing, &act(true, false, None)), Err("unauthorized"));
        assert!(check_activation(Pairing, &act(false, true, Some(vec![]))).is_ok());
        assert!(check_activation(LongTerm, &act(true, false, Some(vec!["source@v1"]))).is_ok());
        let mut mgmt = act(false, false, None);
        mgmt.other_activities.push("management".into());
        assert_eq!(check_activation(LongTerm, &mgmt), Err("unauthorized"));
    }

    fn contender(conn_id: u64, rank: u8, category: PskCategory, server_id: &str, pairing_attempt: bool) -> Contender<'_> {
        Contender {
            conn_id,
            rank,
            category,
            server_id,
            pairing_attempt,
        }
    }

    #[test]
    fn admission_rules() {
        use PskCategory::*;
        // An unpaired pairing attempt holds off another unpaired server…
        let stranger = contender(1, 1, Sentinel, "x", true);
        assert!(!may_displace(&stranger, &contender(2, 1, Sentinel, "y", true), None));
        assert!(!may_displace(&stranger, &contender(2, 2, Pairing, "y", false), None));
        // …but never a server we are paired with.
        assert!(may_displace(&stranger, &contender(2, 0, LongTerm, "ma", false), None));
        // A paired server's pairing attempt is not displaced.
        let paired = contender(1, 1, LongTerm, "ma", true);
        assert!(!may_displace(&paired, &contender(2, 2, LongTerm, "ma2", false), None));
        // The same server reconnecting replaces itself.
        assert!(may_displace(&paired, &contender(3, 0, Sentinel, "ma", false), None));
        // An unpaired connection never displaces a paired one, even idle.
        let idle_paired = contender(1, 0, LongTerm, "ma", false);
        assert!(!may_displace(&idle_paired, &contender(2, 1, Sentinel, "x", true), None));
        assert!(!may_displace(&idle_paired, &contender(2, 1, Pairing, "x", true), None));
        // Idle vs idle: only the last playback server takes over.
        let idle = contender(1, 0, LongTerm, "a", false);
        assert!(!may_displace(&idle, &contender(2, 0, LongTerm, "b", false), Some("a")));
        assert!(may_displace(&idle, &contender(2, 0, LongTerm, "b", false), Some("b")));
        assert!(may_displace(&idle, &contender(2, 2, LongTerm, "b", false), None));
    }

    fn addr(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    /// The connections holding a slot.
    fn holders(slots: &ConnectionSlots) -> Vec<u64> {
        let mut ids: Vec<u64> = slots.held.lock().unwrap().iter().map(|h| h.conn_id).collect();
        ids.sort();
        ids
    }

    /// Take a slot for connection `id` from `from` while connection
    /// `admitted` is admitted: the slot, and the connection that had to
    /// make way, if one did.
    fn take(slots: &Arc<ConnectionSlots>, id: u64, from: &str, admitted: Option<u64>) -> Option<(Slot, Option<u64>)> {
        slots
            .take(id, addr(from), Box::new(|| {}), admitted)
            .map(|(slot, replaced)| (slot, replaced.map(|h| h.conn_id)))
    }

    #[test]
    fn one_address_cannot_take_every_connection_slot() {
        let slots = Arc::new(ConnectionSlots::default());
        let held: Vec<Slot> = (1..=MAX_CONNECTIONS_PER_ADDRESS as u64)
            .map(|id| take(&slots, id, "192.168.1.66", None).expect("under the per-address limit").0)
            .collect();
        assert!(take(&slots, 10, "192.168.1.66", None).is_none());
        // Its IPv4-mapped IPv6 form is the same address.
        assert!(take(&slots, 11, "::ffff:192.168.1.66", None).is_none());
        // Music Assistant, elsewhere, still gets in.
        let ma = take(&slots, 12, "192.168.1.20", None).expect("another address").0;
        assert_eq!(holders(&slots), [1, 2, 3, 4, 12]);
        drop(ma);
        drop(held);
        assert!(holders(&slots).is_empty());
    }

    #[test]
    fn a_full_listener_makes_room_by_closing_a_connection_not_yet_admitted() {
        let slots = Arc::new(ConnectionSlots::default());
        let (a, b) = ("192.168.1.66", "192.168.1.67");
        // One host's two addresses hold 4 + 4 slots, and connection 1 is
        // the admitted one.
        let admitted = Some(1);
        let mut held = Vec::new();
        for id in 1..=8 {
            let (slot, replaced) = take(&slots, id, if id <= 4 { a } else { b }, admitted).expect("a free slot");
            assert_eq!(replaced, None);
            held.push(slot);
        }
        // Music Assistant, from a third address, still gets in. The oldest
        // connection of the address holding the most slots not admitted
        // (b, connection 5) makes way, never the admitted one.
        let (ma, replaced) = take(&slots, 9, "192.168.1.20", admitted).expect("a slot");
        assert_eq!(replaced, Some(5));
        assert_eq!(holders(&slots), [1, 2, 3, 4, 6, 7, 8, 9]);
        // a holds its share, the admitted connection included.
        assert!(take(&slots, 10, a, admitted).is_none());
        // Every new connection from the host gets in by replacing one of
        // its own, while the admitted connection and Music Assistant's
        // stay.
        let mut flood = Vec::new();
        for id in 11..60 {
            if let Some((slot, replaced)) = take(&slots, id, if id % 2 == 0 { a } else { b }, admitted) {
                assert!(!matches!(replaced, Some(1) | Some(9)), "{replaced:?} closed for {id}");
                flood.push(slot);
            }
            assert_eq!(holders(&slots).len(), MAX_CONNECTIONS);
        }
        assert!(holders(&slots).contains(&1) && holders(&slots).contains(&9));
        // The closed connections give their slots back a second time when
        // they end: that frees nothing of anyone else's.
        let still_holding: Vec<u64> = holders(&slots).into_iter().filter(|id| *id > 8).collect();
        drop(held);
        assert_eq!(holders(&slots), still_holding);
        drop(flood);
        drop(ma);
        assert!(holders(&slots).is_empty());
    }

    #[test]
    fn a_flood_does_not_push_out_a_handshake_that_is_still_running() {
        let slots = Arc::new(ConnectionSlots::default());
        // Music Assistant connected first; it isn't admitted yet. Being the
        // oldest, it would be the first to go if age alone decided.
        let ma = take(&slots, 1, "192.168.1.20", None).unwrap().0;
        let mut flood = Vec::new();
        for id in 2..200 {
            if let Some((slot, replaced)) = take(&slots, id, if id % 2 == 0 { "192.168.1.66" } else { "192.168.1.67" }, None) {
                assert_ne!(replaced, Some(1), "Music Assistant's connection was closed for {id}");
                flood.push(slot);
            }
        }
        assert!(holders(&slots).contains(&1));
        drop(flood);
        drop(ma);
        assert!(holders(&slots).is_empty());
    }

    #[test]
    fn the_listener_never_holds_more_than_its_limit() {
        let slots = Arc::new(ConnectionSlots::default());
        let mut held = Vec::new();
        for id in 1..=MAX_CONNECTIONS as u64 {
            let (slot, replaced) = take(&slots, id, &format!("192.168.1.{id}"), None).expect("a free slot");
            assert_eq!(replaced, None);
            held.push(slot);
        }
        // Each address holds one, so the oldest makes way.
        let (late, replaced) = take(&slots, 100, "192.168.1.200", None).unwrap();
        assert_eq!(replaced, Some(1));
        assert_eq!(holders(&slots).len(), MAX_CONNECTIONS);
        // A slot given back frees exactly one: the next connection closes
        // nothing.
        held.pop();
        assert_eq!(holders(&slots).len(), MAX_CONNECTIONS - 1);
        let (again, replaced) = take(&slots, 101, "192.168.1.201", None).unwrap();
        assert_eq!(replaced, None);
        drop(again);
        drop(late);
        drop(held);
        assert!(holders(&slots).is_empty());
    }

    #[test]
    fn a_slot_is_given_back_however_its_holder_ends() {
        let slots = Arc::new(ConnectionSlots::default());
        let a = "10.0.0.7";
        // A connection thread that ends with an error…
        let s = take(&slots, 1, a, None).unwrap().0;
        std::thread::spawn(move || -> Result<()> {
            let _slot = s;
            bail!("not a Sendspin request")
        })
        .join()
        .unwrap()
        .unwrap_err();
        // …and one that never runs (its closure dropped, as when a thread
        // can't be started).
        let s = take(&slots, 2, a, None).unwrap().0;
        let never_run = move || drop(s);
        drop(never_run);
        assert!(holders(&slots).is_empty());
        let all: Vec<Slot> = (3..3 + MAX_CONNECTIONS_PER_ADDRESS as u64)
            .map(|id| take(&slots, id, a, None).expect("all of the address's slots are free again").0)
            .collect();
        drop(all);
        assert!(holders(&slots).is_empty());
    }

    #[test]
    fn a_replaced_connection_is_handed_back_to_be_closed() {
        let slots = Arc::new(ConnectionSlots::default());
        let closed = Arc::new(Mutex::new(Vec::new()));
        let mut held = Vec::new();
        for id in 1..=MAX_CONNECTIONS as u64 {
            let closed = closed.clone();
            let close: Close = Box::new(move || closed.lock().unwrap().push(id));
            held.push(slots.take(id, addr(&format!("10.0.0.{id}")), close, None).unwrap().0);
        }
        let (_late, replaced) = slots.take(9, addr("10.0.0.9"), Box::new(|| {}), None).unwrap();
        let replaced = replaced.expect("a connection made way");
        assert!(closed.lock().unwrap().is_empty(), "closed before the caller asked");
        (replaced.close)();
        assert_eq!(*closed.lock().unwrap(), [replaced.conn_id]);
    }

    /// The source's shared state, with nothing listening or advertised.
    fn idle_source() -> Shared {
        Shared {
            name: Mutex::new("Test PC".into()),
            opts: SourceOptions {
                name: "Test PC".into(),
                port: 0,
                software_version: "test".into(),
                advertise: false,
                output_selected: Arc::new(AtomicUsize::new(0)),
                level: Arc::new(std::sync::atomic::AtomicU8::new(100)),
            },
            listener: Mutex::new(None),
            hub: StreamHub::new(),
            store: Arc::new(super::super::MemoryStore::default()),
            stop: AtomicBool::new(false),
            next_conn: AtomicU64::new(1),
            arrivals: AtomicU64::new(0),
            slots: Arc::new(ConnectionSlots::default()),
            state: Mutex::new(SourceState::Waiting),
            code: Mutex::new(None),
            admitted: Mutex::new(None),
            last_event: Mutex::new(None),
        }
    }

    /// A channel writer on a loopback connection, and that connection's
    /// other end.
    fn loopback_writer() -> (Arc<ChannelWriter>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (theirs, _) = listener.accept().unwrap();
        let (reader, writer) = super::super::ws::test_pair_from_stream(ours);
        (super::super::channel::channel(reader, writer, None).1, theirs)
    }

    #[test]
    fn a_connection_that_made_way_is_never_admitted() {
        let sh = idle_source();
        let (writer, _other_end) = loopback_writer();
        sh.store.update(&mut |c| { c.store_server_pairing(ServerPairing { server_id: "ma".into(), psk: b64url(&[1; 32]), server_name: None, last_used_unix: 0 }); true });
        let playback = act(true, false, Some(vec!["source@v1"]));
        let conn = Conn::new(writer, Dialect::Spec, sh.opts.output_selected.clone());
        let admit_conn = |id: u64| admit(&sh, id, &playback, PskCategory::LongTerm, "ma", "PC", &conn, addr("192.168.1.20"));
        let connect = |id: u64| take_slot(&sh, id, addr(&format!("192.168.1.{id}")), Box::new(|| {})).expect("a slot");
        // Eight connections from eight addresses fill the listener; none
        // is admitted yet.
        let held: Vec<Slot> = (1..=MAX_CONNECTIONS as u64).map(|id| connect(id).0).collect();
        // A ninth takes over the slot of the oldest, connection 1, whose
        // handshake ends before the accept loop has closed it: it is not
        // admitted.
        let (ninth, replaced) = connect(9);
        assert_eq!(replaced.map(|h| h.conn_id), Some(1));
        assert!(!admit_conn(1), "admitted after its slot was taken over");
        assert!(sh.admitted.lock().unwrap().is_none());
        // A connection that holds its slot is admitted, and from then on
        // it never makes way.
        assert!(admit_conn(2));
        let (tenth, replaced) = connect(10);
        assert_eq!(replaced.map(|h| h.conn_id), Some(3));
        assert!(sh.slots.holds(2));
        drop((held, ninth, tenth));
        assert!(holders(&sh.slots).is_empty());
    }

    struct TestServer {
        thread: std::thread::JoinHandle<()>,
        writer: Arc<ChannelWriter>,
        heard: Receiver<String>,
    }

    impl TestServer {
        fn saw(&self, kind: &str, timeout: Duration) -> bool {
            let until = Instant::now() + timeout;
            while let Ok(msg) = self.heard.recv_deadline(until) {
                if msg == kind { return true; }
            }
            false
        }

        fn start_source(&self) {
            self.writer.send_json(&serde_json::json!({"type": "server/command", "payload": {"source": {"command": "start"}}})).unwrap();
            assert!(self.saw("stream/start", Duration::from_secs(12)), "server did not receive stream/start");
        }

        // The source has processed the preceding command when it answers this hello.
        fn barrier(&self) {
            self.writer.send_json(&serde_json::json!({"type": "server/hello", "payload": {"name": "Test server"}})).unwrap();
            assert!(self.saw("client/hello", Duration::from_secs(3)));
        }
    }

    /// A paired Music Assistant on a loopback connection. It greets the
    /// source, activates the source role and answers the time requests it
    /// gets while `answering` is set. It keeps its end of the connection
    /// open until `done`, so only the source can end the connection.
    fn paired_server(
        port: u16,
        server_key: [u8; 32],
        psk: [u8; 32],
        answering: Arc<AtomicBool>,
        done: Arc<AtomicBool>,
        closed: crossbeam_channel::Sender<Option<String>>,
    ) -> TestServer {
        use super::super::channel::{envelope, Incoming};
        use super::super::handshake::{read_first_frame, server_handshake, FirstFrame};
        use serde_json::json;
        let (ready, writer) = crossbeam_channel::bounded(1);
        let (observed, heard) = crossbeam_channel::unbounded();
        let thread = std::thread::spawn(move || {
            let wait = Duration::from_secs(5);
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let (mut r, w) = super::super::ws::connect(addr, "127.0.0.1", mdns::DEFAULT_PATH, wait).unwrap();
            let FirstFrame::Noise { raw, client_id, suite } = read_first_frame(&mut r, &w, wait).unwrap() else {
                panic!("the source starts with the Noise handshake")
            };
            let key = ResolvedPsk::new(psk, PskCategory::LongTerm);
            let mut hs = server_handshake(r, w, &raw, &client_id, suite, &server_key, key, wait).unwrap();
            hs.writer.send_json(&envelope("server/hello", json!({ "name": "Test server" }))).unwrap();
            ready.send(hs.writer.clone()).unwrap();
            let mut greeted = false;
            let mut goodbye = None;
            while let Ok(message) = hs.reader.recv() {
                let value = match message {
                    Incoming::Json { value, .. } => value,
                    Incoming::Binary { .. } => { let _ = observed.send("audio".into()); continue; }
                    Incoming::Closed => break,
                };
                let kind = msg_type(&value);
                let event = match kind {
                    "client_stream/start" | "client-stream/start" => "stream/start",
                    "client_stream/end" | "client-stream/end" => "stream/end",
                    other => other,
                };
                let _ = observed.send(event.to_string());
                let reply = match msg_type(&value) {
                    "client/hello" if !greeted => {
                        greeted = true;
                        envelope("server/activate", json!({ "activities": ["playback"], "active_roles": ["source@v1"] }))
                    }
                    "client/goodbye" => {
                        goodbye = payload(&value)["reason"].as_str().map(str::to_owned);
                        continue;
                    }
                    "client/time" if answering.load(Ordering::SeqCst) => envelope(
                        "server/time",
                        json!({
                            "client_transmitted": payload(&value)["client_transmitted"],
                            "server_received": now_us(),
                            "server_transmitted": now_us(),
                        }),
                    ),
                    _ => continue,
                };
                if hs.writer.send_json(&reply).is_err() {
                    break;
                }
            }
            let _ = closed.send(goodbye);
            while !done.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        TestServer { thread, writer: writer.recv_timeout(Duration::from_secs(10)).unwrap(), heard }
    }

    fn wait_for(what: &str, limit: Duration, mut ok: impl FnMut() -> bool) {
        let until = Instant::now() + limit;
        while !ok() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A source with a paired stand-in server connected to it.
    struct Paired {
        svc: SourceService,
        server_key: [u8; 32],
        psk: [u8; 32],
        answering: Arc<AtomicBool>,
        done: Arc<AtomicBool>,
        closed: (crossbeam_channel::Sender<Option<String>>, crossbeam_channel::Receiver<Option<String>>),
        servers: Vec<TestServer>,
    }

    impl Paired {
        /// `answering`: whether the server answers time requests.
        fn new(answering: bool) -> Self {
            Self::with_selection(answering, Arc::new(AtomicUsize::new(0)))
        }

        fn with_selection(answering: bool, output_selected: Arc<AtomicUsize>) -> Self {
            let server_key = super::super::noise::generate_private_key();
            let psk = [0x42; 32];
            let store = super::super::MemoryStore::default();
            store.0.lock().unwrap().server_pairings.push(ServerPairing {
                server_id: b64url(&x25519_public(&server_key)),
                psk: b64url(&psk),
                server_name: None,
                last_used_unix: 0,
            });
            let opts = SourceOptions {
                name: "PC".into(),
                port: free_port(),
                software_version: "test".into(),
                advertise: false,
                output_selected,
                level: Arc::new(std::sync::atomic::AtomicU8::new(100)),
            };
            let svc = SourceService::start(opts, StreamHub::new(), Arc::new(store)).unwrap();
            let (answering, done) = (Arc::new(AtomicBool::new(answering)), Arc::new(AtomicBool::new(false)));
            let mut p = Paired { svc, server_key, psk, answering, done, closed: crossbeam_channel::unbounded(), servers: Vec::new() };
            p.connect();
            wait_for("the server connects", Duration::from_secs(10), || p.connected());
            p
        }

        /// The server connects (again).
        fn connect(&mut self) {
            self.servers.push(paired_server(self.svc.port(), self.server_key, self.psk, self.answering.clone(), self.done.clone(), self.closed.0.clone()));
        }

        fn connected(&self) -> bool {
            matches!(self.svc.state(), SourceState::Connected { .. })
        }

        fn finish(self) {
            self.done.store(true, Ordering::SeqCst);
            self.svc.stop();
            for server in self.servers {
                server.thread.join().unwrap();
            }
        }
    }

    #[test]
    fn pairing_role_and_delivered_audio_are_independent() {
        for role in [false, true] {
            for delivered in [false, true] {
                assert!(matches!(connection_state(PskCategory::Sentinel, "MA", role, delivered), SourceState::NeedsPairing { .. }));
                let paired = connection_state(PskCategory::LongTerm, "MA", role, delivered);
                if role { assert!(matches!(paired, SourceState::Connected { streaming, .. } if streaming == delivered)); }
                else { assert!(matches!(paired, SourceState::PairedIdle { .. })); }
            }
        }
    }

    #[test]
    fn playback_is_recorded_on_first_delivery_and_stops_when_the_role_ends() {
        let p = Paired::with_selection(true, Arc::new(AtomicUsize::new(1)));
        let server = &p.servers[0];
        server.start_source();
        assert!(matches!(p.svc.state(), SourceState::Connected { streaming: false, .. }));
        p.svc.shared.hub.publish(PcmFrame(Arc::new(vec![1; CHUNK_FRAMES * BYTES_PER_FRAME])));
        assert!(server.saw("audio", Duration::from_secs(3)));
        wait_for("first frame recorded", Duration::from_secs(3), || p.svc.shared.store.snapshot().source_played_unix.is_some());
        assert!(matches!(p.svc.state(), SourceState::Connected { streaming: true, .. }));
        server.writer.send_json(&serde_json::json!({"type":"server/activate","payload":{"activities":[],"active_roles":[]}})).unwrap();
        assert!(server.saw("stream/end", Duration::from_secs(3)));
        server.barrier();
        assert!(matches!(p.svc.state(), SourceState::PairedIdle { .. }));
        p.finish();
    }

    #[test]
    fn opening_an_idle_music_assistant_stream_does_not_record_playback() {
        let p = Paired::with_selection(true, Arc::new(AtomicUsize::new(1)));
        assert_eq!(p.svc.shared.store.snapshot().source_played_unix, None);
        let server = &p.servers[0];
        server.start_source();
        server.barrier();
        let played = p.svc.shared.store.snapshot().source_played_unix;
        p.finish();
        assert!(played.is_none(), "playback was recorded before any captured frame");
    }

    #[test]
    fn leaving_music_assistant_ends_the_idle_stream_on_both_sides() {
        let app = crate::app::App::for_tests();
        let mut p = Paired::with_selection(true, app.sendspin.ma_output.clone());
        let shared = p.svc.shared.clone();
        *app.sendspin.source.lock().unwrap() = Some(p.svc);
        let selection = app.start_ma_output().unwrap();
        let server = &p.servers[0];
        server.start_source();
        shared.hub.publish(PcmFrame(Arc::new(12345i16.to_le_bytes().repeat(CHUNK_FRAMES * 2))));
        assert!(server.saw("audio", Duration::from_secs(3)), "the selected source delivered audio");
        drop(selection);
        let ended_while_idle = server.saw("stream/end", Duration::from_secs(1));
        if !ended_while_idle {
            shared.hub.publish(PcmFrame(Arc::new(vec![0; CHUNK_FRAMES * BYTES_PER_FRAME])));
            assert!(server.saw("stream/end", Duration::from_secs(3)), "fresh input did not end the stream either");
        }
        let state = shared.state.lock().unwrap().clone();
        let again = app.start_ma_output().unwrap();
        let reselected = shared.state.lock().unwrap().clone();
        drop(again);
        p.svc = app.sendspin.source.lock().unwrap().take().unwrap();
        p.finish();
        let idle = |s: &SourceState| matches!(s, SourceState::Connected { streaming: false, .. });
        assert!(ended_while_idle && idle(&state) && idle(&reselected),
            "end while idle={ended_while_idle}, after end={state:?}, after reselection={reselected:?}");
    }

    #[test]
    fn releasing_the_source_role_preserves_the_servers_pairing_state() {
        let p = Paired::new(true);
        let server = &p.servers[0];
        // Consume the original client/hello before using another as a barrier.
        assert!(server.saw("client/hello", Duration::from_secs(1)));
        server.writer.send_json(&serde_json::json!({"type": "server/activate", "payload": {"activities": [], "active_roles": []}})).unwrap();
        server.barrier();
        let state = p.svc.state();
        let pairings = p.svc.shared.store.snapshot().server_pairings.len();
        let code = p.svc.pairing_code();
        p.finish();
        assert_eq!(pairings, 1);
        assert!(code.is_none());
        assert!(!matches!(state, SourceState::NeedsPairing { .. }), "a paired server releasing its role became {state:?}");
    }

    #[test]
    fn a_server_that_stops_answering_is_no_longer_connected() {
        let p = Paired::new(true);
        // A server that answers stays connected for longer than the silence
        // the source puts up with.
        std::thread::sleep(POLL * (SILENT_POLLS + 4));
        assert!(p.connected(), "{:?}", p.svc.state());

        // It goes quiet with the connection still open: the source ends it.
        p.answering.store(false, Ordering::SeqCst);
        wait_for("the silent server is given up", Duration::from_secs(20), || p.svc.state() == SourceState::Waiting);
        p.finish();
    }

    #[test]
    fn a_server_that_never_answers_a_time_request_keeps_its_connection() {
        let p = Paired::new(false);
        std::thread::sleep(POLL * (SILENT_POLLS + 4));
        assert!(p.connected(), "{:?}", p.svc.state());
        p.finish();
    }

    #[test]
    fn renaming_a_connected_source_keeps_the_same_connection_and_output_selection() {
        let mut p = Paired::new(true);
        p.svc.shared.opts.output_selected.store(1, Ordering::SeqCst);
        let before = p.svc.shared.admitted.lock().unwrap().as_ref().unwrap().conn_id;
        p.svc.rename("Studio PC");
        assert_eq!(&*p.svc.shared.name.lock().unwrap(), "Studio PC");
        assert_eq!(p.svc.shared.admitted.lock().unwrap().as_ref().unwrap().conn_id, before);
        assert_eq!(p.svc.shared.opts.output_selected.load(Ordering::SeqCst), 1);
        assert!(p.connected());
        assert_eq!(p.svc.connected_names().map(|(name, _, _)| name).as_deref(), Some("PC"));
        p.connect();
        wait_for("the next connection gets the saved name", Duration::from_secs(10), ||
            p.svc.connected_names().map(|(name, _, _)| name).as_deref() == Some("Studio PC"));
        p.finish();
    }

    #[test]
    fn unpair_only_ends_the_named_servers_connection() {
        let p = Paired::new(true);
        let store = &p.svc.shared.store;
        store.update(&mut |c| {
            let mut other = c.server_pairings[0].clone();
            other.server_id = "other".into();
            c.store_server_pairing(other);
            c.note_played(12345);
            true
        });
        assert!(!p.svc.unpair("other"));
        assert!(p.connected());
        assert_eq!(store.snapshot().source_played_unix, Some(12345));
        assert!(p.svc.unpair(&b64url(&x25519_public(&p.server_key))));
        assert!(!p.connected());
        assert!(store.snapshot().server_pairings.is_empty());
        assert_eq!(store.snapshot().source_played_unix, None);
        assert_eq!(p.closed.1.recv_timeout(Duration::from_secs(5)).unwrap().as_deref(), Some("unpaired"));
        p.finish();
    }

    #[test]
    fn a_paired_server_connecting_again_is_a_new_arrival() {
        let mut p = Paired::new(true);
        assert_eq!(p.svc.arrivals(), 1);
        // The earlier connection is still open when the next one comes.
        p.connect();
        wait_for("the second connection is admitted", Duration::from_secs(10), || p.svc.arrivals() == 2);
        assert!(p.connected(), "{:?}", p.svc.state());
        p.finish();
    }

    #[test]
    fn capture_clock_is_sample_continuous_under_jitter() {
        let mut c = CaptureClock::new();
        let dur = (CHUNK_FRAMES as f64 * 1e6 / WIRE_SAMPLE_RATE as f64) as i64;
        let mut prev = c.next(1_000_000, CHUNK_FRAMES);
        assert_eq!(prev, 1_000_000);
        // ±35 ms of arrival jitter: every step stays within 1 ms of the
        // chunk duration (servers treat larger steps as gaps or jumps).
        for i in 1..500i64 {
            let jitter = if i % 7 == 0 { 35_000 } else if i % 5 == 0 { -25_000 } else { 0 };
            let ts = c.next(1_000_000 + i * dur + jitter, CHUNK_FRAMES);
            assert!((ts - prev - dur).abs() <= 1_000, "step {} at {}", ts - prev, i);
            prev = ts;
        }
    }

    #[test]
    fn capture_clock_slews_toward_drift_and_reanchors_on_stall() {
        let mut c = CaptureClock::new();
        let dur = CHUNK_FRAMES as f64 * 1e6 / WIRE_SAMPLE_RATE as f64;
        // Audio clock 0.2% slow vs ours: arrival drifts later each chunk.
        let mut t = 0f64;
        let mut ts = 0;
        for _ in 0..3_000 {
            ts = c.next(t as i64, CHUNK_FRAMES);
            t += dur * 1.002;
        }
        assert!((t - dur * 1.002 - ts as f64).abs() < 40_000.0, "tracking error {}", t - ts as f64);
        // A 2 s stall re-anchors.
        let after = c.next(t as i64 + 2_000_000, CHUNK_FRAMES);
        assert_eq!(after, t as i64 + 2_000_000);
        // Dropped frames advance the timeline by exactly their duration.
        let mut d = CaptureClock::new();
        d.next(0, CHUNK_FRAMES);
        d.skip(CHUNK_FRAMES);
        let x = d.next((2.0 * dur) as i64, CHUNK_FRAMES);
        assert!((x as f64 - 2.0 * dur).abs() < 2.0);
    }
}
