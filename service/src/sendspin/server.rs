//! Our Sendspin **server** role: discover Sendspin players
//! (`_sendspin._tcp` — ESPHome speakers, reference players), connect to
//! one, and push timestamped audio to it the way Music Assistant does, so
//! a player is usable without Music Assistant.
//!
//! Bring-up (server-initiated): WebSocket connect → the player's first
//! message picks the wire (`client/init` = Noise; `client/hello` = the
//! pre-encryption wire of older firmware) → `server/hello` / `client/hello`
//! → `server/activate {activities: [playback], active_roles: [player@v1,…]}`
//! → wait for the player's first `client/state` (its clock is synced) →
//! `stream/start` → audio chunks stamped with *our* monotonic clock, which
//! the player maps to its own via `client/time` ↔ `server/time`.
//!
//! Timeline: each chunk is sent `lead` ahead of its play time, where
//! `lead` = the player's `min_buffer_ms` + `output_delay_ms` (+ the user's
//! extra latency), capped so the in-flight bytes respect the player's
//! `buffer_capacity`. Sending is deadline-driven: a stalled input is
//! filled with silence so the timeline never freezes, and drift between
//! the PC's audio clock and ours is absorbed one frame at a time.
//!
//! Players that admit unpaired access play right away (selecting the
//! speaker is the operator approval). Others need pairing once: a pairing
//! token, or a pairing code the speaker shows/speaks (dynamic) or has
//! printed (static).

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use log::{debug, info, warn};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::channel::{self, msg_type, payload, ChannelWriter};
use super::flac::FlacEncoder;
use super::handshake::{self, FirstFrame, ResolvedPsk};
use super::keys::{b64url, b64url_32, decode_pairing_token, PskCategory};
use super::mdns;
use super::noise::x25519_public;
use super::pairing::{self, PairOutcome, PairingCtx};
use super::proto::{self, AudioFormat, Dialect, PairMethod, PlayerHello, PlayerState};
use super::pump::{spawn_pump, Event, Events};
use super::resample::Resampler;
use super::store::{PlayerPairing, SendspinConfig};
use super::{instant_to_us, now_us, SendspinStore};
use crate::http_server::PcmFrame;
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};

pub const ID_PREFIX: &str = "sendspin:";

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// A discovered Sendspin client endpoint (usually a player).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendspinRenderer {
    /// mDNS instance name (unique on the network).
    pub instance: String,
    /// Friendly name (TXT `name`, else the instance).
    pub friendly_name: String,
    pub ip: IpAddr,
    pub port: u16,
    pub path: String,
}

impl SendspinRenderer {
    pub fn stable_id(&self) -> String {
        format!("{}{}", ID_PREFIX, self.instance.to_ascii_lowercase())
    }

    pub fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }

    pub fn url(&self) -> String {
        format!("ws://{}{}", self.addr(), self.path)
    }
}

#[derive(Default)]
pub struct SendspinDiscoveryState {
    players: Mutex<HashMap<String, SendspinRenderer>>,
}

impl SendspinDiscoveryState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn renderers(&self) -> Vec<SendspinRenderer> {
        let mut v: Vec<_> = self.players.lock().unwrap().values().cloned().collect();
        let mut counts = HashMap::new();
        for player in &v { *counts.entry(player.friendly_name.clone()).or_insert(0usize) += 1; }
        for player in &mut v {
            if counts[&player.friendly_name] > 1 {
                player.friendly_name = format!("{} ({})", player.friendly_name, player.addr());
            }
        }
        v.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
        v
    }

    pub fn find_by_id(&self, id: &str) -> Option<SendspinRenderer> {
        id.strip_prefix(ID_PREFIX)?;
        self.renderers().into_iter().find(|r| r.stable_id() == id)
    }

    /// Add a player by hand (manual address / tests).
    pub fn insert(&self, r: SendspinRenderer) {
        self.players.lock().unwrap().insert(r.instance.to_ascii_lowercase(), r);
    }

    /// Forget every player (discovery moved to another network, or
    /// paused).
    pub fn clear(&self) {
        self.players.lock().unwrap().clear();
    }

    fn remove_fullname(&self, fullname: &str) {
        let instance = instance_from_fullname(fullname).to_ascii_lowercase();
        self.players.lock().unwrap().remove(&instance);
    }
}

#[cfg(test)]
#[test]
fn equal_sendspin_names_show_both_addresses_and_keep_their_ids() {
    let state = SendspinDiscoveryState::default();
    for (instance, ip) in [("Desk", "192.0.2.1"), ("Desk (2)", "192.0.2.2")] {
        state.insert(SendspinRenderer { instance: instance.into(), friendly_name: "Desk".into(),
            ip: ip.parse().unwrap(), port: 8928, path: "/sendspin".into() });
    }
    let players = state.renderers();
    assert_eq!(players.len(), 2);
    for player in players {
        assert_eq!(player.friendly_name, format!("Desk ({})", player.addr()));
        assert_eq!(state.find_by_id(&player.stable_id()), Some(player));
    }
}

fn instance_from_fullname(fullname: &str) -> &str {
    fullname
        .strip_suffix(&format!(".{}", mdns::CLIENT_SERVICE))
        .unwrap_or(fullname)
}

fn renderer_from_info(info: &ServiceInfo) -> Option<SendspinRenderer> {
    let instance = instance_from_fullname(&mdns_sd::unescape_name(info.get_fullname())).to_string();
    let ip = info
        .get_addresses_v4()
        .into_iter()
        .copied()
        .find(|a| !a.is_loopback() && !a.is_link_local())
        .map(IpAddr::V4)?;
    let path = info
        .get_property_val_str("path")
        .map(|p| if p.starts_with('/') { p.to_string() } else { format!("/{}", p) })
        .filter(|p| super::ws::valid_path(p))
        .unwrap_or_else(|| mdns::DEFAULT_PATH.to_string());
    let friendly_name = info
        .get_property_val_str("name")
        .filter(|n| !n.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| instance.clone());
    Some(SendspinRenderer {
        instance,
        friendly_name,
        ip,
        port: info.get_port(),
        path,
    })
}

/// Browse `_sendspin._tcp` on `daemon` in the background, skipping our
/// own source advertisement. The thread ends when the daemon shuts down.
/// Speaker discovery has a daemon of its own, separate from the one that
/// advertises this PC (see [`mdns`]), so it can be limited to the
/// discovery network adapter without taking the advertisement along.
pub fn spawn_discovery_on(state: Arc<SendspinDiscoveryState>, daemon: ServiceDaemon) -> Result<Vec<crate::discovery_net::RefreshBrowse>> {
    let refresh = crate::discovery_net::browse_service(daemon, mdns::CLIENT_SERVICE, false, move |event| match event {
        ServiceEvent::ServiceResolved(info) => {
            if !mdns::is_own_instance(info.get_fullname()) && !mdns::is_source_advert(&info) {
                if let Some(renderer) = renderer_from_info(&info) { state.insert(renderer); }
            }
        }
        ServiceEvent::ServiceRemoved(_, fullname) => state.remove_fullname(&mdns_sd::unescape_name(&fullname)),
        _ => {}
    })?;
    Ok(vec![refresh])
}

/// [`spawn_discovery_on`] a new daemon, on every adapter.
pub fn spawn_discovery(state: Arc<SendspinDiscoveryState>) -> Result<()> {
    let daemon = ServiceDaemon::new().map_err(|e| anyhow!("mDNS daemon: {}", e))?;
    spawn_discovery_on(state, daemon).map(|_| ())
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// How to pair when the player requires it.
pub enum PairingInput {
    /// A version-0 pairing token (`SP:0…`) from the player.
    Token(String),
    /// A pairing code. `dynamic`: the player derives and shows/speaks it
    /// during this attempt; `ask` is told when the attempt ends at the
    /// latest and blocks until the operator typed the code (`None` =
    /// cancelled). Static codes may be returned immediately.
    Code {
        dynamic: bool,
        ask: Box<dyn Fn(Instant) -> Option<String> + Send>,
    },
}

/// Title / artist / album for the player's display; `None` = nothing.
pub type NowPlayingFn = Arc<dyn Fn() -> Option<(String, String, String)> + Send + Sync>;

pub struct PlayerSessionConfig {
    pub renderer: SendspinRenderer,
    pub server_name: String,
    pub store: Arc<dyn SendspinStore>,
    pub samples_rx: Receiver<PcmFrame>,
    pub extra_latency_ms: u32,
    pub pairing: Option<PairingInput>,
    /// When set and the player shows metadata, forward now-playing.
    pub now_playing: Option<NowPlayingFn>,
    pub connect_timeout: Duration,
}

#[derive(Debug)]
pub enum StartError {
    /// The player only plays for a paired server. `methods` are what it
    /// offers; `lost_credential` = we had a pairing it no longer knows;
    /// `identity_changed` = we paired with a different identity at this
    /// speaker's name (reset, replaced, or an impostor), so it must be
    /// paired again before we stream to it.
    NeedsPairing {
        methods: Vec<PairMethod>,
        lost_credential: bool,
        identity_changed: bool,
    },
    Other(anyhow::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::NeedsPairing { identity_changed: true, .. } => {
                write!(f, "the speaker's identity changed since it was paired; pair it again to confirm it")
            }
            StartError::NeedsPairing { lost_credential: true, .. } => {
                write!(f, "the speaker no longer recognises this computer's pairing; pair it again")
            }
            StartError::NeedsPairing { .. } => write!(f, "the speaker needs to be paired first"),
            StartError::Other(e) => write!(f, "{:#}", e),
        }
    }
}

impl From<anyhow::Error> for StartError {
    fn from(e: anyhow::Error) -> Self {
        StartError::Other(e)
    }
}

/// State shared between the session handle and its threads.
struct Shared {
    samples: Arc<crate::volume_sync::ReceiverAudio>,
    writer: Arc<ChannelWriter>,
    dialect: Dialect,
    stop: AtomicBool,
    dead: AtomicBool,
    state: Mutex<PlayerState>,
    volume: Mutex<PlayerVolume>,
    /// Format being streamed (for the UI / logs).
    format: Mutex<Option<AudioFormat>>,
    /// The speaker ended the session with a goodbye that rules out an
    /// automatic reconnect (another server, shutdown, …).
    ended: Mutex<Option<String>>,
    /// The send-ahead the player's last report asks for, µs.
    lead_us: AtomicI64,
    /// The send-ahead the sender runs at, µs: it follows `lead_us` up at
    /// its next chunk, and stays where it is when the player asks for less.
    running_lead_us: AtomicI64,
    extra_latency_ms: u32,
    buffer_capacity: u64,
}

struct PlayerVolume {
    can_volume: bool,
    can_mute: bool,
    /// The player’s reported level, or the level applied to its samples.
    level: Option<u32>,
}

impl PlayerVolume {
    fn new(hello: &PlayerHello, state: &PlayerState, local_level: u8) -> Self {
        let supports = |cmd| hello.hello_commands.iter().chain(state.state_commands.iter().flatten()).any(|c| c == cmd);
        let can_volume = supports("volume");
        Self {
            can_volume, can_mute: can_volume && supports("mute"),
            level: if can_volume { state.volume.map(|v| v.min(100)) } else { Some(u32::from(local_level.min(100))) },
        }
    }

    fn apply(&self, samples: &mut [i16], ceiling: u32, local_mute: bool) {
        let level = self.level.unwrap_or(100).min(ceiling);
        if local_mute || level == 0 {
            samples.fill(0);
        } else if level < 100 {
            let gain = (level as f32 / 100.0).powi(3);
            for sample in samples {
                *sample = (*sample as f32 * gain).round() as i16;
            }
        }
    }
}

/// Volume and mute for one player; see [`PlayerSession::volume_control`].
#[derive(Clone)]
pub struct VolumeHandle {
    shared: Arc<Shared>,
}

impl VolumeHandle {
    pub(crate) fn samples(&self) -> &crate::volume_sync::ReceiverAudio { &self.shared.samples }

    pub fn set_volume_pct(&self, pct: u32) -> Result<()> {
        let mut volume = self.shared.volume.lock().unwrap();
        let pct = pct.min(self.shared.samples.ceiling());
        if volume.can_volume {
            let result = self.shared.writer.send_json(&proto::player_command_volume(pct));
            if result.is_ok() { self.shared.samples.awaiting_level_report(); }
            else { self.shared.samples.write_result(pct, false); }
            result?;
        }
        if !volume.can_volume { volume.level = Some(pct); }
        Ok(())
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        let volume = self.shared.volume.lock().unwrap();
        self.shared.samples.mute(muted);
        if volume.can_mute {
            self.shared.writer.send_json(&proto::player_command_mute(muted))?;
            if muted { self.shared.samples.mute_accepted(); }
        }
        Ok(())
    }
}

/// A live connection streaming to one player.
pub struct PlayerSession {
    pub renderer: SendspinRenderer,
    pub player_name: String,
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl PlayerSession {
    pub fn start(cfg: PlayerSessionConfig) -> std::result::Result<PlayerSession, StartError> {
        Self::start_with_local_level(cfg, 100, false, None)
    }

    pub(crate) fn start_with_local_level(cfg: PlayerSessionConfig, local_level: u8, muted: bool, limit: Option<u8>) -> std::result::Result<PlayerSession, StartError> {
        let PlayerSessionConfig {
            renderer,
            server_name,
            store,
            samples_rx,
            extra_latency_ms,
            pairing,
            now_playing,
            connect_timeout,
        } = cfg;
        let mut up = bring_up(&renderer, &server_name, &store, pairing, connect_timeout, false)?
            .expect("playback requested");
        let hello = up.hello.clone();
        let samples = crate::volume_sync::ReceiverAudio::new(limit.map(u32::from), false);
        samples.mute(muted);
        if let Some(level) = up.state.volume { samples.reported(level); }
        let shared = Arc::new(Shared {
            samples,
            writer: up.writer.clone(),
            dialect: up.dialect,
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            state: Mutex::new(up.state.clone()),
            volume: Mutex::new(PlayerVolume::new(&hello, &up.state, local_level)),
            format: Mutex::new(None),
            ended: Mutex::new(None),
            lead_us: AtomicI64::new(0),
            running_lead_us: AtomicI64::new(0),
            extra_latency_ms,
            buffer_capacity: hello.buffer_capacity,
        });
        let fmt = choose_format(&hello.formats).ok_or_else(|| {
            up.writer.close();
            StartError::Other(anyhow!(
                "{} offers no audio format we can produce (formats: {:?})",
                hello.name,
                hello.formats
            ))
        })?;
        let lead_us = compute_lead_us(&up.state, extra_latency_ms, hello.buffer_capacity, &fmt);
        info!(
            "Sendspin: streaming to {} as {} {} Hz/{}-bit/{}ch, lead {} ms ({:?} wire)",
            hello.name,
            fmt.codec,
            fmt.sample_rate,
            fmt.bit_depth,
            fmt.channels,
            lead_us / 1000,
            up.dialect
        );
        *shared.format.lock().unwrap() = Some(fmt.clone());
        shared.lead_us.store(lead_us, Ordering::SeqCst);
        shared.running_lead_us.store(lead_us, Ordering::SeqCst);

        if let Some(level) = crate::engine::cancel::welcome_level() {
            if let Err(e) = (VolumeHandle { shared: shared.clone() }).set_volume_pct(level.into()) {
                warn!("Sendspin: couldn't set {}'s level to {}: {:#}", hello.name, level, e);
            }
        }
        if muted {
            if let Err(e) = (VolumeHandle { shared: shared.clone() }).set_mute(true) {
                warn!("Sendspin: couldn't mute {}: {e:#}", hello.name);
            }
        }
        let mut threads = Vec::new();
        let events = up.events.take().expect("events");
        {
            let sh = shared.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("sendspin-player-ctl".into())
                    .spawn(move || control_loop(sh, events, hello))
                    .map_err(|e| StartError::Other(e.into()))?,
            );
        }
        {
            let sh = shared.clone();
            let fmt2 = fmt.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("sendspin-player-audio".into())
                    .spawn(move || {
                        if let Err(e) = audio_loop(&sh, samples_rx, fmt2) {
                            if !sh.stop.load(Ordering::SeqCst) {
                                warn!("Sendspin audio sender stopped: {:#}", e);
                                sh.dead.store(true, Ordering::SeqCst);
                            }
                        }
                    })
                    .map_err(|e| StartError::Other(e.into()))?,
            );
        }
        if up.metadata_active {
            let sh = shared.clone();
            let np = now_playing.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("sendspin-player-meta".into())
                    .spawn(move || metadata_loop(sh, np))
                    .map_err(|e| StartError::Other(e.into()))?,
            );
        }
        Ok(PlayerSession {
            renderer,
            player_name: up.hello.name.clone(),
            shared,
            threads,
        })
    }

    /// End the stream and close the connection.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if self.shared.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // Let the sender finish its chunk first: nothing may follow
        // stream/end.
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        let _ = self.shared.writer.send_json(&proto::stream_end_player(now_us()));
        self.shared.writer.close();
    }

    /// The connection ended. A goodbye may explain why.
    pub fn is_dead(&self) -> bool {
        self.shared.dead.load(Ordering::SeqCst)
    }

    /// The speaker ended the session itself (it switched to another
    /// server, is shutting down, …): reason, if so. No auto-reconnect.
    pub fn ended_by_speaker(&self) -> Option<String> {
        self.shared.ended.lock().unwrap().clone()
    }

    pub fn set_volume_pct(&self, pct: u32) -> Result<()> {
        self.volume_control().set_volume_pct(pct)
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.volume_control().set_mute(muted)
    }

    /// A detachable handle for volume and mute, so the caller can send
    /// after releasing the session lock.
    pub fn volume_control(&self) -> VolumeHandle {
        VolumeHandle { shared: self.shared.clone() }
    }

    pub fn accepts_volume(&self) -> bool {
        self.shared.volume.lock().unwrap().can_volume
    }

    /// The session's level, or the player's level when it takes volume commands.
    pub fn volume(&self) -> Option<u32> {
        self.shared.volume.lock().unwrap().level
    }

    pub fn format(&self) -> Option<AudioFormat> {
        self.shared.format.lock().unwrap().clone()
    }

    /// The player's own delay (what it asks for: its minimum buffer and
    /// output delay), ms, and the most extra delay its buffer has room
    /// for, ms (`None` when it didn't say how much it holds). A change is
    /// counted from the first and stops at the second: what the player
    /// plays at once it connects again. What the stream plays at
    /// meanwhile is [`Self::running_delay_ms`].
    pub fn delay_bounds(&self) -> (u32, Option<u32>) {
        let state = self.shared.state.lock().unwrap().clone();
        let fmt = self.shared.format.lock().unwrap().clone();
        let lead_ms = |extra_ms| fmt.as_ref().map(|f| compute_lead_us(&state, extra_ms, self.shared.buffer_capacity, f) / 1000);
        let own = lead_ms(0).unwrap_or(0);
        let most = lead_ms(MAX_EXTRA_MS).filter(|_| self.shared.buffer_capacity > 0);
        (own.max(0) as u32, most.map(|m| (m - own).max(0) as u32))
    }

    /// The delay of the stream that runs, ms, what was added included: how
    /// far ahead the sender schedules it. When the player asks for more,
    /// the sender takes that up at its next chunk; when it asks for less,
    /// the running stream stays where it is, above the player's own delay
    /// with what was added, until the player connects again.
    pub fn running_delay_ms(&self) -> u32 {
        (self.shared.running_lead_us.load(Ordering::SeqCst) / 1000).max(0) as u32
    }
}

/// More extra delay than any player's buffer holds: the lead it asks for
/// is then capped by the buffer.
const MAX_EXTRA_MS: u32 = 12_000;

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct BringUp {
    writer: Arc<ChannelWriter>,
    events: Option<Events>,
    dialect: Dialect,
    hello: PlayerHello,
    state: PlayerState,
    metadata_active: bool,
}

/// Answer `client/time` inline and wait for a message matching `pred`.
fn wait_for(writer: &ChannelWriter, events: &Events, timeout: Duration, what: &str, pred: &dyn Fn(&Value) -> bool) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::Json { value, received_at }) => {
                if msg_type(&value) == "client/time" {
                    answer_time(writer, &value, received_at);
                    continue;
                }
                if msg_type(&value) == "client/goodbye" {
                    let reason = payload(&value).get("reason").and_then(Value::as_str).unwrap_or("?").to_string();
                    bail!("the speaker closed the connection ({})", reason.replace('_', " "));
                }
                if pred(&value) {
                    return Ok(value);
                }
            }
            Ok(Event::Binary { .. }) => {}
            Ok(Event::Rehandshake(r)) => {
                r.map_err(|e| anyhow!("re-handshake failed: {}", e))?;
            }
            Ok(Event::Closed(e)) => bail!("the speaker closed the connection{}", e.map(|e| format!(": {}", e)).unwrap_or_default()),
            Err(RecvTimeoutError::Timeout) => bail!("timed out waiting for {}", what),
            Err(RecvTimeoutError::Disconnected) => bail!("connection lost waiting for {}", what),
        }
    }
}

fn answer_time(writer: &ChannelWriter, msg: &Value, received_at: Instant) {
    if let Some(t1) = payload(msg).get("client_transmitted").and_then(Value::as_i64) {
        let t2 = instant_to_us(received_at);
        let _ = writer.send_json(&proto::server_time(t1, t2, now_us()));
    }
}

fn pairing_psk_for(store: &dyn SendspinStore, client_id: &str) -> Option<[u8; 32]> {
    store
        .snapshot()
        .player_pairings
        .get(client_id)
        .and_then(|p| b64url_32(&p.psk).ok())
}

/// Store the pairing and close the connection as soon as the player is paired.
pub(crate) fn pair_player(
    renderer: &SendspinRenderer, name: &str, store: &Arc<dyn SendspinStore>, input: PairingInput, timeout: Duration,
) -> std::result::Result<(), StartError> {
    bring_up(renderer, name, store, Some(input), timeout, true)?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn bring_up(
    renderer: &SendspinRenderer,
    server_name: &str,
    store: &Arc<dyn SendspinStore>,
    mut pairing: Option<PairingInput>,
    timeout: Duration,
    pair_only: bool,
) -> std::result::Result<Option<BringUp>, StartError> {
    let server_priv = {
        let mut key = [0u8; 32];
        store.update(&mut |c: &mut SendspinConfig| {
            let (k, changed) = c.ensure_server_key();
            key = k;
            changed
        });
        key
    };
    let host = format!("{}:{}", renderer.ip, renderer.port);
    let (mut ws_r, ws_w) = super::ws::connect(renderer.addr(), &host, &renderer.path, timeout)
        .with_context(|| format!("connecting to {}", renderer.url()))?;
    let first = handshake::read_first_frame(&mut ws_r, &ws_w, timeout)?;
    let server_id = b64url(&x25519_public(&server_priv));
    // The identity we paired with at this speaker's name, if any.
    let pinned = store.snapshot().pinned_client_id(&renderer.instance);
    match first {
        FirstFrame::Refused(why) => Err(anyhow!("the speaker's protocol version is not supported ({})", why).into()),
        FirstFrame::LegacyHello { .. } if pinned.is_some() => {
            ws_w.close();
            Err(anyhow!(
                "{} was paired with this computer but now answers without encryption, so this computer won't stream to it \
                 (its firmware may have been downgraded, or another device is using its name)",
                renderer.friendly_name
            )
            .into())
        }
        FirstFrame::LegacyHello { .. } if pair_only => Err(anyhow!("this player does not offer pairing").into()),
        FirstFrame::LegacyHello { value } => {
            // Pre-encryption wire: plaintext, the hello carries everything.
            let hello = proto::parse_player_hello(payload(&value));
            if !hello.roles.iter().any(|r| r == "player@v1") {
                return Err(anyhow!("{} is not a Sendspin speaker (roles: {:?})", hello.name, hello.roles).into());
            }
            let roles = roles_to_activate(&hello);
            let (reader, writer) = channel::channel(ws_r, ws_w, None);
            writer.send_json(&proto::legacy_server_hello(&server_id, server_name, &roles))?;
            let events = spawn_pump(reader, "player", Box::new(|_, _| None));
            let guard = CloseGuard(Some(writer.clone()));
            let state_msg = wait_for(&writer, &events, Duration::from_secs(10), "the speaker's state", &|v| msg_type(v) == "client/state")?;
            let state = proto::parse_player_state(payload(&state_msg));
            let _ = writer.send_json(&proto::group_update(true, &group_id(), server_name));
            guard.disarm();
            Ok(Some(BringUp {
                writer,
                events: Some(events),
                dialect: Dialect::V9,
                metadata_active: roles.iter().any(|r| r == "metadata@v1"),
                hello,
                state,
            }))
        }
        FirstFrame::Noise { raw, client_id, suite } => {
            // Which PSK do we reference?
            let token = match &pairing {
                Some(PairingInput::Token(t)) => Some(decode_pairing_token(t).context("pairing token")?),
                _ => None,
            };
            if let Some((key, _)) = &token {
                if b64url(key) != client_id {
                    return Err(anyhow!("that pairing token belongs to a different speaker").into());
                }
            }
            let lt = pairing_psk_for(&**store, &client_id);
            let psk = match (&token, lt) {
                (Some((_, p)), _) => ResolvedPsk::new(*p, PskCategory::Pairing),
                (None, Some(p)) if pairing.is_none() => ResolvedPsk::new(p, PskCategory::LongTerm),
                _ => ResolvedPsk::sentinel(),
            };
            let referenced_lt = psk.category == PskCategory::LongTerm;
            let hs = handshake::server_handshake(ws_r, ws_w, &raw, &client_id, suite, &server_priv, psk, timeout)?;
            let writer = hs.writer.clone();
            let suite = hs.suite;
            let mut handshake_hash = hs.handshake_hash;
            let mut category = hs.psk.category;
            // The pump completes server-initiated re-handshakes: we stage
            // the initiator state, it reads message 2 and switches keys.
            let staged: Arc<Mutex<Option<super::noise::Handshake>>> = Arc::new(Mutex::new(None));
            let hook = {
                let staged = staged.clone();
                let writer = writer.clone();
                Box::new(move |reader: &mut channel::ChannelReader, msg: &Value| {
                    let Some(mut hs) = staged.lock().unwrap().take() else {
                        return None;
                    };
                    let res = (|| -> Result<[u8; 32]> {
                        let data = payload(msg).get("data").and_then(Value::as_str).ok_or_else(|| anyhow!("no data"))?;
                        let m2 = super::keys::b64url_decode(data)?;
                        hs.read_message_2(&m2)?;
                        let h = hs.handshake_hash();
                        let (send, recv) = hs.into_transport()?.split();
                        writer.swap_cipher(send);
                        reader.swap_cipher(recv);
                        Ok(h)
                    })();
                    Some(Event::Rehandshake(res.map(|h| (ResolvedPsk::sentinel(), h)).map_err(|e| format!("{:#}", e))))
                })
            };
            let events = spawn_pump(hs.reader, "player", hook);
            let guard = CloseGuard(Some(writer.clone()));

            writer.send_json(&proto::server_hello(server_name))?;
            let hello_msg = wait_for(&writer, &events, Duration::from_secs(10), "client/hello", &|v| msg_type(v) == "client/hello")?;
            crate::engine::cancel::speaker_answered();
            let mut hello = proto::parse_player_hello(payload(&hello_msg));
            let dialect = hello.dialect.unwrap_or(Dialect::V9);
            if !hello.roles.iter().any(|r| r == "player@v1") {
                return Err(anyhow!("{} is not a Sendspin speaker (roles: {:?})", hello.name, hello.roles).into());
            }

            if pinned.as_deref().is_some_and(|p| p != client_id) && pairing.is_none() {
                warn!("Sendspin: {} answers with a different identity than the one paired at that name", hello.name);
                return Err(StartError::NeedsPairing {
                    methods: hello.pair_methods.clone(),
                    lost_credential: false,
                    identity_changed: true,
                });
            }
            if token.is_some() && category != PskCategory::Pairing {
                // Message 2 verified only under the Sentinel: the speaker
                // does not hold that token's PSK, so nothing may be paired
                // over this connection.
                return Err(anyhow!("{} did not accept that pairing token (it may be out of date); get a current one from the speaker", hello.name).into());
            }
            if hs.credential_mismatch && pairing.is_none() {
                return Err(StartError::NeedsPairing {
                    methods: hello.pair_methods.clone(),
                    lost_credential: true,
                    identity_changed: false,
                });
            }
            let mut pairing_index = 0u32;
            if category != PskCategory::LongTerm {
                let may_play_unpaired = category == PskCategory::Sentinel && hello.unpaired_access && pairing.is_none();
                if !may_play_unpaired {
                    let Some(input) = pairing.take() else {
                        return Err(StartError::NeedsPairing {
                            methods: hello.pair_methods.clone(),
                            lost_credential: referenced_lt,
                            identity_changed: false,
                        });
                    };
                    let (method, ask) = match input {
                        PairingInput::Token(_) => (PairMethod::PairingPsk, None),
                        PairingInput::Code { dynamic, ask } => {
                            let m = if dynamic { PairMethod::DynamicCode } else { PairMethod::StaticCode };
                            (m, Some(ask))
                        }
                    };
                    if !hello.pair_methods.contains(&method) {
                        return Err(anyhow!("{} does not offer that pairing method", hello.name).into());
                    }
                    pairing_index += 1;
                    writer.send_json(&proto::server_activate(dialect, false, Some((method, Some(6))), Some(&[])))?;
                    let ctx = PairingCtx {
                        dialect,
                        writer: &writer,
                        events: &events,
                        handshake_hash,
                        pairing_index,
                        suite,
                    };
                    let outcome = match (&method, ask) {
                        (PairMethod::PairingPsk, _) => pairing::server_pairing_psk(&ctx)?,
                        (m, Some(ask)) => pairing::server_code(&ctx, *m == PairMethod::DynamicCode, &*ask)?,
                        _ => unreachable!(),
                    };
                    let lt_psk = match outcome {
                        PairOutcome::Finalized { long_term_psk } => long_term_psk,
                        PairOutcome::Aborted(reason) => {
                            return Err(anyhow!("pairing was not completed ({})", reason.replace('_', " ")).into())
                        }
                        PairOutcome::CodeMismatch => return Err(anyhow!("pairing was not completed (the code did not match)").into()),
                        PairOutcome::Left(_) => return Err(anyhow!("pairing ended unexpectedly").into()),
                    };
                    let name = hello.name.clone();
                    let cid = client_id.clone();
                    store.update(&mut |c: &mut SendspinConfig| {
                        c.player_pairings.insert(
                            cid.clone(),
                            PlayerPairing {
                                psk: b64url(&lt_psk),
                                name: Some(name.clone()),
                                instance: None,
                            },
                        );
                        c.pin_player(&cid, &renderer.instance);
                        true
                    });
                    pairing::server_send_finalize(&writer)?;
                    info!("Sendspin: paired with {}", hello.name);
                    if pair_only { return Ok(None); }
                    // Re-handshake onto the new long-term PSK.
                    let lt = ResolvedPsk::new(lt_psk, PskCategory::LongTerm);
                    let client_pub = super::keys::peer_id_to_key(&client_id)?;
                    let mut ini = super::noise::Handshake::initiator(suite, &server_priv, &client_pub, &handshake_hash, &lt.psk);
                    let p1 = serde_json::json!({ "psk_id": lt.psk_id, "psk_category": "lt" }).to_string();
                    let m1 = ini.write_message_1(p1.as_bytes())?;
                    *staged.lock().unwrap() = Some(ini);
                    writer.send_json(&channel::envelope("noise/handshake", serde_json::json!({ "data": b64url(&m1) })))?;
                    // Wait for the pump to switch keys.
                    let deadline = Instant::now() + Duration::from_secs(15);
                    loop {
                        let left = deadline.saturating_duration_since(Instant::now());
                        match events.recv_timeout(left) {
                            Ok(Event::Rehandshake(Ok((_, h)))) => {
                                handshake_hash = h;
                                break;
                            }
                            Ok(Event::Rehandshake(Err(e))) => return Err(anyhow!("re-handshake failed: {}", e).into()),
                            Ok(Event::Closed(e)) => return Err(anyhow!("connection closed after pairing: {:?}", e).into()),
                            Ok(_) => continue,
                            Err(_) => return Err(anyhow!("timed out re-keying after pairing").into()),
                        }
                    }
                    let _ = handshake_hash;
                    category = PskCategory::LongTerm;
                    if dialect == Dialect::V9 {
                        // aiosendspin 9.x re-exchanges hellos after the
                        // re-handshake.
                        writer.send_json(&proto::server_hello(server_name))?;
                        let h2 = wait_for(&writer, &events, Duration::from_secs(10), "client/hello", &|v| msg_type(v) == "client/hello")?;
                        hello = proto::parse_player_hello(payload(&h2));
                    }
                }
            }
            if category == PskCategory::LongTerm {
                // Records made before pinning existed get pinned on first use.
                let cid = client_id.clone();
                store.update(&mut |c: &mut SendspinConfig| c.pin_player(&cid, &renderer.instance));
            }
            debug!("Sendspin: {} playing on a {:?} connection", hello.name, category);
            let roles = roles_to_activate(&hello);
            writer.send_json(&proto::server_activate(dialect, true, None, Some(&roles)))?;
            let _ = writer.send_json(&proto::group_update(false, &group_id(), server_name));
            let state_msg = wait_for(&writer, &events, Duration::from_secs(15), "the speaker's state", &|v| {
                msg_type(v) == "client/state"
            })?;
            let mut state = proto::parse_player_state(payload(&state_msg));
            if state.available == Some(false) {
                // Current players report unavailable until their clock has
                // converged; give the time sync a moment before deciding
                // the speaker is busy with something else.
                let deadline = Instant::now() + Duration::from_secs(8);
                while state.available == Some(false) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(anyhow!("{} isn’t ready to play yet", hello.name).into());
                    }
                    let next = wait_for(&writer, &events, left, "the speaker to become available", &|v| msg_type(v) == "client/state")?;
                    let upd = proto::parse_player_state(payload(&next));
                    merge_state(&mut state, &upd);
                }
            }
            guard.disarm();
            Ok(Some(BringUp {
                writer,
                events: Some(events),
                dialect,
                metadata_active: roles.iter().any(|r| r == "metadata@v1"),
                hello,
                state,
            }))
        }
    }
}

/// Closes a half-built connection on error paths (the reader thread
/// would otherwise keep the socket open).
struct CloseGuard(Option<Arc<ChannelWriter>>);

impl CloseGuard {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        if let Some(w) = self.0.take() {
            w.close();
        }
    }
}

/// We stream to one player at a time: one fixed solo group.
fn group_id() -> String {
    "stream-to-speaker".to_string()
}

/// Roles we activate: the player, plus metadata when offered.
fn roles_to_activate(hello: &PlayerHello) -> Vec<String> {
    let mut roles = vec!["player@v1".to_string()];
    if hello.roles.iter().any(|r| r == "metadata@v1") {
        roles.push("metadata@v1".to_string());
    }
    roles
}

fn update_capabilities(sh: &Shared, hello: &PlayerHello, state: &PlayerState) -> Result<()> {
    let mut volume = sh.volume.lock().unwrap();
    if let Some(level) = state.volume { sh.samples.reported(level); }
    // State messages can be partial. Only a new command list changes the capabilities.
    if let Some(commands) = &state.state_commands {
        let supports = |cmd| hello.hello_commands.iter().chain(commands).any(|c| c == cmd);
        let can_volume = supports("volume");
        let can_mute = can_volume && supports("mute");
        if can_mute != volume.can_mute && sh.samples.muted() {
            if can_mute {
                sh.writer.send_json(&proto::player_command_mute(true))?;
                sh.samples.mute_accepted();
            } else {
                sh.samples.require_local_mute();
            }
        }
        volume.can_mute = can_mute;
        if can_volume != volume.can_volume {
            if can_volume {
                let desired = volume.level.unwrap_or(100).min(sh.samples.ceiling());
                let result = sh.writer.send_json(&proto::player_command_volume(desired));
                if result.is_ok() { sh.samples.awaiting_level_report(); }
                else { sh.samples.write_result(desired, false); }
                result?;
                volume.level = state.volume.map(|v| v.min(100));
            } else {
                volume.level = Some(sh.samples.ceiling());
            }
            volume.can_volume = can_volume;
            return Ok(());
        }
    }
    if volume.can_volume {
        if let Some(level) = state.volume { volume.level = Some(level.min(100)); }
    }
    Ok(())
}

/// Sample rates we resample to (an arbitrary rate could need a huge
/// filter).
const STANDARD_RATES: [u32; 11] = [8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

/// Pick the stream format: the player's highest-priority PCM/FLAC entry,
/// but prefer one at our native 44.1 kHz (no resampling) when offered.
pub fn choose_format(formats: &[AudioFormat]) -> Option<AudioFormat> {
    let producible = |f: &&AudioFormat| {
        matches!(f.codec.as_str(), "pcm" | "flac")
            && (1..=2).contains(&f.channels)
            && matches!(f.bit_depth, 16 | 24 | 32)
            && STANDARD_RATES.contains(&f.sample_rate)
            && !(f.codec == "flac" && f.bit_depth == 32)
    };
    formats
        .iter()
        .filter(producible)
        .find(|f| f.sample_rate == WIRE_SAMPLE_RATE)
        .or_else(|| formats.iter().find(producible))
        .cloned()
}

/// How far ahead of play time we send each chunk, µs.
pub fn compute_lead_us(state: &PlayerState, extra_ms: u32, buffer_capacity: u64, fmt: &AudioFormat) -> i64 {
    let min_buffer = state.min_buffer_ms.unwrap_or(500) as i64;
    let delay = state.output_delay_ms.unwrap_or(0) as i64;
    let required = i64::from(state.required_lead_time_ms.unwrap_or(0));
    let mut lead_ms = ((min_buffer + delay).max(required) + i64::from(extra_ms)).clamp(150, 12_000);
    if buffer_capacity > 0 {
        // Chunks in flight ≈ lead worth of audio (PCM bound; FLAC is smaller).
        let bytes_per_ms = (fmt.sample_rate as u64 * fmt.channels as u64 * (fmt.bit_depth as u64 / 8)) as f64 / 1000.0;
        let per_chunk_overhead = 13.0 / 20.0;
        let max_ms = (buffer_capacity as f64 * 0.9 / (bytes_per_ms + per_chunk_overhead)) as i64 - 20;
        if max_ms > 50 { lead_ms = lead_ms.min(max_ms); }
        let chunk_bytes = (bytes_per_ms * 20.0).ceil() as u64 + 13;
        let capacity_ms = (buffer_capacity / chunk_bytes).saturating_mul(20).min(i64::MAX as u64) as i64;
        lead_ms = lead_ms.max(required.min(capacity_ms));
    }
    lead_ms * 1000
}

fn control_loop(sh: Arc<Shared>, events: Events, hello: PlayerHello) {
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return;
        }
        let ev = match events.recv_timeout(Duration::from_millis(250)) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                sh.dead.store(true, Ordering::SeqCst);
                return;
            }
        };
        match ev {
            Event::Json { value, received_at } => match msg_type(&value) {
                "client/time" => answer_time(&sh.writer, &value, received_at),
                "client/state" => {
                    let st = proto::parse_player_state(payload(&value));
                    {
                        let mut cur = sh.state.lock().unwrap();
                        merge_state(&mut cur, &st);
                        if let Some(fmt) = sh.format.lock().unwrap().clone() {
                            let lead = compute_lead_us(&cur, sh.extra_latency_ms, sh.buffer_capacity, &fmt);
                            sh.lead_us.store(lead, Ordering::SeqCst);
                        }
                    }
                    if let Err(e) = update_capabilities(&sh, &hello, &st) {
                        warn!("Sendspin: couldn't hand volume control to {}: {:#}", hello.name, e);
                    }
                    if st.available == Some(false) {
                        info!("Sendspin: {} reports it is unavailable", hello.name);
                    }
                }
                "client/goodbye" => {
                    let reason = payload(&value).get("reason").and_then(Value::as_str).unwrap_or("?");
                    info!("Sendspin: {} said goodbye ({})", hello.name, reason);
                    if reason != "restart" {
                        // Spec: no automatic reconnect for these reasons.
                        *sh.ended.lock().unwrap() = Some(reason.to_string());
                    }
                    sh.dead.store(true, Ordering::SeqCst);
                    sh.writer.close();
                    return;
                }
                other => debug!("Sendspin player: ignoring {}", other),
            },
            Event::Binary { .. } => {}
            Event::Rehandshake(_) => {}
            Event::Closed(e) => {
                if !sh.stop.load(Ordering::SeqCst) {
                    warn!("Sendspin: connection to {} lost{}", hello.name, e.map(|e| format!(": {}", e)).unwrap_or_default());
                    sh.dead.store(true, Ordering::SeqCst);
                }
                return;
            }
        }
    }
}

fn merge_state(cur: &mut PlayerState, upd: &PlayerState) {
    macro_rules! take {
        ($f:ident) => {
            if upd.$f.is_some() {
                cur.$f = upd.$f.clone();
            }
        };
    }
    take!(available);
    take!(volume);
    take!(muted);
    take!(output_delay_ms);
    take!(required_lead_time_ms);
    take!(min_buffer_ms);
    take!(state_commands);
}

fn metadata_loop(sh: Arc<Shared>, np: Option<NowPlayingFn>) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut last: Option<Option<(String, String, String)>> = None;
    while !sh.stop.load(Ordering::SeqCst) {
        let cur = np.as_ref().and_then(|f| f());
        if last.as_ref() != Some(&cur) {
            let (t, a, al) = match &cur {
                Some((t, a, al)) => (Some(t.as_str()), Some(a.as_str()), Some(al.as_str())),
                None => (None, None, None),
            };
            if sh
                .writer
                .send_json(&proto::server_state_metadata(sh.dialect, now_us(), t, a, al))
                .is_err()
            {
                return;
            }
            last = Some(cur);
        }
        for _ in 0..20 {
            if sh.stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Converts our 44.1 kHz s16 stereo into the negotiated format.
struct Converter {
    resampler: Resampler,
    out_channels: usize,
}

impl Converter {
    fn new(fmt: &AudioFormat) -> Self {
        Self {
            resampler: Resampler::new(WIRE_SAMPLE_RATE, fmt.sample_rate, WIRE_CHANNELS as usize),
            out_channels: fmt.channels as usize,
        }
    }

    /// Input: LE s16 stereo bytes. Output appended as interleaved i16 at
    /// the target rate and channel count.
    fn push(&mut self, bytes: &[u8], ring: &mut VecDeque<i16>) {
        let input: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let mut out = Vec::with_capacity(input.len() * 12 / 10 + 8);
        self.resampler.process(&input, &mut out);
        if self.out_channels == 1 {
            ring.extend(out.chunks_exact(2).map(|f| ((f[0] as i32 + f[1] as i32) / 2) as i16));
        } else {
            ring.extend(out);
        }
    }
}

fn encode_pcm(samples: &[i16], bit_depth: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * (bit_depth as usize / 8));
    for &s in samples {
        match bit_depth {
            16 => out.extend_from_slice(&s.to_le_bytes()),
            24 => {
                let v = (s as i32) << 8;
                out.extend_from_slice(&v.to_le_bytes()[..3]);
            }
            _ => out.extend_from_slice(&((s as i32) << 16).to_le_bytes()),
        }
    }
    out
}

fn audio_loop(sh: &Shared, rx: Receiver<PcmFrame>, fmt: AudioFormat) -> Result<()> {
    let mut lead_us = sh.lead_us.load(Ordering::SeqCst);
    sh.running_lead_us.store(lead_us, Ordering::SeqCst);
    let rate = fmt.sample_rate as i64;
    let ch = fmt.channels as usize;
    let chunk_frames = (fmt.sample_rate / 50) as usize; // 20 ms
    let mut conv = Converter::new(&fmt);
    let mut flac = (fmt.codec == "flac").then(|| FlacEncoder::new(fmt.sample_rate, fmt.channels, fmt.bit_depth, chunk_frames as u16));
    let header = flac
        .as_ref()
        .map(|e| base64::engine::general_purpose::STANDARD.encode(e.codec_header()));
    let mut ring: VecDeque<i16> = VecDeque::with_capacity(chunk_frames * ch * 8);
    // Drop whatever queued up during bring-up: start from live audio.
    while rx.try_recv().is_ok() {}

    let mut anchor_us = now_us() + lead_us;
    let mut frames_sent: i64 = 0;
    sh.writer.send_json(&proto::stream_start_player(&fmt, header.as_deref(), now_us()))?;
    let _ = sh.writer.send_json(&proto::group_update(true, &group_id(), "Stream To Speaker"));
    let mut last_input = Instant::now();
    // Input cushion kept in the ring to ride out 10 ms input granularity
    // and scheduling jitter; drift is corrected around it with a deadband.
    let cushion = chunk_frames * 2; // ~40 ms
    let deadband = chunk_frames; // ±20 ms
    let mut filling = true;
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        // The player asked for more buffer (min_buffer / output delay):
        // push the timeline later by the difference. A smaller lead is kept
        // as is — moving earlier would overlap audio already sent.
        let wanted = sh.lead_us.load(Ordering::SeqCst);
        if wanted > lead_us {
            anchor_us += wanted - lead_us;
            lead_us = wanted;
            sh.running_lead_us.store(lead_us, Ordering::SeqCst);
        }
        let ts = anchor_us + frames_sent * 1_000_000 / rate;
        let send_at = ts - lead_us;
        // Pull input until it is time to send this chunk.
        loop {
            let now = now_us();
            if now >= send_at {
                break;
            }
            let wait = Duration::from_micros(((send_at - now) as u64).min(5_000));
            match rx.recv_timeout(wait) {
                Ok(frame) => {
                    conv.push(&frame.0, &mut ring);
                    last_input = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if sh.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        while let Ok(frame) = rx.try_recv() {
            conv.push(&frame.0, &mut ring);
            last_input = Instant::now();
        }
        let now = now_us();
        if now - send_at > 500_000 {
            // We stalled (suspend, debugger): re-glue the timeline instead
            // of bursting stale audio.
            debug!("Sendspin sender stalled {} ms; re-anchoring", (now - send_at) / 1000);
            ring.clear();
            anchor_us = now + lead_us;
            frames_sent = 0;
            filling = true;
            continue;
        }
        let backlog = ring.len() / ch;
        let input_live = last_input.elapsed() < Duration::from_millis(100);
        // Frames that go out while the cushion isn't there: none, but for
        // sound that nothing follows.
        let mut rest = 0;
        if filling && backlog >= chunk_frames + cushion {
            filling = false;
        } else if !filling && backlog < chunk_frames {
            // Underrun: play silence until the cushion is rebuilt, rather
            // than chopping a partial chunk with zeros every time. What is
            // left goes out first, straight after the sound it ends.
            filling = true;
            rest = backlog;
        } else if filling && !input_live {
            // Idle input: nothing comes to make up the cushion, and what
            // the ring holds (a sound shorter than the cushion) is played
            // out, not dropped.
            rest = backlog.min(chunk_frames);
        }
        let mut chunk: Vec<i16> = Vec::with_capacity(chunk_frames * ch);
        if filling {
            chunk.extend(ring.drain(..rest * ch));
            chunk.resize(chunk_frames * ch, 0);
        } else {
            let mut take = chunk_frames;
            let target = chunk_frames + cushion;
            if backlog > target + deadband {
                // Input clock faster than ours: skip one frame.
                for _ in 0..ch {
                    ring.pop_front();
                }
            } else if backlog + deadband < target && input_live {
                // Slower: repeat one frame.
                take = chunk_frames - 1;
            }
            for _ in 0..take * ch {
                chunk.push(ring.pop_front().unwrap_or(0));
            }
            if take < chunk_frames {
                let last: Vec<i16> = chunk[chunk.len().saturating_sub(ch)..].to_vec();
                chunk.extend(last);
            }
            chunk.resize(chunk_frames * ch, 0);
        }
        // Bound the backlog even under a runaway input.
        let cap = (chunk_frames * 10) * ch;
        while ring.len() > cap {
            ring.pop_front();
        }
        {
            let volume = sh.volume.lock().unwrap();
            if volume.can_volume {
                sh.samples.apply(&mut chunk);
            } else {
                volume.apply(&mut chunk, sh.samples.ceiling(), sh.samples.local_mute());
            }
        }
        let payload = match flac.as_mut() {
            Some(enc) => {
                let shift = fmt.bit_depth as i32 - 16;
                let wide: Vec<i32> = chunk.iter().map(|&s| (s as i32) << shift).collect();
                enc.encode(&wide)
            }
            None => encode_pcm(&chunk, fmt.bit_depth),
        };
        sh.writer
            .send_binary(&proto::audio_chunk(sh.dialect, ts, now_us(), &payload))
            .context("sending audio")?;
        if !filling || rest > 0 { sh.samples.delivered(); }
        frames_sent += chunk_frames as i64;
    }
}

/// A pre-encryption Sendspin player on loopback, for tests that need a
/// live [`PlayerSession`].
#[cfg(test)]
pub(crate) mod test_player {
    use super::*;
    use crate::sendspin::ws::{self, Accepted, WsWriter};
    use crate::sendspin::MemoryStore;
    use serde_json::json;
    use std::net::TcpListener;

    /// The player's side of the wire.
    pub(crate) struct FakePlayer {
        player: Arc<WsWriter>,
        /// Kept so the session's audio input stays open.
        pub(super) samples: crossbeam_channel::Sender<PcmFrame>,
        pub(super) heard: Receiver<ws::WsMessage>,
    }

    impl FakePlayer {
        /// The player sends a `client/state` whose player part is `player`.
        pub(crate) fn report(&self, player: Value) {
            let msg = json!({"type": "client/state", "payload": {"player": player}});
            self.player.send_text(&msg.to_string()).unwrap();
        }
    }

    pub(crate) type Peer = (Arc<WsWriter>, Receiver<ws::WsMessage>);

    pub(crate) fn listen(commands: &[&str], volume: Option<u32>) -> (SendspinRenderer, Receiver<Peer>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let commands: Vec<String> = commands.iter().map(|c| c.to_string()).collect();
        let (writer_tx, writer_rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let Accepted::WebSocket(mut r, w) = ws::accept(stream, "/sendspin", Duration::from_secs(5)).unwrap() else {
                panic!("not a WebSocket upgrade")
            };
            let hello = json!({"type": "client/hello", "payload": {
                "client_id": "fake-player",
                "name": "Fake player",
                "supported_roles": ["player@v1"],
                "player_support": {
                    "supported_formats": [{"codec": "pcm", "sample_rate": 44_100, "channels": 2, "bit_depth": 16}],
                    "buffer_capacity": 1_000_000,
                    "supported_commands": commands,
                },
            }});
            w.send_text(&hello.to_string()).unwrap();
            let mut player = json!({"state": "synchronized"});
            if let Some(v) = volume {
                player["volume"] = json!(v);
            }
            w.send_text(&json!({"type": "client/state", "payload": {"player": player}}).to_string()).unwrap();
            let (heard, messages) = crossbeam_channel::unbounded();
            writer_tx.send((w, messages)).unwrap();
            while let Ok(message) = r.recv() {
                if matches!(message, ws::WsMessage::Close) { break; }
                let _ = heard.send(message);
            }
        });
        let renderer = SendspinRenderer {
            instance: "Fake player".into(),
            friendly_name: "Fake player".into(),
            ip: addr.ip(),
            port: addr.port(),
            path: "/sendspin".into(),
        };
        (renderer, writer_rx)
    }

    /// Start a session to a player that lists `commands` in its hello and
    /// whose first state carries `volume` when given.
    pub(crate) fn connect(commands: &[&str], volume: Option<u32>) -> (PlayerSession, FakePlayer) {
        let (renderer, writer_rx) = listen(commands, volume);
        let (samples, samples_rx) = crossbeam_channel::unbounded();
        let session = PlayerSession::start(PlayerSessionConfig {
            renderer,
            server_name: "test".into(),
            store: Arc::new(MemoryStore::default()),
            samples_rx,
            extra_latency_ms: 0,
            pairing: None,
            now_playing: None,
            connect_timeout: Duration::from_secs(5),
        })
        .unwrap_or_else(|e| panic!("session to the fake player failed: {:?}", e));
        let (player, heard) = writer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (session, FakePlayer { player, samples, heard })
    }

    /// Wait until `f` holds, up to five seconds.
    pub(crate) fn eventually(f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(codec: &str, rate: u32, bits: u16) -> AudioFormat {
        AudioFormat {
            codec: codec.into(),
            sample_rate: rate,
            channels: 2,
            bit_depth: bits,
        }
    }

    fn next_audio(player: &test_player::FakePlayer, deadline: Instant) -> Vec<u8> {
        loop {
            if let super::super::ws::WsMessage::Binary(bytes) = player.heard.recv_deadline(deadline).unwrap() {
                return bytes;
            }
        }
    }

    // The V9 test player shares the server clock. Discard older queued chunks
    // and use the median to allow for a late wake on the receiving thread.
    fn measured_lead_ms(player: &test_player::FakePlayer) -> i64 {
        while player.heard.try_recv().is_ok() {}
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut lead = [0; 7];
        for sample in &mut lead {
            let chunk = next_audio(player, deadline);
            let received = now_us();
            let presentation = i64::from_be_bytes(chunk[1..9].try_into().unwrap());
            *sample = (presentation - received) / 1000;
        }
        lead.sort_unstable();
        lead[3]
    }

    #[test]
    fn a_smaller_buffer_report_shows_the_delay_of_the_running_stream() {
        let (session, player) = test_player::connect(&[], None);
        player.report(serde_json::json!({"min_buffer_ms": 800}));
        assert!(test_player::eventually(|| (measured_lead_ms(&player) - 800).abs() < 80));
        player.report(serde_json::json!({"min_buffer_ms": 200}));
        assert!(test_player::eventually(|| session.shared.state.lock().unwrap().min_buffer_ms == Some(200)));
        let actual = measured_lead_ms(&player);
        // The figure is made from the stream's running delay wherever that
        // is above what the player asks for (`App::delay_status`).
        let shown = i64::from(session.running_delay_ms());
        assert!((actual - shown).abs() < 80, "delay figure {shown} ms, median packet lead {actual} ms");
    }

    /// The running delay is the schedule the sender runs at, whichever way
    /// the player's reports go: a longer one once the sender has taken it
    /// up, a shorter one not while the stream runs. The player's own delay,
    /// which a change is counted from, is what it asks for.
    #[test]
    fn the_running_delay_is_the_lead_the_sender_runs_at() {
        let (session, player) = test_player::connect(&[], None);
        let agree = |asked: u32, runs: i64| {
            player.report(serde_json::json!({"min_buffer_ms": asked}));
            assert!(test_player::eventually(|| session.shared.state.lock().unwrap().min_buffer_ms == Some(asked)));
            assert!(test_player::eventually(|| i64::from(session.running_delay_ms()) == runs),
                "the player asked for {asked} ms: the stream runs at {} ms, not {runs} ms", session.running_delay_ms());
            let actual = measured_lead_ms(&player);
            let shown = i64::from(session.running_delay_ms());
            assert_eq!(shown, runs, "the player asked for {asked} ms");
            assert!((actual - shown).abs() < 80, "running delay {shown} ms, median packet lead {actual} ms");
            assert_eq!(session.delay_bounds().0, asked, "the player's own delay is what it asks for");
        };
        agree(700, 700);
        agree(300, 700);
        agree(900, 900);
        agree(150, 900);
    }

    #[test]
    fn audio_chunks_reach_the_player_with_its_required_lead_time() {
        let (session, player) = test_player::connect(&[], None);
        player.report(serde_json::json!({"required_lead_time_ms": 1000}));
        assert!(test_player::eventually(|| session.shared.state.lock().unwrap().required_lead_time_ms == Some(1000)));
        let lead = measured_lead_ms(&player);
        assert!(lead >= 920, "player requested 1000 ms, median packet lead {lead} ms");
    }

    #[test]
    fn a_short_first_sound_reaches_the_player_without_more_input() {
        let (_session, player) = test_player::connect(&[], None);
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = next_audio(&player, deadline); // The startup drain has finished.
        let timestamp = |chunk: &[u8]| i64::from_be_bytes(chunk[1..9].try_into().unwrap());
        let impulse = [24_000i16.to_le_bytes(), (-12_000i16).to_le_bytes()].concat();
        let mut input = vec![0; 441 * 4];
        input[..4].copy_from_slice(&impulse);
        player.samples.send(PcmFrame(Arc::new(input))).unwrap();
        loop {
            let chunk = next_audio(&player, deadline);
            if chunk[9..].chunks_exact(4).any(|s| s == impulse.as_slice()) { return; }
            assert!(timestamp(&chunk) - timestamp(&first) < 500_000,
                "the receiver got half a second of audio without the isolated stereo impulse");
        }
    }

    /// What came in goes out, also when it is less than the sender holds
    /// back and nothing follows it: a short sound after silence, from its
    /// first frame to its last.
    #[test]
    fn a_short_sound_after_silence_reaches_the_player_whole_when_nothing_follows() {
        let (_session, player) = test_player::connect(&[], None);
        let deadline = Instant::now() + Duration::from_secs(10);
        next_audio(&player, deadline); // The startup drain has finished.
        // A stream that runs: 200 ms of silence at the pace of the clock.
        let silence = PcmFrame(Arc::new(vec![0; 441 * 4]));
        for _ in 0..20 {
            player.samples.send(silence.clone()).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        // Then 10 ms of sound, marked at both ends, and nothing more.
        let first = [24_000i16.to_le_bytes(), (-12_000i16).to_le_bytes()].concat();
        let last = [(-20_000i16).to_le_bytes(), 10_000i16.to_le_bytes()].concat();
        let mut sound = vec![0; 441 * 4];
        sound[..4].copy_from_slice(&first);
        sound[440 * 4..].copy_from_slice(&last);
        player.samples.send(PcmFrame(Arc::new(sound))).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let (mut got_first, mut got_last) = (false, false);
        while !(got_first && got_last) {
            assert!(Instant::now() < until,
                "two seconds went by without the sound's first frame (heard: {got_first}) or its last (heard: {got_last})");
            let chunk = next_audio(&player, deadline);
            got_first |= chunk[9..].chunks_exact(4).any(|frame| frame == first.as_slice());
            got_last |= chunk[9..].chunks_exact(4).any(|frame| frame == last.as_slice());
        }
    }

    #[test]
    #[ignore = "open: the two Sendspin software volume controls follow different curves"]
    fn level_fifty_applies_comparable_gain_on_both_sendspin_software_controls() {
        let tone = 12_000i16;
        let peaks = |level| {
            let mut player = [tone; 2];
            PlayerVolume::new(&PlayerHello::default(), &PlayerState::default(), level).apply(&mut player, 100, false);
            let mut input = tone.to_le_bytes();
            crate::sendspin::source::scale_to_level(&mut input, level);
            (player[0], i16::from_le_bytes(input))
        };
        assert_eq!(peaks(100), (tone, tone));
        let (player, input) = peaks(50);
        let difference_db = 20.0 * (f64::from(player) / f64::from(input)).log10();
        assert!(difference_db.abs() < 1.0, "level 50 peaks: fixed player {player}, Music Assistant input {input} ({difference_db:.1} dB apart)");
    }

    #[test]
    fn format_choice_prefers_native_rate_then_priority() {
        let fmts = vec![f("opus", 48_000, 16), f("flac", 48_000, 24), f("pcm", 44_100, 16)];
        assert_eq!(choose_format(&fmts).unwrap(), f("pcm", 44_100, 16));
        let fmts = vec![f("opus", 48_000, 16), f("flac", 48_000, 24), f("pcm", 48_000, 16)];
        assert_eq!(choose_format(&fmts).unwrap(), f("flac", 48_000, 24));
        assert!(choose_format(&[f("opus", 48_000, 16)]).is_none());
        assert!(choose_format(&[f("pcm", 44_101, 16)]).is_none());
        assert_eq!(choose_format(&[f("pcm", 47_999, 16), f("pcm", 96_000, 24)]).unwrap(), f("pcm", 96_000, 24));
    }

    #[test]
    fn lead_respects_buffer_capacity() {
        let st = PlayerState {
            min_buffer_ms: Some(1000),
            output_delay_ms: Some(50),
            ..Default::default()
        };
        let fmt = f("pcm", 48_000, 16);
        assert_eq!(compute_lead_us(&st, 0, 0, &fmt), 1_050_000);
        // 100 KB of buffer at 192 KB/s caps the lead well below 1 s.
        let capped = compute_lead_us(&st, 0, 100_000, &fmt);
        assert!(capped < 500_000 && capped > 300_000, "{}", capped);
        // Unknown min buffer falls back to 500 ms; floor of 150 ms.
        let st0 = PlayerState { min_buffer_ms: Some(0), ..Default::default() };
        assert_eq!(compute_lead_us(&st0, 0, 0, &fmt), 150_000);
    }

    #[test]
    fn required_lead_includes_extra_delay_and_fits_complete_chunks() {
        let fmt = f("pcm", 44_100, 16);
        let chunk = 882 * 4 + 13;
        for ms in [200, 800, 1500] {
            let state = PlayerState { min_buffer_ms: Some(100), required_lead_time_ms: Some(ms), ..Default::default() };
            let fits = u64::from(ms / 20) * chunk;
            assert_eq!(compute_lead_us(&state, 0, fits, &fmt), i64::from(ms) * 1000);
            assert!(compute_lead_us(&state, 0, fits - 1, &fmt) < i64::from(ms) * 1000);
            assert_eq!(compute_lead_us(&state, 100, fits * 3, &fmt), i64::from(ms + 100) * 1000);
        }
    }

    #[test]
    fn a_players_required_lead_fits_in_its_advertised_buffer() {
        let state = proto::parse_player_state(&serde_json::json!({"player": {
            "min_buffer_ms": 100, "required_lead_time_ms": 800, "output_delay_ms": 0
        }}));
        let lead = compute_lead_us(&state, 0, 1_000_000, &f("pcm", 44_100, 16));
        assert!(lead >= 800_000, "scheduled {lead} us ahead for a player requiring 800000 us");
    }

    #[test]
    fn pcm_encoding_widths() {
        assert_eq!(encode_pcm(&[0x1234], 16), vec![0x34, 0x12]);
        assert_eq!(encode_pcm(&[0x1234], 24), vec![0x00, 0x34, 0x12]);
        assert_eq!(encode_pcm(&[-1], 32), vec![0x00, 0x00, 0xFF, 0xFF]);
    }

    #[test]
    fn ids_roundtrip_through_discovery_state() {
        let st = SendspinDiscoveryState::new();
        let r = SendspinRenderer {
            instance: "Kitchen Speaker".into(),
            friendly_name: "Kitchen".into(),
            ip: "192.168.1.5".parse().unwrap(),
            port: 8928,
            path: "/sendspin".into(),
        };
        st.insert(r.clone());
        assert_eq!(r.stable_id(), "sendspin:kitchen speaker");
        assert_eq!(st.find_by_id(&r.stable_id()), Some(r.clone()));
        assert_eq!(r.url(), "ws://192.168.1.5:8928/sendspin");
        st.remove_fullname("Kitchen Speaker._sendspin._tcp.local.");
        assert!(st.renderers().is_empty());
    }

    #[test]
    fn a_player_that_never_reports_a_level_has_none() {
        let (session, player) = test_player::connect(&["volume", "mute"], None);
        assert_eq!(session.volume(), None);
        // A later state without a level leaves it unknown.
        player.report(serde_json::json!({"muted": false}));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(session.volume(), None);
        // Once it reports one, that level counts.
        player.report(serde_json::json!({"volume": 40}));
        assert!(test_player::eventually(|| session.volume() == Some(40)));
        // A request alone leaves the last report intact.
        session.set_volume_pct(25).unwrap();
        assert_eq!(session.volume(), Some(40));
        player.report(serde_json::json!({"volume": 25}));
        assert!(test_player::eventually(|| session.volume() == Some(25)));
    }

    #[test]
    fn a_volume_request_waits_for_the_player_to_confirm_its_new_level() {
        let (session, player) = test_player::connect(&["volume"], Some(70));
        assert_eq!(session.volume(), Some(70));
        session.set_volume_pct(24).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let super::super::ws::WsMessage::Text(text) = player.heard.recv_deadline(deadline).unwrap() {
                if serde_json::from_str::<Value>(&text).unwrap() == proto::player_command_volume(24) { break; }
            }
        }
        assert_ne!(session.volume(), Some(24), "24 was requested but the player's last report was 70");
    }

    #[test]
    fn an_accepted_mute_leaves_the_samples_alone_so_an_unmute_is_heard_at_once() {
        let (session, player) = test_player::connect(&["volume", "mute"], Some(70));
        session.set_mute(true).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let super::super::ws::WsMessage::Text(text) = player.heard.recv_deadline(until).unwrap() {
                if serde_json::from_str::<Value>(&text).unwrap() == proto::player_command_mute(true) { break; }
            }
        }
        let tone = PcmFrame(Arc::new(16_000i16.to_le_bytes().repeat(882 * 2)));
        loop {
            player.samples.send(tone.clone()).unwrap();
            let chunk = next_audio(&player, until);
            if chunk[9..].chunks_exact(2).any(|s| s == 16_000i16.to_le_bytes()) { break; }
        }
        session.set_mute(false).unwrap();
    }

    #[test]
    fn a_local_mute_moves_to_the_player_when_it_gains_the_command() {
        let (session, player) = test_player::connect(&["volume"], Some(70));
        let samples = &session.shared.samples;
        session.set_mute(true).unwrap();
        assert!(samples.local_mute());
        player.report(serde_json::json!({"supported_commands": ["volume", "mute"]}));
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let super::super::ws::WsMessage::Text(text) = player.heard.recv_deadline(until).unwrap() {
                if serde_json::from_str::<Value>(&text).unwrap() == proto::player_command_mute(true) { break; }
            }
        }
        assert!(test_player::eventually(|| samples.muted() && !samples.local_mute()));
        player.report(serde_json::json!({"supported_commands": ["volume"]}));
        assert!(test_player::eventually(|| samples.local_mute()));
    }

    #[test]
    fn a_player_reports_its_level_as_it_connects() {
        let (session, player) = test_player::connect(&["volume"], Some(130));
        assert_eq!(session.volume(), Some(100));
        player.report(serde_json::json!({"volume": 35}));
        assert!(test_player::eventually(|| session.volume() == Some(35)));
    }

    #[test]
    fn a_fixed_player_gets_scaled_samples_until_it_accepts_volume_commands() {
        use super::super::ws::WsMessage;
        let (session, player) = test_player::connect(&["mute"], Some(40));
        let input = PcmFrame(Arc::new(16_000i16.to_le_bytes().repeat(882 * 2 * 4)));
        let hear = |wanted: i16| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                player.samples.send(input.clone()).unwrap();
                if let WsMessage::Binary(bytes) = player.heard.recv_deadline(deadline).unwrap() {
                    let samples = &bytes[9..];
                    assert_eq!(samples.len(), 882 * 2 * 2);
                    if samples.chunks_exact(2).all(|s| s == wanted.to_le_bytes()) { return; }
                }
                assert!(Instant::now() < deadline);
            }
        };
        assert_eq!(session.volume(), Some(100));
        hear(16_000);
        session.set_volume_pct(50).unwrap();
        hear(2_000);
        session.set_mute(true).unwrap();
        hear(0);
        session.set_mute(false).unwrap();
        hear(2_000);
        session.set_volume_pct(0).unwrap();
        hear(0);
        session.set_volume_pct(50).unwrap();
        hear(2_000);
        player.report(serde_json::json!({"supported_commands": ["volume"], "volume": 80}));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let WsMessage::Text(text) = player.heard.recv_deadline(deadline).unwrap() {
                let msg: Value = serde_json::from_str(&text).unwrap();
                if msg == proto::player_command_volume(50) { break; }
            }
            assert!(Instant::now() < deadline);
        }
        player.report(serde_json::json!({"muted": false}));
        assert_eq!(session.volume(), Some(80));
        hear(16_000);
    }

}
