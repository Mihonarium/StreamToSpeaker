//! AirPlay 2 session: HomeKit transient pairing + encrypted RTSP setup +
//! ChaCha20-Poly1305 realtime audio (PCM or ALAC) or buffered AAC, timed
//! over NTP or PTP.
//!
//! This is the AirPlay-2 sibling of [`crate::airplay::session`] (which
//! handles legacy RAOP). It targets the `_airplay._tcp` endpoint and is
//! the path used for HomePod and other AP2-only receivers.
//!
//! ## Timing
//!
//! Two timing backends, chosen by the receiver's advertised capability:
//!
//! - **NTP** (`timingProtocol: NTP`) — the classic RAOP timing/sync
//!   packets (`0x80 0xD2/0xD3` timing, `0xD4` sync), which OwnTone
//!   confirms AirPlay 2 receivers still speak. Used for receivers that
//!   don't mandate PTP.
//! - **PTP** (`timingProtocol: PTP`) — IEEE-1588 for receivers that
//!   advertise `SupportsPTP`. A HomePod session serves the PC clock or
//!   follows the grandmaster announced by its members. The media scheduler
//!   and control syncs use that same domain (see [`crate::airplay::ap2_ptp`]).

use crate::model::text::{t, Lang};
use anyhow::{Context, Result};
use byteorder::{BigEndian, ByteOrder};
use crossbeam_channel::{Receiver, TryRecvError};
use log::{debug, info, warn};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::airplay::alac::build_uncompressed_alac_frame;
use crate::airplay::ap2_crypto::AudioSealer;
use crate::airplay::ap2_events::spawn_event_channel;
use crate::airplay::ap2_health::{
    log_notice, raop_db_to_volume_pct, AnchorAction, AnchorFailure, AnchorRetry, Ap2Fault, DeviceVolume,
    FaultChannel, FaultSlot, FeedbackAction, FeedbackMonitor, SendHealth, VolumeTracker, FEEDBACK_INTERVAL,
};
use crate::airplay::ap2_ptp::{
    spawn_homepod_clock, spawn_clock_on, ClockMode, ClockStatus, FORCE_HOMEPOD_CLOCK_MODE, FOLLOW_SETUP_TIMEOUT, PortsProblem, PtpMaster, PtpPorts, PtpTimeline, PTP_PORTS,
};
use crate::airplay::ap2_resend::Retransmitter;
use crate::airplay::ap2_crypto::ChannelCipher;
use crate::airplay::ap2_realtime::{pcm_be_payload, MemberLink, RealtimeGroup, RealtimeRun};
use crate::airplay::ap2_rtsp::{
    Ap2Rtsp, InfoPoll, InfoVolume, PairVerifyError, RealtimeCodec, StreamSetupRefused, TransientOutcome,
};
use crate::airplay::discovery::AirPlayRenderer;
use crate::airplay::evidence::{AnchorWatch, ClockEvent, ClockObserver, EvidenceProbe, FIRST_HOMEPOD_CLOCK};
use crate::airplay::hap_pairing::StoredPairing;
use crate::airplay::record::AirPlayWay;
use crate::airplay::pacing;
use crate::airplay::rtp::{
    bind_udp, random_initial_rtptime, random_initial_seq, random_ssrc, AlacFrames, FRAMES_PER_PACKET,
};
use crate::airplay::session::{mute_db, volume_pct_to_raop_db, write_start_mute, write_start_volume, StartingVolume};
use crate::airplay::timing::{
    spawn_resend_responder, spawn_sync_sender, spawn_sync_sender_ptp, spawn_timing_responder, NextPacket,
    ResendBuffer, AIRPLAY2_SYNC_ORDER,
};
use crate::http_server::PcmFrame;
use crate::WIRE_SAMPLE_RATE;

/// Default AirPlay 2 RTSP port if the device didn't advertise one. Public
/// so the app's PIN-pairing ceremony dials the same port as the session.
pub const DEFAULT_AIRPLAY_PORT: u16 = 7000;
/// Receiver playback latency in samples for the sync anchor. 88200 = 2 s —
/// what iTunes actually uses with Sonos (packet-capture verified).
const DEFAULT_LATENCY_SAMPLES: u32 = 88200;
/// Below this configured anchor the buffered stream — which holds 1-2 s
/// regardless of what we ask — is skipped in favour of realtime, the
/// only AirPlay 2 stream kind that can actually deliver low latency.
const LOW_LATENCY_REALTIME_MS: u32 = 1000;
/// How far in the future the buffered stream's SETRATEANCHORTIME anchor is
/// placed — the receiver buffers packets until this point, absorbing
/// startup jitter.
const ANCHOR_LEAD_NS: u64 = 500_000_000;
/// Recently-sent packets retained for retransmit (~4 s at 44.1 kHz).
const RESEND_BUFFER_PACKETS: usize = 512;
/// Whether the general path answers the receiver's event-channel requests
/// for every receiver, as iOS senders do (decrypted with the pairing's event
/// keys and each answered 200), rather than for HomePods alone. Only a
/// HomePod's session still ends when the receiver closes the channel. Going
/// back (false): other receivers' event channels are kept open and drained
/// with no replies, as before.
const ANSWER_EVENTS_FOR_EVERY_RECEIVER: bool = true;

/// Whether a general-path session timed over NTP answers the receiver's
/// timing requests from before the RTSP connection, as the AirPlay 1 session
/// does: a receiver asks for the time while SETUP is in flight, and one
/// that gets no answer may hold back its reply to SETUP. Going back
/// (false): the timing responder starts after RECORD, as before.
const NTP_TIMING_BEFORE_SETUP: bool = true;

/// OwnTone and saundo RECORD after the event connection and before the stream
/// SETUP. False moves RECORD after stream SETUP and restores the HomePod
/// profile's Range and RTP-Info on that late request.
const RECORD_BEFORE_STREAM_SETUP: bool = true;
/// False avoids discarding the HomePod stream on startup. True restores
/// the old FLUSH naming the first packet, after RECORD and stream SETUP.
const FLUSH_HOMEPOD_AT_START: bool = false;
/// Give an NTP receiver time to complete its first timing exchange. Zero
/// sends SETUP immediately. Receivers that never ask can still connect.
const FIRST_TIMING_WAIT: Duration = Duration::from_secs(2);
/// OwnTone and airplay-cli use SSRC zero for realtime PTP media. None
/// restores a random SSRC. The stream connection ID stays independent.
const PTP_MEDIA_SSRC: Option<u32> = Some(0);
/// Send the plain address list when a native pair starts following. False omits it.
const FOLLOW_PAIR_SETPEERS: bool = true;
/// Set one level on every member, leader first. True sends volume and mute
/// only to the leader, as tuxplay does on its HomePod pairs.
const PAIR_VOLUME_LEADER_ONLY: bool = false;

/// Device-volume read-back cadence (`GET /info`).
const VOLUME_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Response budget for one read-back request — short, so a slow receiver
/// never holds the shared control connection for long.
const VOLUME_POLL_TIMEOUT: Duration = Duration::from_millis(1000);

pub struct AirPlay2SessionConfig {
    pub family: crate::delay::Family,
    pub loss_history: crate::airplay::loss::LossHistory,
    /// Earlier explicit buffer settings named the sync depth.
    pub legacy_sync_depth: bool,
    /// Last type-96 arrival-to-render report, if SETUP omits it this time.
    pub prior_need_ms: Option<u32>,
    pub renderer: AirPlayRenderer,
    pub local_ip: IpAddr,
    pub samples_rx: Receiver<PcmFrame>,
    pub initial_volume: Option<u32>,
    /// With no recent app level, read initialVolume and apply this ceiling.
    pub adopt_volume_up_to: Option<u32>,
    /// Protect the audio from its first packet, including a mute inherited from Windows.
    pub volume_limit: Option<u32>,
    pub initially_muted: bool,
    /// Skip buffered mode and use the low-latency realtime stream even on
    /// receivers that advertise buffered support (user_config experiment
    /// switch — realtime is ~250 ms vs buffered's 1-2 s, but some
    /// receivers only truly play buffered).
    pub prefer_realtime: bool,
    /// Sync-anchor latency target in ms (user_config `airplay_latency_ms`,
    /// already clamped). Drives the realtime stream's declared
    /// `latencyMin/Max` and its sync-packet anchor; below
    /// [`LOW_LATENCY_REALTIME_MS`] buffered mode is skipped outright.
    pub latency_ms: u32,
    /// This receiver's stored HomeKit pairing, if it was PIN-paired earlier
    /// (Apple TV with access control), keys already parsed. When present,
    /// the session pair-verifies with it and never falls back to transient
    /// pairing.
    pub stored_pairing: Option<StoredPairing>,
    /// Stream HomePods with the low-latency realtime profile (see
    /// [`AirPlay2Session::start`]); `false` keeps single HomePods on the
    /// general path (buffered when supported). Stereo pairs always use it.
    pub homepod_realtime: bool,
    /// Playout delay for the HomePod realtime profile, in ms.
    pub homepod_latency_ms: u32,
    /// The receiver refused the buffered stream lately (its record says so,
    /// see `App::airplay_route`): the session sends the realtime stream at
    /// `latency_ms` without offering the buffered one.
    pub buffered_refused_before: bool,
    /// Last successful clock arrangement for this speaker.
    pub preferred_clock: Option<ClockMode>,
    pub clock_observer: Option<ClockObserver>,
}

/// Typed outcome of [`AirPlay2Session::start`], so the caller's policy
/// decisions (launch the PIN ceremony? which words?) are compiler-checked
/// matches instead of string sniffing or fragile anyhow downcasts that
/// silently break under a future `.map_err` re-wrap.
///
/// No outcome is grounds for deleting the stored pairing: no refusal is
/// authenticated (see [`PairVerifyError`]). A new PIN pairing replaces it,
/// and only the user removes it.
#[derive(Debug, thiserror::Error)]
pub enum Ap2StartError {
    /// The receiver refused transient pairing (HTTP 470) and no stored
    /// credentials exist: it needs a one-time PIN ceremony (Apple TV with
    /// access control / "Require Device Verification").
    #[error("receiver requires one-time PIN pairing")]
    NeedsPin,
    /// Pair-verify with the stored pairing got an answer from something
    /// that never proved it holds the paired accessory's key: another
    /// device at the address, an impostor, or the accessory reset to new
    /// keys.
    #[error("the receiver didn't prove it is the paired device: {0:#}")]
    PairingNotProven(#[source] anyhow::Error),
    /// The receiver proved it is the paired accessory, then refused this
    /// PC's pairing (it no longer knows it — removed on the device, or a
    /// reset); possibly forged by a relay.
    #[error("the receiver no longer accepts this PC's pairing: {0:#}")]
    PairingRefused(#[source] anyhow::Error),
    /// Everything else (connect failures, SETUP refusals, timeouts, a
    /// pair-verify that got no answer, …).
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Volume and mute for one AirPlay 2 session (every pair member); see
/// [`AirPlay2Session::volume_control`].
#[derive(Clone)]
pub struct VolumeHandle {
    rtsp: Arc<Mutex<Ap2Rtsp>>,
    followers: Vec<Arc<Mutex<Ap2Rtsp>>>,
    pub(crate) samples: Arc<crate::volume_sync::ReceiverAudio>,
    volume_pct: Arc<AtomicU32>,
    volume: Arc<Mutex<VolumeTracker>>,
}

impl VolumeHandle {
    pub(crate) fn remember_volume_pct(&self, vol: u32) {
        self.volume_pct.store(vol.min(100), Ordering::Relaxed);
    }

    pub fn set_volume_pct(&self, vol: u32) -> Result<()> {
        self.remember_volume_pct(vol);
        let seq = self.volume.lock().unwrap().on_write(vol, Instant::now());
        let res = self.set_volume_db_all(volume_pct_to_raop_db(vol));
        self.samples.write_result(vol, res.is_ok());
        if res.is_err() {
            self.volume.lock().unwrap().on_write_failed(seq);
        }
        res
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.samples.mute(muted);
        let level = self.volume_pct.load(Ordering::Relaxed);
        let db = mute_db(muted, level);
        let result = self.set_volume_db_all(db);
        if muted {
            if result.is_ok() { self.samples.mute_accepted(); }
        } else {
            self.samples.write_result(level, result.is_ok());
        }
        result
    }

    /// Write the volume to every member, leader first. Every member is
    /// tried; the first failure is returned.
    fn set_volume_db_all(&self, db: f32) -> Result<()> {
        let mut result = self.rtsp.lock().unwrap().set_volume(db);
        if PAIR_VOLUME_LEADER_ONLY {
            return result;
        }
        for f in &self.followers {
            let r = f.lock().unwrap().set_volume(db);
            if result.is_ok() {
                result = r;
            }
        }
        result
    }
}

/// A live AirPlay 2 session.
pub struct AirPlay2Session {
    pub renderer: AirPlayRenderer,
    rtsp: Arc<Mutex<Ap2Rtsp>>,
    /// The handshake adopted or successfully set the initial volume.
    pub(crate) start_volume_known: bool,
    /// Last volume (0..=100) pushed to the receiver; restored on unmute.
    pub(crate) samples: Arc<crate::volume_sync::ReceiverAudio>,
    volume_pct: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    /// Set by background threads when the session has demonstrably died
    /// (see [`FaultSlot`]: audio sends failing for the grace period, a
    /// buffered TCP write failure, a /feedback fault, the event channel
    /// closing). The engine looks at it for a dropout.
    dead: Arc<AtomicBool>,
    /// Why the session died, once a thread has raised a fault.
    faults: FaultSlot,
    /// Device-volume read-back state.
    volume: Arc<Mutex<VolumeTracker>>,
    /// Retransmission counters (realtime stream only; buffered has no
    /// resend path and leaves them at zero).
    resend_stats: Vec<Arc<crate::airplay::timing::ResendStats>>,
    pub(crate) lead_ms: u32,
    render_floor_ms: Option<u32>,
    /// How many times the receiver has asked this PC for the time (a
    /// session that keeps time over NTP; the others have `ptp_session`).
    asked_for_time: Arc<AtomicU32>,
    /// What the session shows of its receiver's clock and of the buffered
    /// stream (see `airplay::evidence`), readable after the session ended.
    evidence: EvidenceProbe,
    threads: SessionThreads,
    ptp_session: Option<PtpMaster>,
    /// (next 23-bit seq, next rtptime) for the buffered stream — read at
    /// stop() to send FLUSHBUFFERED before TEARDOWN. None for
    /// realtime sessions.
    buffered_flush: Option<(Arc<AtomicU32>, Arc<AtomicU32>)>,
    /// Clone of the buffered data TCP stream — stop() shuts it down to
    /// unblock a sender wedged in a full-buffer write before joining it.
    data_stream: Option<TcpStream>,
    _audio_socket: Option<UdpSocket>,
    /// Control connections of the other stereo-pair members (the leader's
    /// is `rtsp`). Volume goes to the leader first, then these.
    followers: Vec<Arc<Mutex<Ap2Rtsp>>>,
    /// The largest `latencyMin` a member reported in its stream SETUP reply
    /// above the latency it was asked for, in samples (HomePod profile
    /// only).
    receiver_min_samples: Option<u32>,
    /// The most a member reported it needs between a packet's arrival and
    /// its playing on type 96, ms.
    receiver_need_ms: Option<u32>,
    /// A pair's largest need including its model estimate for an unreported member.
    pair_need_with_defaults_ms: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
#[error("receiver requires a pinned lead of {0} ms")]
struct RepinLead(u32);

#[derive(Debug, PartialEq, Eq)]
enum ClockSetup { Proceed, Wait, RetryOtherMode }

/// The evidence deadline is a decision point. Silence alone tells us
/// nothing about a serving attempt. A follower must have a qualified lock.
fn clock_setup(timeline: &PtpTimeline, at: Instant, deadline: Instant) -> ClockSetup {
    if timeline.mode() == ClockMode::Serve || timeline.clock_status(at).ready {
        ClockSetup::Proceed
    } else if at < deadline {
        ClockSetup::Wait
    } else {
        ClockSetup::RetryOtherMode
    }
}

impl AirPlay2Session {
    /// Bring up a session. HomePods with PTP (and every stereo pair) take
    /// the realtime HomePod profile ([`AirPlay2Session::start_homepod_realtime`])
    /// unless `homepod_realtime` is off; every other receiver takes the
    /// general path below.
    pub fn start(cfg: AirPlay2SessionConfig) -> std::result::Result<Self, Ap2StartError> {
        if bring_up_route(&cfg, aac_encoder_available) == BringUpRoute::HomePodRealtime {
            return Self::start_homepod_realtime(cfg, FOLLOW_SETUP_TIMEOUT, pair_member, spawn_homepod_clock);
        }
        let port = cfg.renderer.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT);
        info!(
            "AirPlay 2: starting session to {} ({}:{})",
            cfg.renderer.friendly_name, cfg.renderer.ip, port
        );

        // UDP sockets for audio (out), control (sync out), timing (responder).
        let audio_socket = bind_udp(cfg.local_ip).context("bind AP2 audio UDP")?;
        let control_socket = bind_udp(cfg.local_ip).context("bind AP2 control UDP")?;
        let timing_socket = bind_udp(cfg.local_ip).context("bind AP2 timing UDP")?;
        let control_port = control_socket.local_addr().context("AP2 control socket addr")?.port();
        let timing_port = timing_socket.local_addr().context("AP2 timing socket addr")?.port();

        let sockets = Ap2Sockets { audio: audio_socket, control: control_socket, timing: timing_socket, control_port, timing_port };
        Self::start_general(cfg, sockets, BringUpEnv::real(), |cfg| {
            let mut rtsp = Ap2Rtsp::connect(cfg.renderer.ip, port, cfg.local_ip, Duration::from_secs(5))
                .context("AirPlay 2 RTSP connect")?;
            // HomePods get the stricter connection handling (framing checks,
            // short TEARDOWN wait); other receivers keep the lenient one.
            let homepod = cfg.renderer.is_homepod();
            rtsp.set_strict(homepod);

            // Canonical opener — iOS sends GET /info before pairing. Some
            // receivers initialise per-connection state on it; harmless
            // everywhere else, so failure is non-fatal.
            if let Err(e) = rtsp.get_info() {
                warn!("AirPlay 2 GET /info failed (continuing): {:#}", e);
            }

            let audio_key = pair_member(&mut rtsp, cfg.stored_pairing.as_ref(), &cfg.renderer.friendly_name)?;
            info!("AirPlay 2: paired with {}", cfg.renderer.friendly_name);
            Ok((rtsp, audio_key))
        })
    }

    #[cfg(test)]
    fn start_paired(
        cfg: AirPlay2SessionConfig, rtsp: Ap2Rtsp, audio_key: [u8; 32], sockets: Ap2Sockets, env: BringUpEnv,
    ) -> std::result::Result<Self, Ap2StartError> {
        Self::start_general(cfg, sockets, env, |_| Ok((rtsp, audio_key)))
    }

    fn start_general(
        cfg: AirPlay2SessionConfig,
        sockets: Ap2Sockets,
        env: BringUpEnv,
        open_control: impl FnOnce(&AirPlay2SessionConfig) -> std::result::Result<(Ap2Rtsp, [u8; 32]), Ap2StartError>,
    ) -> std::result::Result<Self, Ap2StartError> {
        let Ap2Sockets { audio: audio_socket, control: control_socket, timing: timing_socket, control_port, timing_port } =
            sockets;
        let homepod = cfg.renderer.is_homepod();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(dead.clone(), cfg.renderer.friendly_name.clone())
            .with_key(cfg.renderer.stable_id())
            .with_control(SocketAddr::new(cfg.renderer.ip, cfg.renderer.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT)));
        let mut bring_up = BringUp::new(&stop_flag, &faults);
        let mut resend_stats = Vec::new();
        // Timing-protocol choice: receivers advertising SupportsPTP (bit 41)
        // get the full PTP path — field-tested on a SYMFONISK whose current
        // firmware stalls the stream SETUP under timingProtocol=NTP (NTP
        // appears as vestigial as its RAOP). For PTP **we are the
        // grandmaster** — start the master first so its clock identity goes
        // into the SETUP payload and the clock (plus Announce/Signaling) is
        // already being served when the receiver processes it.
        let use_ptp = cfg.renderer.expects_ptp();
        info!(
            "AirPlay 2: timing for {} = {} (model {:?}, software {:?})",
            cfg.renderer.friendly_name,
            if use_ptp { "PTP (we serve as grandmaster)" } else { "NTP" },
            cfg.renderer.model.as_deref().unwrap_or("?"),
            cfg.renderer.firmware.as_deref().unwrap_or("?"),
        );
        // Over NTP the receiver asks this PC for the time from the moment it
        // learns the timing port, while SETUP is still in flight: answer it
        // from before the first SETUP (see NTP_TIMING_BEFORE_SETUP).
        let asked_for_time = Arc::new(AtomicU32::new(0));
        let mut timing_socket = Some(timing_socket);
        if !use_ptp && NTP_TIMING_BEFORE_SETUP {
            let socket = timing_socket.take().expect("the timing socket is still here");
            bring_up.threads.timing = Some(
                spawn_timing_responder(socket, stop_flag.clone(), cfg.renderer.friendly_name.clone(), cfg.renderer.ip, asked_for_time.clone())
                    .context("spawning AP2 timing responder")?,
            );
        }
        let (mut rtsp, audio_key) = open_control(&cfg)?;
        let start_volume = StartingVolume::read(cfg.initial_volume, cfg.adopt_volume_up_to, || rtsp.starting_volume_db());
        let event_ciphers = rtsp.take_event_ciphers();
        // Shared from RECORD on (the buffered sender anchors on it, the
        // feedback keepalive posts to it, volume changes arrive from other
        // threads); held by the bring-up until then.
        let rtsp = Arc::new(Mutex::new(rtsp));
        bring_up.hold(&rtsp);
        let mut conn = rtsp.lock().unwrap();

        let group = cfg.renderer.pair.as_ref().map(|pair| pair.tsid.as_str());
        let timing_setup = if use_ptp {
            let ptp = bring_up.ptp.insert(
                spawn_clock_on(
                    &[cfg.renderer.ip],
                    cfg.local_ip,
                    env.ptp_ports,
                    cfg.renderer.friendly_name.clone(),
                    matches!(cfg.family, crate::delay::Family::AppleTv | crate::delay::Family::OtherApple),
                    ClockMode::Serve,
                )
                .context("starting AP2 PTP master")?,
            );
            conn.setup_timing_ptp(ptp.timeline.clock_id, &ptp.clock_uuid, homepod, group).context("AP2 SETUP(timing/PTP)")?
        } else {
            conn.setup_timing_ntp(timing_port, homepod, group).context("AP2 SETUP(timing/NTP)")?
        };
        let event_port = timing_setup.event_port;

        // Open the event channel: the receiver withholds its RECORD response
        // until the sender has a TCP connection to its eventPort. Its
        // requests are decrypted and answered 200 (on every receiver with
        // ANSWER_EVENTS_FOR_EVERY_RECEIVER, else on HomePods only, the others'
        // drained); the receiver closing it ends a HomePod's session.
        bring_up.threads.event = spawn_event_channel(
            cfg.renderer.ip,
            event_port,
            event_ciphers.filter(|_| homepod || ANSWER_EVENTS_FOR_EVERY_RECEIVER),
            stop_flag.clone(),
            faults.clone(),
            homepod,
            cfg.renderer.friendly_name.clone(),
        );

        if RECORD_BEFORE_STREAM_SETUP {
            conn.record().context("AP2 RECORD")?;
        }
        if !use_ptp && NTP_TIMING_BEFORE_SETUP {
            let deadline = Instant::now() + FIRST_TIMING_WAIT;
            while asked_for_time.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                if crate::engine::cancel::cancelled() {
                    return Err(anyhow::anyhow!(crate::app::SUPERSEDED).into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        // Stream kind: buffered (type 103, TCP — what iOS actually uses,
        // and seemingly the only kind current Sonos firmware truly plays)
        // when the receiver advertises bit 40 and we're on PTP; realtime
        // (type 96, UDP) otherwise. The buffered codec is AAC-LC via the
        // Windows-provided Media Foundation encoder — what Apple's senders
        // send as buffered audio, to a Sonos too; this app's buffered AAC
        // has not been heard on a Sonos. Without that encoder (Windows
        // N editions without the Media Feature Pack) the session is the
        // realtime one a person who chose realtime gets; a refused buffered
        // SETUP falls back to realtime too. Every rejection is visible.
        let latency_samples = crate::airplay::timing::latency_ms_to_samples(cfg.latency_ms);
        let offset = crate::delay::receiver_offset_frames(cfg.family);
        let model_need = cfg.prior_need_ms.unwrap_or_else(|| crate::delay::model_render_ms(&cfg.renderer));
        let declared_lead = latency_samples.max(offset).max(crate::airplay::timing::latency_ms_to_samples(
            model_need + crate::delay::HOMEPOD_NEED_MARGIN_MS));
        let low_latency = cfg.latency_ms < LOW_LATENCY_REALTIME_MS;
        let mut want_buffered = wants_buffered(&cfg);
        if cfg.prefer_realtime {
            info!("AirPlay 2: prefer_realtime_airplay set — using the realtime stream");
        } else if cfg.buffered_refused_before && use_ptp && cfg.renderer.offers_buffered_stream() {
            info!(
                "AirPlay 2: {} couldn't take the buffered stream before — using the realtime stream at {} ms",
                cfg.renderer.friendly_name, cfg.latency_ms
            );
        } else if low_latency && use_ptp && cfg.renderer.supports_buffered_audio() {
            info!(
                "AirPlay 2: airplay_latency_ms={} is below {} ms — using the realtime stream \
                 (buffered holds seconds regardless)",
                cfg.latency_ms, LOW_LATENCY_REALTIME_MS
            );
        }
        if want_buffered {
            if let Err(e) = (env.aac_encoder)() {
                info!(
                    "AirPlay 2: the buffered stream needs Windows' AAC encoder, which is not available \
                     ({e:#}); using the realtime stream instead"
                );
                want_buffered = false;
            }
        }
        let payload = RealtimeCodec::for_receivers(std::iter::once(cfg.renderer.codecs.as_slice()));
        // The buffered SETUP failed: this session goes on with the realtime
        // stream. Where the receiver answered it with a refusal, the
        // session's evidence says so, for the speaker's record (the next
        // connects go straight to realtime); no answer, or a 200 this app
        // can't read, says nothing about the receiver and isn't kept.
        let mut buffered_setup_refused = false;
        let (ports, buffered) = if want_buffered {
            match conn.setup_stream_buffered(&audio_key, control_port, 4, BUFFERED_SPF as u64, 0x400000, DEFAULT_LATENCY_SAMPLES) {
                Ok(p) => {
                    info!("AirPlay 2: buffered stream accepted (type 103/AAC-LC, TCP data port {})", p.data);
                    (p, true)
                }
                Err(e) => {
                    buffered_setup_refused = e.downcast_ref::<StreamSetupRefused>().is_some_and(|f| rejects_buffered_mode(f.status));
                    if buffered_setup_refused {
                        warn!("AirPlay 2: buffered SETUP refused ({e:#}); falling back to realtime");
                    } else {
                        warn!("AirPlay 2: buffered SETUP failed ({e:#}); falling back to realtime");
                    }
                    let p = conn
                        .setup_stream(&audio_key, control_port, declared_lead, payload)
                        .context("AP2 SETUP(stream, realtime fallback)")?;
                    (p, false)
                }
            }
        } else {
            let p = conn
                .setup_stream(&audio_key, control_port, declared_lead, payload)
                .context("AP2 SETUP(stream)")?;
            (p, false)
        };
        debug!("AirPlay 2: receiver data port {}, control port {}", ports.data, ports.control);

        // Open the buffered data connection straight after the stream SETUP
        // — before starting the media workers. Receivers hold connection state per
        // phase (the event channel must exist before RECORD, the anchor
        // only works at first audio), and real senders connect the data
        // socket early too.
        let mut data_stream: Option<TcpStream> = None;
        let mut early_data: Option<TcpStream> = None;
        if buffered {
            let data_addr = SocketAddr::new(cfg.renderer.ip, ports.data);
            let stream = TcpStream::connect_timeout(&data_addr, Duration::from_secs(3))
                .with_context(|| format!("connecting AP2 buffered data TCP to {}", data_addr))?;
            stream.set_nodelay(true).ok();
            // Without a write timeout, a receiver that stops consuming
            // fills the socket buffer and write_all blocks forever —
            // which wedges stop() on the sender join and leaves the
            // whole app stuck "Connecting…" with TEARDOWN never sent.
            stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
            data_stream = stream.try_clone().ok();
            early_data = Some(stream);
        }

        if use_ptp {
            // Hand the receiver the PTP peer address list. OwnTone's order:
            // receiver's address first, then the sender's.
            let addresses = [cfg.renderer.ip, cfg.local_ip];
            let result = if homepod || cfg.renderer.is_apple_tv() {
                let ptp = bring_up.ptp.as_ref().expect("PTP session");
                let ours = crate::airplay::ap2_rtsp::timing_peer(cfg.local_ip, &ptp.clock_uuid, ptp.timeline.clock_id);
                conn.set_apple_peers(&addresses, timing_setup.peer.as_slice(), ours)
            } else { conn.set_peers(&addresses) };
            if let Err(e) = result {
                warn!("AirPlay 2 SETPEERS failed (PTP may not lock): {}", e);
            }
        }

        if !RECORD_BEFORE_STREAM_SETUP {
            conn.record().context("AP2 RECORD")?;
        }

        let volume = Arc::new(Mutex::new(VolumeTracker::default()));
        let samples = crate::volume_sync::ReceiverAudio::new(cfg.volume_limit, true);
        samples.mute(cfg.initially_muted);
        if let Some(level) = start_volume.reported { samples.reported(level); }
        let mut start_volume_known = start_volume.reported.is_some() || start_volume.write.is_some();
        if let Some(pct) = start_volume.reported {
            volume.lock().unwrap().on_read(Some(pct));
        }
        if let Some(vol) = start_volume.write {
            let seq = volume.lock().unwrap().on_write(vol, Instant::now());
            if let Err(e) = write_start_volume(vol, |db| conn.set_volume(db)) {
                start_volume_known = false;
                warn!("AirPlay 2 initial volume failed: {}", e);
                volume.lock().unwrap().on_write_failed(seq);
            }
            samples.write_result(vol, start_volume_known);
        }

        if cfg.initially_muted && write_start_mute(|db| conn.set_volume(db)) {
            samples.mute_accepted();
        }

        // From here the RTSP connection is shared: the buffered sender
        // anchors on it at first audio, the feedback keepalive posts to it,
        // and volume changes arrive from arbitrary threads.
        drop(conn);

        // Background threads.
        let initial_seq = random_initial_seq();
        let initial_rtptime = random_initial_rtptime();
        let ssrc = if use_ptp { PTP_MEDIA_SSRC.unwrap_or_else(random_ssrc) } else { random_ssrc() };
        let current_rtptime = Arc::new(AtomicU32::new(initial_rtptime));

        // The control socket carries outbound sync packets and inbound
        // resend requests — clone it so both threads can use it.
        let control_for_resend = control_socket
            .try_clone()
            .context("clone AP2 control socket")?;

        let mut buffered_flush = None;
        let anchor = AnchorWatch::default();
        let need = ports.report.arrival_to_render_ms;
        let render_ms = need.unwrap_or(model_need);
        let render_floor_ms = render_ms + crate::delay::HOMEPOD_NEED_MARGIN_MS;
        let (lead, sync_depth) = crate::delay::general_lead(latency_samples, 0,
            ports.report.latency_min.unwrap_or(0).max(crate::airplay::timing::latency_ms_to_samples(render_floor_ms)),
            offset, cfg.legacy_sync_depth);
        let lead_ms = crate::delay::frames_to_ms(lead.into()) as u32;
        if buffered {
            // Buffered: audio goes over the (already-connected) TCP data
            // connection; playback is anchored by SETRATEANCHORTIME. No
            // sync packets, no resend (TCP is reliable), no NTP timing
            // responder.
            let stream = early_data.take().expect("buffered implies early data connection");
            let last_seq = Arc::new(AtomicU32::new(initial_seq as u32));
            buffered_flush = Some((last_seq.clone(), current_rtptime.clone()));
            // The anchor (SETRATEANCHORTIME) is sent by the sender thread
            // itself, right before the first real audio packet — anchoring
            // earlier maps an rtpTime to a wall instant that has passed by
            // the time audio exists, and the receiver drops everything as
            // late. Field-tested: this receiver accepts anchors only on
            // ITS OWN timeline, which the PTP layer follows via the
            // receiver's Sync/Follow_Up stream.
            //
            // Nothing after this point can fail the bring-up, and the sender's
            // encoder can fail as soon as its thread starts: its faults count
            // for the repeat rule from here.
            faults.arm(Instant::now());
            bring_up.threads.sender = Some(spawn_ap2_buffered_sender(BufferedSenderConfig {
                stream,
                audio_key,
                initial_seq,
                initial_rtptime,
                samples: samples.clone(),
                samples_rx: cfg.samples_rx,
                stop_flag: stop_flag.clone(),
                receiver_name: cfg.renderer.friendly_name.clone(),
                current_rtptime: current_rtptime.clone(),
                last_seq,
                rtsp: rtsp.clone(),
                timeline: bring_up.ptp.as_ref().expect("buffered implies PTP").timeline.clone(),
                encoder: (env.buffered_encoder)(),
                anchor_retry: AnchorRetry::new(),
                anchor: anchor.clone(),
                homepod,
                faults: faults.clone(),
            })?);
            (env.after_sender_spawn)();
            info!("AirPlay 2: buffered AAC-LC stream armed — will anchor at first audio");
            drop(timing_socket);
            drop(control_socket);
            drop(control_for_resend);
        } else {
            // Anchor before audio: both sync spawners send their initial
            // (extension-bit) sync synchronously before returning, so
            // spawning them BEFORE the audio sender guarantees the
            // receiver has a timeline anchor before the first audio
            // packet arrives — same ordering rule as the RAOP path. That
            // first sync names the first packet's slot after the capture cushion.
            let traffic = cfg.loss_history.start(cfg.renderer.stable_id(), lead_ms);
            resend_stats.push(traffic.stats.clone());
            let sync_addr = SocketAddr::new(cfg.renderer.ip, ports.control);
            let next = NextPacket::new(initial_rtptime, Instant::now() + crate::airplay::pacing::startup_cushion());
            if use_ptp {
                let ptp = bring_up.ptp.as_ref().expect("use_ptp started the PTP master");
                let sync = spawn_sync_sender_ptp(
                    control_socket,
                    sync_addr,
                    next.clone(),
                    sync_depth,
                    ptp.timeline.clone(),
                    AIRPLAY2_SYNC_ORDER,
                    stop_flag.clone(),
                    cfg.renderer.friendly_name.clone(),
                )
                .context("spawning AP2 PTP sync sender")?;
                bring_up.threads.sync = Some(sync);
                // The NTP timing responder is unused under PTP; release its socket.
                drop(timing_socket);
            } else {
                if let Some(socket) = timing_socket.take() {
                    let timing = spawn_timing_responder(
                        socket,
                        stop_flag.clone(),
                        cfg.renderer.friendly_name.clone(),
                        cfg.renderer.ip,
                        asked_for_time.clone(),
                    )
                    .context("spawning AP2 timing responder")?;
                    bring_up.threads.timing = Some(timing);
                }
                let sync = spawn_sync_sender(
                    control_socket,
                    sync_addr,
                    next.clone(),
                    sync_depth,
                    AIRPLAY2_SYNC_ORDER,
                    stop_flag.clone(),
                    cfg.renderer.friendly_name.clone(),
                )
                .context("spawning AP2 sync sender")?;
                bring_up.threads.sync = Some(sync);
            }

            // HomePods: resends from the media loop with per-slot budgets
            // and playout deadlines. The resend socket gets a 1 ms *read*
            // timeout rather than non-blocking mode, which would also apply
            // to the sync thread's sends on the shared socket. Other
            // receivers keep the resend thread. Every receiver's sender
            // rides out failed sends for a grace period (see
            // ap2_health::SEND_GRACE_ON_EVERY_SENDER).
            let recovery = if homepod {
                control_for_resend
                    .set_read_timeout(Some(Duration::from_millis(1)))
                    .context("AP2 control socket read timeout")?;
                RealtimeRecovery::Deadline {
                    control_socket: control_for_resend,
                    retransmit: Retransmitter::new(
                        cfg.renderer.ip,
                        traffic.stats.clone(),
                        cfg.renderer.friendly_name.clone(),
                    ),
                }
            } else {
                let resend = ResendBuffer::new(RESEND_BUFFER_PACKETS);
                let handle = spawn_resend_responder(
                    control_for_resend,
                    sync_addr,
                    resend.clone(),
                    traffic.stats.clone(),
                    stop_flag.clone(),
                    cfg.renderer.friendly_name.clone(),
                )
                .context("spawning AP2 resend responder")?;
                bring_up.threads.resend = Some(handle);
                RealtimeRecovery::Classic { resend }
            };
            bring_up.threads.sender = Some(spawn_ap2_sender(Ap2SenderConfig {
                audio_socket: audio_socket.try_clone().context("clone AP2 audio socket")?,
                receiver_addr: SocketAddr::new(cfg.renderer.ip, ports.data),
                audio_key,
                initial_seq,
                initial_rtptime,
                ssrc,
                samples: samples.clone(),
                samples_rx: cfg.samples_rx,
                stop_flag: stop_flag.clone(),
                receiver_name: cfg.renderer.friendly_name.clone(),
                next,
                latency: Duration::from_millis(lead_ms.into()),
                traffic,
                render_time: Duration::from_millis(render_ms.into()),
                payload,
                recovery,
                faults: faults.clone(),
            })?);
        }

        info!(
            "AirPlay 2: session up — {} → {}:{} ({} audio), control :{}",
            cfg.renderer.friendly_name,
            cfg.renderer.ip,
            ports.data,
            if buffered { "buffered/TCP".to_string() } else { format!("realtime/UDP, {}", payload.label()) },
            control_port,
        );

        // /feedback keepalive — iOS senders POST this every ~2 s; some
        // receivers eventually drop (or never fully start) sessions
        // without it. Shares the RTSP connection via the session mutex.
        bring_up.threads.feedback = spawn_feedback_keepalive(
            rtsp.clone(),
            stop_flag.clone(),
            faults.clone(),
            homepod,
            cfg.renderer.friendly_name.clone(),
        );
        // Volume read-back is limited to HomePods.
        if homepod {
            bring_up.threads.volume =
                spawn_volume_reader(rtsp.clone(), Some(samples.clone()), volume.clone(), stop_flag.clone(), cfg.renderer.friendly_name.clone());
        }

        let (threads, ptp_session) = bring_up.finish();
        // The general path times its audio on the receiver's clock once it
        // has it: the realtime syncs and the buffered anchor both name it
        // (for a HomePod that doesn't count as working, see
        // FOLLOWED_HOMEPOD_CLOCK_COMES_UP).
        let way = if buffered { AirPlayWay::AIRPLAY2_BUFFERED } else { AirPlayWay::AIRPLAY2_REALTIME };
        let mut evidence = match &ptp_session {
            Some(ptp) => EvidenceProbe::general_path(way, ptp.timeline.clone(), homepod),
            None => EvidenceProbe::ntp(way, asked_for_time.clone()),
        };
        if buffered_setup_refused {
            evidence = evidence.buffered_setup_refused();
        }
        if buffered {
            evidence = evidence.watching_anchor(anchor);
        }
        Ok(Self {
            renderer: cfg.renderer,
            rtsp,
            samples,
            start_volume_known,
            volume_pct: Arc::new(AtomicU32::new(start_volume.level)),
            stop_flag,
            dead,
            faults,
            volume,
            resend_stats,
            asked_for_time,
            evidence,
            threads,
            ptp_session,
            buffered_flush,
            data_stream,
            _audio_socket: Some(audio_socket),
            followers: Vec::new(),
            lead_ms,
            render_floor_ms: (!buffered).then_some(render_floor_ms),
            receiver_min_samples: ports.report.latency_min.filter(|_| !buffered),
            receiver_need_ms: need.filter(|_| !buffered),
            pair_need_with_defaults_ms: None,
        })
    }

    /// The realtime HomePod profile, for a single HomePod or every member
    /// of a stereo pair (one session per member, leader first):
    ///
    /// 1. per member: connect, `GET /info`, pair;
    /// 2. one served or followed PTP domain shared by all members;
    /// 3. per member: SETUP(session) with the multi-select keys, then the
    ///    encrypted event channel and an empty RECORD;
    /// 4. when following, activate the subscriber, send a pair its member list and wait for lock;
    /// 5. per member: SETUP(stream) type 96, compressed ALAC, with an
    ///    independent connection ID. A reported `latencyMin` becomes that
    ///    member's effective latency. A serving clock sends SETPEERSX after this SETUP;
    /// 6. apply the initial volume if needed;
    /// 7. one realtime scheduler for all members, `/feedback` and the event
    ///    channel per member, volume read-back from the leader.
    ///
    /// Any member's fault ends the whole session. A failure partway tears
    /// down what was set up (TEARDOWN on drop, threads stopped).
    fn start_homepod_realtime(
        mut cfg: AirPlay2SessionConfig,
        lock_budget: Duration,
        pair: fn(&mut Ap2Rtsp, Option<&StoredPairing>, &str) -> std::result::Result<[u8; 32], Ap2StartError>,
        start_clock: impl Fn(&[IpAddr], IpAddr, String, ClockMode) -> Result<PtpMaster>,
    ) -> std::result::Result<Self, Ap2StartError> {
        let forced = FORCE_HOMEPOD_CLOCK_MODE.or_else(|| {
            (cfg.renderer.pair.is_some() && !crate::airplay::ap2_ptp::FOLLOW_SHARED_PAIR_CLOCK).then_some(ClockMode::Serve)
        });
        let first = forced.or(cfg.preferred_clock).unwrap_or(FIRST_HOMEPOD_CLOCK);
        let fallback = (first == ClockMode::Follow && forced.is_none()).then_some(ClockMode::Serve);
        for mode in [Some(first), fallback].into_iter().flatten() {
            let automatic = forced.is_none() && mode == first;
            let attempt = Self::try_homepod_clock(&cfg, lock_budget, pair, &start_clock, mode, automatic);
            let attempt = match attempt {
                Err(Ap2StartError::Other(e)) if e.is::<RepinLead>() => {
                    cfg.homepod_latency_ms = e.downcast_ref::<RepinLead>().unwrap().0;
                    Self::try_homepod_clock(&cfg, lock_budget, pair, &start_clock, mode, automatic)
                }
                other => other,
            };
            if let Some(session) = attempt? {
                return Ok(session);
            }
            if mode == ClockMode::Follow {
                if let Some(observe) = &cfg.clock_observer { observe(ClockEvent::FollowTimeout); }
            }
        }
        Err(anyhow::anyhow!("AP2 PTP clock unavailable (UDP 319/320)").into())
    }

    /// None permits another clock attempt. A protocol or pairing failure
    /// takes the ordinary error path. BringUp releases both RTSP and PTP
    /// before a new attempt can send anything to these members.
    fn try_homepod_clock(
        cfg: &AirPlay2SessionConfig,
        lock_budget: Duration,
        pair: fn(&mut Ap2Rtsp, Option<&StoredPairing>, &str) -> std::result::Result<[u8; 32], Ap2StartError>,
        start_clock: &impl Fn(&[IpAddr], IpAddr, String, ClockMode) -> Result<PtpMaster>,
        mode: ClockMode,
        automatic: bool,
    ) -> std::result::Result<Option<Self>, Ap2StartError> {
        let label = cfg.renderer.friendly_name.clone();
        let members: Vec<AirPlayRenderer> = match &cfg.renderer.pair {
            Some(p) if !p.is_complete() => {
                return Err(anyhow::anyhow!(
                    "{}: waiting for every member of the stereo pair ({} of {} present)",
                    label,
                    p.members.len(),
                    p.expected
                )
                .into())
            }
            Some(p) => p.members.clone(),
            None => vec![cfg.renderer.clone()],
        };
        if let Some(member) = members.iter().find(|m| !m.codecs.is_empty() && !m.codecs.contains(&0) && !m.codecs.contains(&1)) {
            return Err(anyhow::anyhow!("{}: receiver offers neither PCM nor ALAC (cn={:?})", label, member.codecs).into());
        }
        let codec = RealtimeCodec::for_receivers(members.iter().map(|m| m.codecs.as_slice()));
        let model_floor = crate::delay::homepod_floor_ms(members.iter().all(AirPlayRenderer::is_homepod_mini), cfg.prior_need_ms);
        let latency_samples = crate::airplay::timing::latency_ms_to_samples(cfg.homepod_latency_ms.max(model_floor));
        info!(
            "AirPlay 2: starting HomePod realtime session to {} ({} member(s), {} ms, {}, software {:?})",
            label,
            members.len(),
            cfg.homepod_latency_ms,
            codec.label(),
            cfg.renderer.firmware.as_deref().unwrap_or("?")
        );

        let stop_flag = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(dead.clone(), label.clone())
            .with_key(cfg.renderer.stable_id())
            .with_control(SocketAddr::new(cfg.renderer.ip, cfg.renderer.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT)));
        let mut bring_up = BringUp::new(&stop_flag, &faults);
        let mut resend_stats = Vec::new();

        struct Pending {
            renderer: AirPlayRenderer,
            rtsp: Arc<Mutex<Ap2Rtsp>>,
            audio_key: [u8; 32],
            event_ciphers: Option<(ChannelCipher, ChannelCipher)>,
            audio_socket: Option<UdpSocket>,
            control_socket: Option<UdpSocket>,
        }

        let member_ips: Vec<IpAddr> = members.iter().map(|r| r.ip).collect();
        let bind_clock = || start_clock(&member_ips, cfg.local_ip, label.clone(), mode).context("starting AP2 PTP clock");
        // Reserve the follower sockets before connecting. No subscriptions
        // or clock observations belong to this attempt until RECORD.
        let follower = (mode == ClockMode::Follow).then(bind_clock).transpose()?;

        // 1. Connect + pair, leader first.
        let mut pending: Vec<Pending> = Vec::with_capacity(members.len());
        let mut pair_device_id = None;
        for r in &members {
            let audio_socket = bind_udp(cfg.local_ip).context("bind AP2 audio UDP")?;
            let control_socket = bind_udp(cfg.local_ip).context("bind AP2 control UDP")?;
            let port = r.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT);
            let mut rtsp = Ap2Rtsp::connect(r.ip, port, cfg.local_ip, Duration::from_secs(3))
                .with_context(|| format!("AirPlay 2 RTSP connect to {}", r.friendly_name))?;
            if cfg.renderer.pair.is_some() {
                rtsp.use_pair_device_id(&mut pair_device_id);
            }
            rtsp.set_strict(true);
            if let Err(e) = rtsp.get_info() {
                warn!("AirPlay 2 GET /info to {} failed (continuing): {:#}", r.friendly_name, e);
            }
            // Stored PIN credentials are keyed by the selected entry, so
            // they only apply to a single receiver.
            let audio_key = if members.len() == 1 {
                pair(&mut rtsp, cfg.stored_pairing.as_ref(), &r.friendly_name)?
            } else {
                // A PIN ceremony pairs one receiver under the selected
                // entry's id, so it can't serve a pair: report it plainly
                // instead of prompting for a PIN that would never be used.
                match pair(&mut rtsp, None, &r.friendly_name) {
                    Ok(k) => k,
                    Err(Ap2StartError::NeedsPin) => {
                        return Err(anyhow::anyhow!(
                            "{}: this stereo-pair member requires PIN pairing, which pairs don't support",
                            r.friendly_name
                        )
                        .into())
                    }
                    Err(e) => return Err(e),
                }
            };
            info!("AirPlay 2: paired with {}", r.friendly_name);
            let event_ciphers = rtsp.take_event_ciphers();
            let rtsp = Arc::new(Mutex::new(rtsp));
            bring_up.hold(&rtsp);
            pending.push(Pending {
                renderer: r.clone(),
                rtsp,
                audio_key,
                event_ciphers,
                audio_socket: Some(audio_socket),
                control_socket: Some(control_socket),
            });
        }

        let start_volume = StartingVolume::read(cfg.initial_volume, cfg.adopt_volume_up_to, || {
            pending[0].rtsp.lock().unwrap().starting_volume_db()
        });

        // 2. One clock domain for the group.
        let ptp = bring_up.ptp.insert(match follower {
            Some(clock) => clock,
            None => bind_clock()?,
        });
        let (ptp_clock_id, ptp_clock_uuid) = (ptp.timeline.clock_id, ptp.clock_uuid.clone());
        let mut timing_peers = Vec::new();

        // 3. Session SETUP + event channel.
        for p in &mut pending {
            let group = cfg.renderer.pair.as_ref().map(|pair| pair.tsid.as_str());
            let ts = p
                .rtsp
                .lock()
                .unwrap()
                .setup_timing_ptp_homepod(ptp_clock_id, &ptp_clock_uuid, crate::PRODUCT_NAME, group)
                .with_context(|| format!("AP2 SETUP(session) to {}", p.renderer.friendly_name))?;
            timing_peers.extend(ts.peer);
            if ts.event_port == 0 {
                return Err(anyhow::anyhow!("{}: SETUP response has no eventPort", p.renderer.friendly_name).into());
            }
            if let Some(h) = spawn_event_channel(
                p.renderer.ip,
                ts.event_port,
                p.event_ciphers.take(),
                stop_flag.clone(),
                faults.clone(),
                true,
                p.renderer.friendly_name.clone(),
            ) {
                bring_up.threads.extra.push(h);
            }
        }

        if RECORD_BEFORE_STREAM_SETUP {
            for p in &pending {
                p.rtsp.lock().unwrap().record()
                    .with_context(|| format!("AP2 RECORD to {}", p.renderer.friendly_name))?;
            }
        }

        // A pair subscribes to the shared clock with its member list.
        let mut peers = Vec::new();
        for ip in member_ips.iter().chain([&cfg.local_ip]) {
            if !peers.contains(ip) { peers.push(*ip); }
        }
        ptp.activate();
        if mode == ClockMode::Follow {
            if FOLLOW_PAIR_SETPEERS && members.len() > 1 {
                for p in &pending { p.rtsp.lock().unwrap().set_peers(&peers)?; }
            }
            let end = Instant::now() + lock_budget;
            loop {
                if crate::engine::cancel::cancelled() { return Err(anyhow::anyhow!(crate::app::SUPERSEDED).into()); }
                if let Some(f) = faults.get() { return Err(anyhow::anyhow!(f.message).into()); }
                let now = Instant::now();
                match clock_setup(&ptp.timeline, now, end) {
                    ClockSetup::Proceed => break,
                    ClockSetup::RetryOtherMode => return Ok(None),
                    ClockSetup::Wait => std::thread::sleep((end - now).min(Duration::from_millis(10))),
                }
            }
            if let Some(observe) = &cfg.clock_observer { observe(ClockEvent::Learned(mode)); }
        }
        // 5. Stream SETUP: shared initial timestamp, independent connection IDs and sequences.
        let initial_rtptime = random_initial_rtptime();
        let mut links: Vec<MemberLink> = Vec::with_capacity(pending.len());
        // What the members said of their latency: the largest `latencyMin`
        // one reported above the latency it was asked for, and the most one
        // needs between a packet's arrival and its playing.
        let (mut receiver_min_samples, mut receiver_need_ms) = (None::<u32>, None::<u32>);
        let mut floor_ms = 0;
        for p in &mut pending {
            let control_socket = p.control_socket.take().expect("bound above");
            let audio_socket = p.audio_socket.take().expect("bound above");
            let control_port = control_socket.local_addr().context("AP2 control socket addr")?.port();
            let connection_id = random_ssrc();
            let ssrc = PTP_MEDIA_SSRC.unwrap_or(connection_id);
            let first_seq = random_initial_seq();
            let (ports, report) = p
                .rtsp
                .lock()
                .unwrap()
                .setup_stream_pinned(&p.audio_key, control_port, codec, latency_samples, connection_id)
                .with_context(|| format!("AP2 SETUP(stream) to {}", p.renderer.friendly_name))?;
            // A group-wide cached maximum cannot lower an unreported member's
            // model estimate. A fresh report from this member takes precedence.
            let model_need = crate::delay::model_render_ms(&p.renderer);
            let known_need = report.arrival_to_render_ms.or_else(|| cfg.prior_need_ms.map(|prior| {
                if members.len() > 1 { prior.max(model_need) } else { prior }
            }));
            floor_ms = floor_ms.max(crate::delay::homepod_floor_ms(p.renderer.is_homepod_mini(), known_need));
            if let Some(need) = report.arrival_to_render_ms {
                info!("AirPlay 2 {}: receiver needs {} ms from arrival to playing (reported)", p.renderer.friendly_name, need);
                receiver_need_ms = receiver_need_ms.max(Some(need));
            }
            if let Some(v) = report.latency_min.filter(|v| *v > latency_samples) {
                receiver_min_samples = receiver_min_samples.max(Some(v));
            }
            let effective = match report.latency_min {
                Some(v) => {
                    info!("AirPlay 2 {}: receiver latency {} samples (reported)", p.renderer.friendly_name, v);
                    v.max(latency_samples)
                }
                None => {
                    info!(
                        "AirPlay 2 {}: receiver latency {} samples (estimated — not reported)",
                        p.renderer.friendly_name, latency_samples
                    );
                    latency_samples
                }
            };
            control_socket
                .set_nonblocking(true)
                .context("AP2 control socket non-blocking")?;
            let traffic = cfg.loss_history.start(p.renderer.stable_id(), crate::delay::frames_to_ms(effective.into()) as u32);
            resend_stats.push(traffic.stats.clone());
            links.push(MemberLink {
                rtsp: Some(p.rtsp.clone()),
                name: p.renderer.friendly_name.clone(),
                audio_socket,
                data_addr: SocketAddr::new(p.renderer.ip, ports.data),
                control_socket,
                control_addr: SocketAddr::new(p.renderer.ip, ports.control),
                sealer: AudioSealer::new(&p.audio_key, first_seq),
                seq: first_seq,
                ssrc,
                latency_samples: effective,
                retransmit: Retransmitter::new(p.renderer.ip, traffic.stats.clone(), p.renderer.friendly_name.clone()),
                traffic,
                render_time: Duration::from_millis(known_need.unwrap_or(model_need).into()),
                health: SendHealth::new(Instant::now()),
                packets: 0,
            });
        }

        ptp.timeline.stream_setup(Instant::now());
        if mode == ClockMode::Serve {
            let ours = crate::airplay::ap2_rtsp::timing_peer(cfg.local_ip, &ptp_clock_uuid, ptp_clock_id);
            for p in &pending {
                if let Err(e) = p.rtsp.lock().unwrap().set_apple_peers(&peers, &timing_peers, ours.clone()) {
                    warn!("AirPlay 2 SETPEERS to {} failed: {:#}", p.renderer.friendly_name, e);
                }
            }
        }
        let pair_need_with_defaults_ms = receiver_need_ms.filter(|_| members.len() > 1)
            .map(|reported| reported.max(floor_ms.saturating_sub(crate::delay::HOMEPOD_NEED_MARGIN_MS)));
        if crate::airplay::timing::latency_ms_to_samples(floor_ms) > latency_samples {
            return Err(anyhow::Error::new(RepinLead(floor_ms)).into());
        }

        if !RECORD_BEFORE_STREAM_SETUP || FLUSH_HOMEPOD_AT_START {
            for (p, link) in pending.iter().zip(&links) {
                let mut conn = p.rtsp.lock().unwrap();
                if !RECORD_BEFORE_STREAM_SETUP {
                    conn.request_at_first_packet("RECORD", link.seq, initial_rtptime)
                        .with_context(|| format!("AP2 RECORD to {}", p.renderer.friendly_name))?;
                }
                if FLUSH_HOMEPOD_AT_START {
                    conn.request_at_first_packet("FLUSH", link.seq, initial_rtptime)
                        .with_context(|| format!("AP2 FLUSH to {}", p.renderer.friendly_name))?;
                }
            }
        }

        // Initial volume to every member, leader first.
        let volume = Arc::new(Mutex::new(VolumeTracker::default()));
        let samples = crate::volume_sync::ReceiverAudio::new(cfg.volume_limit, true);
        samples.mute(cfg.initially_muted);
        let volume_members = if PAIR_VOLUME_LEADER_ONLY { &pending[..1] } else { &pending };
        let shared_volume = volume_members.len() == 1;
        if let Some(level) = start_volume.reported.filter(|_| shared_volume) { samples.reported(level); }
        let mut start_volume_known = start_volume.reported.is_some() || start_volume.write.is_some();
        if let Some(pct) = start_volume.reported {
            volume.lock().unwrap().on_read(Some(pct));
        }
        if let Some(vol) = start_volume.write {
            let seq = volume.lock().unwrap().on_write(vol, Instant::now());
            for p in volume_members {
                let mut conn = p.rtsp.lock().unwrap();
                if let Err(e) = write_start_volume(vol, |db| conn.set_volume(db)) {
                    start_volume_known = false;
                    warn!("AirPlay 2 initial volume to {} failed: {}", p.renderer.friendly_name, e);
                    volume.lock().unwrap().on_write_failed(seq);
                }
            }
            samples.write_result(vol, start_volume_known);
        }

        if cfg.initially_muted {
            let mut accepted = true;
            for member in volume_members {
                accepted &= write_start_mute(|db| member.rtsp.lock().unwrap().set_volume(db));
            }
            if accepted { samples.mute_accepted(); }
        }

        // 7. Media, keepalives, read-back.
        let mut group = RealtimeGroup::on_timeline(links, initial_rtptime, ptp.timeline.clone());
        group.switch_on_own_clock = automatic;
        group.clock_observer = cfg.clock_observer.clone();
        bring_up.threads.sender = Some(crate::airplay::ap2_realtime::spawn(RealtimeRun {
            group,
            codec,
            samples: samples.clone(),
            samples_rx: cfg.samples_rx.clone(),
            stop_flag: stop_flag.clone(),
            faults: faults.clone(),
            name: label.clone(),
        })
        .context("spawning AP2 realtime sender")?);

        let mut conns = pending
            .into_iter()
            .map(|p| (p.renderer.friendly_name, p.rtsp));
        let (leader_name, rtsp) = conns.next().expect("at least one member");
        let followers: Vec<(String, Arc<Mutex<Ap2Rtsp>>)> = conns.collect();
        bring_up.threads.feedback =
            spawn_feedback_keepalive(rtsp.clone(), stop_flag.clone(), faults.clone(), true, leader_name.clone());
        for (name, conn) in &followers {
            bring_up.threads.extra.extend(spawn_feedback_keepalive(
                conn.clone(),
                stop_flag.clone(),
                faults.clone(),
                true,
                name.clone(),
            ));
        }
        bring_up.threads.volume = spawn_volume_reader(rtsp.clone(), shared_volume.then(|| samples.clone()), volume.clone(), stop_flag.clone(), leader_name);

        info!("AirPlay 2: HomePod realtime session up — {}", label);
        let (threads, ptp_session) = bring_up.finish();
        let timeline = ptp_session.as_ref().expect("HomePod PTP clock").timeline.clone();
        let evidence = EvidenceProbe::homepod(timeline);
        Ok(Some(Self {
            renderer: cfg.renderer.clone(),
            rtsp,
            samples,
            start_volume_known,
            volume_pct: Arc::new(AtomicU32::new(start_volume.level)),
            stop_flag,
            dead,
            faults,
            volume,
            resend_stats,
            asked_for_time: Arc::new(AtomicU32::new(0)),
            evidence,
            threads,
            ptp_session,
            buffered_flush: None,
            data_stream: None,
            _audio_socket: None,
            followers: followers.into_iter().map(|(_, c)| c).collect(),
            lead_ms: crate::delay::frames_to_ms(receiver_min_samples.unwrap_or(latency_samples).into()) as u32,
            render_floor_ms: None,
            receiver_min_samples,
            receiver_need_ms,
            pair_need_with_defaults_ms,
        }))
    }

    /// True once a background thread flagged the session dead (dropped
    /// receiver). The engine looks at it for a dropout.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    /// Whether the receiver has reached this PC since the session
    /// started. A receiver that follows this PC's clock answers it, and
    /// plays nothing until it has; any other asks this PC for the time.
    pub fn reached(&self) -> crate::airplay::Reached {
        use crate::airplay::Reached;
        let (heard, silent) = match &self.ptp_session {
            Some(ptp) => (ptp.timeline.heard_from_receiver(), true),
            None => (self.asked_for_time.load(Ordering::Acquire) > 0, false),
        };
        if heard {
            Reached::Yes
        } else {
            Reached::No { silent }
        }
    }

    /// What the session shows of its receiver's clock and of the buffered
    /// stream, now and once it has ended (see `airplay::evidence`).
    pub fn evidence_probe(&self) -> EvidenceProbe {
        self.evidence.clone()
    }

    /// Active realtime HomePod clock, including readiness, offset and drift.
    pub fn clock_status(&self) -> Option<ClockStatus> {
        self.evidence.homepod_clock_status()
    }

    /// Whether the session runs the buffered stream, whose delay is its
    /// own (fixed) rather than the one asked for.
    pub fn is_buffered(&self) -> bool {
        self.buffered_flush.is_some()
    }

    /// The least delay the receiver said it needs, ms, where that is more
    /// than the session asked for: the largest `latencyMin` a HomePod
    /// reported in its stream SETUP reply above the pinned latency. `None`
    /// otherwise on that profile. The general realtime path returns the
    /// stated minimum directly. Buffered has no sync depth.
    pub fn receiver_min_ms(&self) -> Option<u32> {
        self.receiver_min_samples.map(|s| (s as u64 * 1000).div_ceil(crate::WIRE_SAMPLE_RATE as u64) as u32)
    }

    /// What the receiver said it needs between a packet's arrival and its
    /// playing (`arrivalToRenderLatencyMs` in its stream SETUP reply), ms,
    /// the most of a stereo pair's members. Buffered reports no realtime need.
    pub fn receiver_need_ms(&self) -> Option<u32> {
        self.receiver_need_ms
    }

    pub(crate) fn need_for_next_session(&self) -> Option<u32> {
        self.pair_need_with_defaults_ms.or(self.receiver_need_ms)
    }

    /// The fault that ended the session, if one was raised. A
    /// non-retryable fault means reconnecting won't help.
    pub fn fault(&self) -> Option<Ap2Fault> {
        self.faults.get()
    }

    /// `(resend requests, packets re-sent)` so far this session.
    pub fn resend_stats(&self) -> (u64, u64) {
        self.resend_stats.iter().map(|s| s.snapshot()).fold((0,0), |(a,b),(c,d)| (a+c,b+d))
    }

    pub fn loss_counts(&self) -> super::loss::LossCounts {
        self.resend_stats.iter().fold(Default::default(), |sum: super::loss::LossCounts, s| sum.plus(s.loss()))
    }

    pub fn general_render_floor_ms(&self) -> Option<u32> {
        self.render_floor_ms
    }

    /// The receiver's own volume as last read back, with its sync state.
    pub fn device_volume(&self) -> DeviceVolume {
        self.volume.lock().unwrap().state(Instant::now())
    }

    /// The level (0..=100) last set on the receiver, at first the one
    /// the session started it at.
    pub fn volume_pct(&self) -> u32 {
        self.volume_pct.load(Ordering::Relaxed)
    }

    pub fn set_volume_pct(&self, vol: u32) -> Result<()> {
        self.volume_control().set_volume_pct(vol)
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.volume_control().set_mute(muted)
    }

    /// A detachable handle for volume and mute: the send touches only the
    /// members' RTSP mutexes and the read-back tracker, so the caller can
    /// make it after releasing the session lock.
    pub fn volume_control(&self) -> VolumeHandle {
        VolumeHandle {
            rtsp: self.rtsp.clone(),
            followers: self.followers.clone(),
            samples: self.samples.clone(),
            volume_pct: self.volume_pct.clone(),
            volume: self.volume.clone(),
        }
    }

    pub fn stop(mut self) {
        info!("AirPlay 2: stopping session to {}", self.renderer.friendly_name);
        self.stop_flag.store(true, Ordering::Release);
        self.evidence.end();
        // Unblock a buffered sender wedged in a full-buffer TCP write —
        // without this the join below can hang forever on a receiver
        // that stopped consuming, freezing the whole switch-speaker flow.
        if let Some(s) = &self.data_stream {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        self.threads.join();
        for f in &self.followers {
            f.lock().unwrap().teardown();
        }
        if let Some(ptp) = self.ptp_session.take() {
            ptp.stop();
        }
        // Buffered sessions get a FLUSHBUFFERED before TEARDOWN
        // so the receiver drops its buffered tail instead of playing it out.
        if let Some((seq, ts)) = self.buffered_flush.take() {
            let mut guard = self.rtsp.lock().unwrap();
            if let Err(e) = guard.flush_buffered(seq.load(Ordering::Acquire), ts.load(Ordering::Acquire)) {
                debug!("AirPlay 2 FLUSHBUFFERED failed (continuing to TEARDOWN): {:#}", e);
            }
            guard.teardown();
            return;
        }
        self.rtsp.lock().unwrap().teardown();
    }
}

/// Which bring-up a session takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BringUpRoute {
    /// [`AirPlay2Session::start_homepod_realtime`].
    HomePodRealtime,
    /// The general path ([`AirPlay2Session::start_paired`] after pairing).
    General,
}

/// The HomePod realtime profile for a stereo pair and for a HomePod with
/// PTP on its default setting; also for a HomePod set to the buffered
/// stream when Windows' AAC encoder can't be made (`aac_encoder`), since
/// that profile is what HomePods get by default. The general path
/// otherwise.
fn bring_up_route(cfg: &AirPlay2SessionConfig, aac_encoder: fn() -> Result<()>) -> BringUpRoute {
    let r = &cfg.renderer;
    if r.pair.is_some() || (cfg.homepod_realtime && r.is_homepod() && r.expects_ptp()) {
        return BringUpRoute::HomePodRealtime;
    }
    if r.is_homepod() && wants_buffered(cfg) {
        if let Err(e) = aac_encoder() {
            info!(
                "AirPlay 2: the buffered stream needs Windows' AAC encoder, which is not available \
                 ({e:#}); using the HomePod realtime profile for {} instead",
                r.friendly_name
            );
            return BringUpRoute::HomePodRealtime;
        }
    }
    BringUpRoute::General
}

/// The general path would offer the buffered stream: the receiver takes it
/// (bit 40, see [`AirPlayRenderer::offers_buffered_stream`]) on PTP, the
/// person chose neither realtime nor a latency below what buffered holds,
/// and the receiver hasn't refused it before.
fn wants_buffered(cfg: &AirPlay2SessionConfig) -> bool {
    cfg.renderer.expects_ptp()
        && cfg.renderer.offers_buffered_stream()
        && !cfg.prefer_realtime
        && !cfg.buffered_refused_before
        && cfg.latency_ms >= LOW_LATENCY_REALTIME_MS
}

/// What a general-path bring-up takes from the machine: the PTP ports and
/// whether Windows' AAC encoder can be made here. Tests replace both.
struct BringUpEnv {
    ptp_ports: PtpPorts,
    aac_encoder: fn() -> Result<()>,
    /// What makes the buffered sender's encoder, on its thread.
    buffered_encoder: fn() -> EncoderFactory,
    /// Runs right after the buffered sender is spawned (nothing in the app;
    /// tests stand in for a bring-up that is slow to finish).
    after_sender_spawn: fn(),
}

impl BringUpEnv {
    fn real() -> Self {
        Self {
            ptp_ports: PTP_PORTS,
            aac_encoder: aac_encoder_available,
            buffered_encoder: aac_encoder,
            after_sender_spawn: || {},
        }
    }
}

/// Can the buffered stream's encoder be made on this PC? A throwaway
/// encoder on this thread; the sender builds its own on its thread.
fn aac_encoder_available() -> Result<()> {
    #[cfg(windows)]
    return crate::airplay::aac_mf::AacEncoder::new().map(drop);
    #[cfg(not(windows))]
    return Err(anyhow::anyhow!("AAC is only available on Windows"));
}

/// The UDP sockets a general-path session binds before it connects, and
/// their ports.
struct Ap2Sockets {
    audio: UdpSocket,
    control: UdpSocket,
    timing: UdpSocket,
    control_port: u16,
    timing_port: u16,
}

impl Drop for AirPlay2Session {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.evidence.end();
    }
}

/// The threads of one session.
#[derive(Default)]
struct SessionThreads {
    sender: Option<JoinHandle<()>>,
    timing: Option<JoinHandle<()>>,
    sync: Option<JoinHandle<()>>,
    resend: Option<JoinHandle<()>>,
    event: Option<JoinHandle<()>>,
    feedback: Option<JoinHandle<()>>,
    volume: Option<JoinHandle<()>>,
    /// Per-member threads of a stereo pair beyond those above.
    extra: Vec<JoinHandle<()>>,
}

impl SessionThreads {
    /// Wait for every thread to end; the caller has set the stop flag.
    fn join(&mut self) {
        let fixed = [
            self.sender.take(),
            self.timing.take(),
            self.sync.take(),
            self.resend.take(),
            self.event.take(),
            self.feedback.take(),
            self.volume.take(),
        ];
        for h in fixed.into_iter().flatten().chain(self.extra.drain(..)) {
            let _ = h.join();
        }
    }
}

/// A bring-up in progress: the threads it has started, its PTP
/// registration and its control connections. If a step fails (this is
/// dropped before [`BringUp::finish`]), it ends them in this order: stop
/// flag set and every thread joined, so the threads have closed their
/// connections (the event channel among them) and none can take the
/// receiver's reaction to the teardown for a dropped session; then the PTP
/// registration leaves; then the control connections are let go, and the
/// last reference to each sends TEARDOWN (once paired). Declaration order
/// in the bring-up code doesn't matter: the bring-up holds a reference to
/// every connection until its own drop.
struct BringUp {
    stop_flag: Arc<AtomicBool>,
    faults: FaultSlot,
    threads: SessionThreads,
    ptp: Option<PtpMaster>,
    conns: Vec<Arc<Mutex<Ap2Rtsp>>>,
    finished: bool,
}

impl BringUp {
    fn new(stop_flag: &Arc<AtomicBool>, faults: &FaultSlot) -> Self {
        Self {
            stop_flag: stop_flag.clone(),
            faults: faults.clone(),
            threads: SessionThreads::default(),
            ptp: None,
            conns: Vec::new(),
            finished: false,
        }
    }

    /// Keep `conn` until the bring-up has ended its threads.
    fn hold(&mut self, conn: &Arc<Mutex<Ap2Rtsp>>) {
        self.conns.push(conn.clone());
    }

    /// The bring-up succeeded: the threads and the PTP registration now
    /// belong to the session, and its faults count for the repeat rule.
    fn finish(mut self) -> (SessionThreads, Option<PtpMaster>) {
        self.finished = true;
        self.faults.arm(Instant::now());
        (std::mem::take(&mut self.threads), self.ptp.take())
    }
}

impl Drop for BringUp {
    fn drop(&mut self) {
        if !self.finished {
            self.stop_flag.store(true, Ordering::Release);
            self.threads.join();
            drop(self.ptp.take());
        }
        self.conns.clear();
    }
}

/// Pair one receiver on its RTSP connection: `pair-verify` with its stored
/// pairing when there is one, transient pairing otherwise. Returns the
/// 32-byte audio key.
fn pair_member(
    rtsp: &mut Ap2Rtsp,
    stored: Option<&StoredPairing>,
    name: &str,
) -> std::result::Result<[u8; 32], Ap2StartError> {
    // A PIN-paired receiver (Apple TV with access control) gets
    // pair-verify from the stored keys and nothing else: falling back to
    // transient pairing would let anyone who can fake a refusal get an
    // unauthenticated session. Every failure leaves the stored pairing as
    // it is. Everything else gets transient pairing; a 470 there means the
    // receiver needs the one-time PIN ceremony.
    let key = if let Some(stored) = stored {
        info!("AirPlay 2: verifying stored pairing with {}", name);
        match rtsp.pair_verify(stored) {
            Ok(key) => key,
            Err(PairVerifyError::NoAnswer(e)) => {
                return Err(Ap2StartError::Other(e.context("AirPlay 2 HomeKit pair-verify: no usable answer")));
            }
            Err(PairVerifyError::NotProven(e)) => {
                warn!(
                    "AirPlay 2: {} answered pair-verify without proving it is the paired device ({:#}); \
                     the stored pairing is kept",
                    name, e
                );
                return Err(Ap2StartError::PairingNotProven(e));
            }
            Err(PairVerifyError::Refused(e)) => {
                warn!(
                    "AirPlay 2: {} refused this PC's stored pairing ({:#}); it is kept until a new PIN \
                     pairing replaces it or the user forgets it",
                    name, e
                );
                return Err(Ap2StartError::PairingRefused(e));
            }
        }
    } else {
        match rtsp
            .pair_setup_transient()
            .context("AirPlay 2 HomeKit transient pairing")?
        {
            TransientOutcome::Paired(key) => key,
            TransientOutcome::NeedsPin => {
                info!(
                    "AirPlay 2: {} refused transient pairing (470) — needs one-time PIN \
                     verification",
                    name
                );
                return Err(Ap2StartError::NeedsPin);
            }
        }
    };
    Ok(key)
}

/// `/feedback` keepalive every [`FEEDBACK_INTERVAL`]; policy lives in
/// [`FeedbackMonitor`].
///
/// HomePods (`strict`): one request in flight at a time, polled without
/// holding the shared connection while the receiver is slow — only ever
/// taken with `try_lock` for a few ms, so a volume change (whose caller
/// may hold the app's session lock) never waits behind it. Other
/// receivers: a plain synchronous request per interval.
fn spawn_feedback_keepalive(
    rtsp: Arc<Mutex<Ap2Rtsp>>,
    stop_flag: Arc<AtomicBool>,
    faults: FaultSlot,
    strict: bool,
    receiver_name: String,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("stream-to-speaker-ap2-feedback:{}", receiver_name))
        .spawn(move || {
            let mut monitor = FeedbackMonitor::new(strict);
            if !strict {
                // Other receivers: one synchronous request every interval,
                // transport failures retain the existing retry limit.
                while crate::airplay::timing::sleep_unless_stopped(&stop_flag, FEEDBACK_INTERVAL) {
                    let result = rtsp.lock().unwrap().feedback_status();
                    let action = match result {
                        Ok(status) => monitor.on_status(status, Instant::now()),
                        Err(e) => monitor.on_error(format!("{e:#}")),
                    };
                    if monitor.failures == 1 && action == FeedbackAction::None {
                        warn!("AirPlay 2 /feedback failed (continuing)");
                    }
                    if action == FeedbackAction::Disable {
                        break;
                    }
                    if let FeedbackAction::Fault(f) = action {
                        if !stop_flag.load(Ordering::Acquire) {
                            faults.raise(f);
                        }
                        break;
                    }
                }
                debug!("AirPlay 2 feedback keepalive exiting ({} failures)", monitor.failures);
                return;
            }
            let mut cseq = 0u32;
            let mut next_due = Instant::now() + FEEDBACK_INTERVAL;
            while !stop_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                let now = Instant::now();
                if !monitor.outstanding() && now < next_due {
                    continue;
                }
                let Ok(mut guard) = rtsp.try_lock() else { continue };
                let polled = if monitor.outstanding() {
                    guard.poll_status(cseq, Duration::from_millis(20))
                } else {
                    next_due = now + FEEDBACK_INTERVAL;
                    match guard.send_feedback() {
                        Ok(c) => {
                            cseq = c;
                            monitor.on_sent(now);
                            // Most replies take a few ms; catch them now.
                            guard.poll_status(cseq, Duration::from_millis(50))
                        }
                        Err(e) => Err(e),
                    }
                };
                drop(guard);
                let action = match polled {
                    Ok(Some(status)) => monitor.on_status(status, Instant::now()),
                    Ok(None) => monitor.on_tick(Instant::now()),
                    Err(e) => monitor.on_error(format!("control connection: {e:#}")),
                };
                match action {
                    FeedbackAction::Disable => break,
                    FeedbackAction::None => {}
                    FeedbackAction::Delayed => log_notice(&receiver_name, "feedback delayed", false),
                    FeedbackAction::Recovered => log_notice(&receiver_name, "feedback", true),
                    FeedbackAction::Fault(f) => {
                        if !stop_flag.load(Ordering::Acquire) {
                            faults.raise(f);
                        }
                        break;
                    }
                }
            }
            debug!(
                "AirPlay 2 feedback keepalive exiting ({} failures, last rtt {:?})",
                monitor.failures, monitor.last_rtt
            );
        })
        .ok()
}

/// Read the receiver's volume back (`GET /info` → `initialVolume`) every
/// second. The request is sent and its reply polled in short `try_lock`
/// slices, so the connection is never held for long and a busy one just
/// skips a round. Stops for good if the receiver doesn't report a volume.
fn spawn_volume_reader(
    rtsp: Arc<Mutex<Ap2Rtsp>>,
    samples: Option<Arc<crate::volume_sync::ReceiverAudio>>,
    volume: Arc<Mutex<VolumeTracker>>,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("stream-to-speaker-ap2-volume:{}", receiver_name))
        .spawn(move || {
            let mut last_logged: Option<DeviceVolume> = None;
            while crate::airplay::timing::sleep_unless_stopped(&stop_flag, VOLUME_POLL_INTERVAL) {
                let Some(read) = read_volume_once(&rtsp, &stop_flag) else { continue };
                let mut tracker = volume.lock().unwrap();
                let keep_polling = match read {
                    Ok(InfoVolume::Db(db)) => {
                        let level = raop_db_to_volume_pct(db);
                        if let Some(samples) = &samples { samples.reported(level); }
                        tracker.on_read(Some(level));
                        true
                    }
                    Ok(InfoVolume::Missing | InfoVolume::Refused(_)) => {
                        tracker.on_read(None);
                        false
                    }
                    // Transport trouble is the keepalive's call; keep trying.
                    Err(e) => {
                        debug!("AirPlay 2 {}: volume read-back failed: {:#}", receiver_name, e);
                        tracker.on_read(None);
                        true
                    }
                };
                let state = tracker.state(Instant::now());
                drop(tracker);
                if last_logged != Some(state) {
                    debug!("AirPlay 2 {}: device volume {:?}", receiver_name, state);
                    last_logged = Some(state);
                }
                if !keep_polling {
                    info!(
                        "AirPlay 2 {}: receiver does not report its volume; read-back stopped",
                        receiver_name
                    );
                    break;
                }
            }
        })
        .ok()
}

/// One read-back round. `None` = skipped (connection busy, reply lost or
/// slower than [`VOLUME_POLL_TIMEOUT`], or stopping).
fn read_volume_once(rtsp: &Arc<Mutex<Ap2Rtsp>>, stop_flag: &AtomicBool) -> Option<Result<InfoVolume>> {
    let cseq = match rtsp.try_lock().ok()?.send_info() {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let deadline = Instant::now() + VOLUME_POLL_TIMEOUT;
    while Instant::now() < deadline && !stop_flag.load(Ordering::Acquire) {
        if let Ok(mut guard) = rtsp.try_lock() {
            match guard.poll_info_volume(cseq, Duration::from_millis(20)) {
                Ok(InfoPoll::Done(v)) => return Some(Ok(v)),
                Ok(InfoPoll::Lost) => return None,
                Ok(InfoPoll::Pending) => {}
                Err(e) => return Some(Err(e)),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

// ---------------------------------------------------------------------------
// Buffered audio sender (type 103 — length-prefixed sealed packets on TCP)
// ---------------------------------------------------------------------------

/// Samples per buffered packet: one AAC-LC frame (the SETUP's `spf`).
const BUFFERED_SPF: usize = 1024;

/// The SSRC Apple's senders put on buffered AAC-LC 44.1 kHz stereo
/// packets. Receivers read a buffered packet's SSRC as its payload's
/// format: shairport-sync plays no block whose SSRC it doesn't know.
const BUFFERED_AAC_SSRC: u32 = 0x1600_0000;

/// What makes the buffered stream's payloads, on the sender thread: the
/// AAC encoder must live on the thread that uses it (COM).
fn aac_encoder() -> EncoderFactory {
    #[cfg(windows)]
    return Box::new(|| Ok(Box::new(crate::airplay::aac_mf::AacEncoder::new()?) as Box<dyn BufferedEncoder>));
    #[cfg(not(windows))]
    return Box::new(|| Err(anyhow::anyhow!("AAC is only available on Windows")));
}

/// Turns one packet's worth of PCM ([`BUFFERED_SPF`] stereo frames,
/// interleaved) into zero or more payloads: the AAC MFT buffers a frame or
/// two before its first output.
trait BufferedEncoder {
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>>;
}

/// Makes the buffered sender's encoder; called once, on the sender thread.
type EncoderFactory = Box<dyn FnOnce() -> Result<Box<dyn BufferedEncoder>> + Send>;

#[cfg(windows)]
impl BufferedEncoder for crate::airplay::aac_mf::AacEncoder {
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>> {
        crate::airplay::aac_mf::AacEncoder::encode(self, pcm)
    }
}

struct BufferedSenderConfig {
    samples: Arc<crate::volume_sync::ReceiverAudio>,
    stream: TcpStream,
    audio_key: [u8; 32],
    initial_seq: u16,
    initial_rtptime: u32,
    samples_rx: Receiver<PcmFrame>,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
    current_rtptime: Arc<AtomicU32>,
    /// The next packet's 23-bit sequence number — FLUSHBUFFERED's
    /// `flushUntilSeq` at stop().
    last_seq: Arc<AtomicU32>,
    /// Shared RTSP connection — the sender anchors on it at first audio.
    rtsp: Arc<Mutex<Ap2Rtsp>>,
    /// Both PTP timelines (ours + the receiver's, once locked).
    timeline: PtpTimeline,
    /// Makes the AAC encoder, on the sender thread.
    encoder: EncoderFactory,
    /// How long a refused or unanswered anchor is retried.
    anchor_retry: AnchorRetry,
    /// Told whether an anchor was accepted, or the speaker itself refused
    /// every one within that time (the session's evidence reads it).
    anchor: AnchorWatch,
    /// The receiver is a HomePod (its settings differ from the others').
    homepod: bool,
    faults: FaultSlot,
}

/// Send SETRATEANCHORTIME for the buffered stream: "rtpTime plays at
/// (timeline now + lead)". Prefers the RECEIVER's timeline once the PTP
/// layer has locked onto its Sync/Follow_Up stream (field-tested: Sonos
/// refuses anchors on any other clock); falls back to our own timeline
/// for receivers that follow the sender instead. Anchors are rounded up
/// to a whole second so networkTimeFrac is 0. Returns the timeline the
/// anchor named; a failure comes with the anchor that was sent, if one was.
fn try_anchor_buffered(
    rtsp: &Arc<Mutex<Ap2Rtsp>>,
    timeline: &PtpTimeline,
    rtp_time: u32,
) -> std::result::Result<u64, (AnchorFailure, Option<SentAnchor>)> {
    // Take the connection first: another request (volume, read-back) may
    // hold it for a while, and an anchor computed before that wait could
    // already be in the past when it is sent.
    let mut conn = rtsp.lock().unwrap();
    let (timeline_id, base_ns) = match timeline.receiver_now_ns() {
        Some((id, now)) => (id, now),
        None => (timeline.clock_id, timeline.our_now_ns()),
    };
    // The receiver's clock came off the network: a reading too large to
    // anchor on is a failed attempt, not a wrapped time.
    let Some(anchor_ns) = base_ns
        .checked_add(ANCHOR_LEAD_NS)
        .and_then(|ns| ns.div_ceil(1_000_000_000).checked_mul(1_000_000_000))
    else {
        return Err((
            AnchorFailure::BadClock(format!(
                "the receiver's clock reads {base_ns} ns, too far ahead to schedule playback on"
            )),
            None,
        ));
    };
    let sent = SentAnchor { rtp_time, network_ns: anchor_ns, timeline_id, receivers_clock: timeline_id != timeline.clock_id };
    match conn.set_rate_anchor_time(1, rtp_time, anchor_ns, timeline_id) {
        Ok(Ok(())) => Ok(timeline_id),
        Ok(Err(refused)) => Err((refused, Some(sent))),
        Err(e) => Err((AnchorFailure::NoAnswer(format!("{e:#}")), Some(sent))),
    }
}

/// The anchor one SETRATEANCHORTIME carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SentAnchor {
    rtp_time: u32,
    /// Always a whole second (see [`try_anchor_buffered`]).
    network_ns: u64,
    timeline_id: u64,
    /// The timeline is the receiver's clock; this PC's otherwise.
    receivers_clock: bool,
}

impl std::fmt::Display for SentAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rtpTime {} at {} s on timeline {:#018x} ({})",
            self.rtp_time,
            self.network_ns / 1_000_000_000,
            self.timeline_id,
            if self.receivers_clock { "the receiver's clock" } else { "our clock" }
        )
    }
}

/// What a failed anchor carried and what the clocks were doing, for the
/// log. The receiver's answer alone ("400 Bad Request") says neither which
/// clock the anchor named nor whether the receiver had taken up a clock, and
/// those two decide what to change.
fn anchor_evidence(sent: Option<SentAnchor>, timeline: &PtpTimeline) -> String {
    let sent = sent.map_or_else(|| "no anchor was sent".to_string(), |anchor| format!("sent {anchor}"));
    format!("{sent}; {}", timeline.describe_clocks(Instant::now()))
}

/// Frame one sealed RTP packet for the buffered TCP stream: a 2-byte
/// big-endian length prefix that **includes itself** (the reference
/// receiver reads 2 bytes, then `len - 2` more).
fn frame_buffered_packet(pkt: &[u8]) -> Vec<u8> {
    let total = (pkt.len() + 2) as u16;
    let mut out = Vec::with_capacity(pkt.len() + 2);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(pkt);
    out
}

/// The buffered stream's encoder failed: no audio can follow, so the
/// session ends. SETUP negotiated AAC, so switching codec within the session
/// isn't possible; a reconnect builds a new encoder. If the reconnect's
/// encoder fails too before it played, the person is told.
fn encoder_failed(faults: &FaultSlot, stop_flag: &AtomicBool, detail: String, played: bool) {
    if stop_flag.load(Ordering::Acquire) {
        return;
    }
    faults.raise_unless_repeated("encoder_failed", FaultChannel::Media, detail, played, || {
        t!(Lang::English, AirPlayEncoderAdvice)
    });
}

/// No anchor was accepted within the retry bound: the receiver will not
/// play the stream, so the session ends. A reconnect may help once (a fresh
/// session, a fresh PTP exchange); if it fails the same way, the person is
/// told what the code knows ([`anchor_advice`]).
fn anchor_failed(
    faults: &FaultSlot,
    stop_flag: &AtomicBool,
    clock: ClockEvidence,
    ptp_ports_problem: Option<&PortsProblem>,
    homepod: bool,
    last: &AnchorFailure,
) {
    if stop_flag.load(Ordering::Acquire) {
        return;
    }
    let detail = format!("the speaker accepted no playback anchor (last: {last})");
    // No anchor was accepted, so this session never played.
    faults.raise_unless_repeated("anchor_failed", FaultChannel::Media, detail, false, || {
        anchor_failed_message(last, ptp_ports_problem, clock, homepod)
    });
}

/// What the PTP layer saw of the receiver by the time the anchor gave up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClockEvidence {
    /// Anything at all arrived on the PTP ports.
    heard: bool,
    /// It announced a clock of its own.
    announced: bool,
    /// Its Sync/Follow_Up pairs arrived: we follow its clock.
    locked: bool,
}

/// Which cause the final anchor sentence names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnchorAdvice {
    /// Another program holds a PTP port.
    OtherProgram,
    /// A PTP port couldn't be opened for another reason.
    PortUnavailable,
    /// The receiver's clock never reached this PC: nothing arrived, or it
    /// announced its clock but its time signals never came.
    Firewall,
    /// It follows this PC's clock and refused every anchor on it.
    FollowsOurClock,
    /// We followed its own clock and it refused anyway.
    RefusedOnItsClock,
    NoAnswer,
    BadClock,
}

/// Statuses rejecting this stream request, its format, parameters or transport.
fn rejects_buffered_mode(status: u16) -> bool {
    matches!(status, 400 | 415 | 451 | 461 | 501)
}

impl AnchorAdvice {
    /// The speaker itself refused the stream: it answered every anchor
    /// with a refusal while its clock and this PC's reached each other.
    /// Not when this PC's ports or a firewall kept the clock from working,
    /// nor when nothing answered or the clock reading was unusable.
    fn is_speakers_refusal(self) -> bool {
        matches!(self, AnchorAdvice::FollowsOurClock | AnchorAdvice::RefusedOnItsClock)
    }
}

fn anchor_advice(last: &AnchorFailure, ports: Option<&PortsProblem>, clock: ClockEvidence) -> AnchorAdvice {
    match last {
        AnchorFailure::NoAnswer(_) => AnchorAdvice::NoAnswer,
        AnchorFailure::BadClock(_) => AnchorAdvice::BadClock,
        AnchorFailure::Refused { .. } => match ports {
            Some(p) if p.in_use => AnchorAdvice::OtherProgram,
            Some(_) => AnchorAdvice::PortUnavailable,
            None if !clock.heard || (clock.announced && !clock.locked) => AnchorAdvice::Firewall,
            None if clock.locked => AnchorAdvice::RefusedOnItsClock,
            None => AnchorAdvice::FollowsOurClock,
        },
    }
}

/// The sentence after "Connection to <speaker> ended:" when the anchor
/// failed again after the reconnect.
fn anchor_failed_message(
    last: &AnchorFailure,
    ports: Option<&PortsProblem>,
    clock: ClockEvidence,
    homepod: bool,
) -> String {
    let ports_text = ports.map(|p| p.to_string()).unwrap_or_default();
    match anchor_advice(last, ports, clock) {
        AnchorAdvice::OtherProgram => format!(
            "it would not start playing. AirPlay 2 needs UDP ports 319 and 320 for the speaker's clock, \
             but {ports_text}. Close that program, then select the speaker again."
        ),
        AnchorAdvice::PortUnavailable => format!(
            "it would not start playing. AirPlay 2 needs UDP ports 319 and 320 for the speaker's clock, \
             but {ports_text}. Select the speaker again."
        ),
        AnchorAdvice::Firewall => format!(
            "it refused to start playing, and its clock never reached this PC. Check that Windows \
             Firewall lets {} receive on the network this PC uses (it needs UDP ports 319 and 320), \
             then select the speaker again.",
            crate::PRODUCT_NAME
        ),
        AnchorAdvice::FollowsOurClock if homepod => t!(Lang::English, AirPlayHomePodAdvice),
        AnchorAdvice::FollowsOurClock => t!(Lang::English, AirPlaySpeakerAdvice),
        AnchorAdvice::RefusedOnItsClock => {
            "it refused to start playing, although this PC was following its clock. Select it again.".to_string()
        }
        AnchorAdvice::NoAnswer => "it stopped answering just before playback was to start. Check that it is \
             switched on and on the same network as this PC, then select it again."
            .to_string(),
        AnchorAdvice::BadClock => {
            "the clock it reported can't be used to schedule playback. Select it again.".to_string()
        }
    }
}

fn spawn_ap2_buffered_sender(cfg: BufferedSenderConfig) -> Result<JoinHandle<()>> {
    let name = format!("stream-to-speaker-ap2-buffered:{}", cfg.receiver_name);
    Ok(std::thread::Builder::new().name(name).spawn(move || run_ap2_buffered_sender(cfg))?)
}

fn run_ap2_buffered_sender(mut cfg: BufferedSenderConfig) {
    use std::io::Write;
    #[cfg(windows)]
    let _flow = cfg.stream.peer_addr().ok().and_then(|to| super::windows_media::MediaFlow::request(&cfg.stream, to));
    let _class = pacing::sender_thread_class("AirPlay 2 buffered sender");
    info!(
        "AirPlay 2 buffered sender → {:?} (seq={}, rtptime={})",
        cfg.stream.peer_addr().ok(),
        cfg.initial_seq,
        cfg.initial_rtptime
    );
    let spf = BUFFERED_SPF;
    let mut sealer = AudioSealer::new(&cfg.audio_key, cfg.initial_seq);
    let mut seq = cfg.initial_seq as u32;
    let ssrc = BUFFERED_AAC_SSRC;
    let mut rtptime = cfg.initial_rtptime;
    let mut packet_count: u64 = 0;
    let mut ring: Vec<i16> = Vec::with_capacity(spf * 2);

    // The AAC encoder must live on this thread (COM); the session already
    // probed availability before negotiating ct=4 in SETUP.
    let make_encoder = cfg.encoder;
    let mut encoder = match make_encoder() {
        Ok(enc) => enc,
        Err(e) => {
            encoder_failed(&cfg.faults, &cfg.stop_flag, format!("AAC-LC encoder could not start: {e:#}"), false);
            return;
        }
    };

    let started = Instant::now();
    let packet_duration =
        Duration::from_nanos((spf as u64 * 1_000_000_000) / WIRE_SAMPLE_RATE as u64);
    let mut idle_warned = false;
    let mut anchored = false;
    // Pacing baseline — reset at the anchor so packet deadlines line up
    // with the promised playback timeline.
    let mut pace_start = Instant::now();
    let mut last_anchor_try: Option<Instant> = None;

    loop {
        if cfg.stop_flag.load(Ordering::Acquire) {
            break;
        }
        match cfg.samples_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(frame) => {
                append_samples(&mut ring, &frame);
                loop {
                    match cfg.samples_rx.try_recv() {
                        Ok(f) => append_samples(&mut ring, &f),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if !anchored && !idle_warned && started.elapsed() > Duration::from_secs(3) {
                    warn!(
                        "AirPlay 2: no audio from the source after 3s — is something playing with \
                         Stream To Speaker selected as the Windows output device?"
                    );
                    idle_warned = true;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        }

        // Anchor at first audio: "this rtptime plays at (timeline now +
        // lead)" is only true if the packet carrying that rtptime is about
        // to be sent. Until anchored, don't send — the receiver has no
        // timeline for the bytes.
        if !anchored {
            if ring.len() >= spf * 2
                && last_anchor_try.map_or(true, |t| t.elapsed() >= Duration::from_secs(1))
            {
                last_anchor_try = Some(Instant::now());
                match try_anchor_buffered(&cfg.rtsp, &cfg.timeline, rtptime) {
                    Ok(tid) => {
                        anchored = true;
                        cfg.anchor.accepted();
                        pace_start = Instant::now();
                        packet_count = 0;
                        info!(
                            "AirPlay 2: anchored at first audio — rtpTime {} on timeline {:#018x}{}",
                            rtptime,
                            tid,
                            if tid == cfg.timeline.clock_id { " (our clock)" } else { " (receiver's clock)" }
                        );
                    }
                    Err((failure, sent)) => match cfg.anchor_retry.on_failure(&failure, Instant::now()) {
                        AnchorAction::Retry { warn: true } => {
                            warn!("AirPlay 2 anchor failed (will retry): {failure}");
                            warn!("AirPlay 2 anchor: {}", anchor_evidence(sent, &cfg.timeline));
                        }
                        AnchorAction::Retry { warn: false } => debug!("AirPlay 2 anchor failed again: {failure}"),
                        AnchorAction::GiveUp => {
                            // The clocks may have changed since the first
                            // failure was logged: say how the last try stood.
                            warn!("AirPlay 2 anchor, last try: {}", anchor_evidence(sent, &cfg.timeline));
                            let clock = ClockEvidence {
                                heard: cfg.timeline.heard_from_receiver(),
                                announced: cfg.timeline.receiver_announced_clock(),
                                locked: cfg.timeline.locked_to_receiver(),
                            };
                            let ports_problem = cfg.timeline.ports_problem();
                            // Before the fault, so whoever sees the session end
                            // finds it in its evidence: only a refusal that is
                            // the speaker's own goes into its record. Where
                            // this PC was in the way (its ports, a firewall)
                            // or nothing answered, the reconnect tries the
                            // buffered stream again and, failing the same way,
                            // says what to fix.
                            if matches!(failure, AnchorFailure::Refused { status, .. } if rejects_buffered_mode(status))
                                && anchor_advice(&failure, ports_problem.as_ref(), clock).is_speakers_refusal() {
                                cfg.anchor.refused();
                            }
                            anchor_failed(&cfg.faults, &cfg.stop_flag, clock, ports_problem.as_ref(), cfg.homepod, &failure);
                            return;
                        }
                    },
                }
            }
            if !anchored {
                // Bound the pre-anchor buffer to ~2 s of the freshest audio.
                let max = WIRE_SAMPLE_RATE as usize * 2 * 2;
                if ring.len() > max {
                    let cut = ring.len() - max;
                    ring.drain(..cut);
                }
                continue;
            }
        }

        // Silence-fill: the anchored timeline equates rtptime with wall
        // time, so a starved source (nothing playing on Windows) must not
        // stall rtptime — synthesize silence to keep the receiver's buffer
        // primed and the mapping intact.
        if ring.len() < spf * 2 {
            let deadline = pace_start + packet_duration.saturating_mul((packet_count + 1) as u32);
            if Instant::now() >= deadline {
                ring.resize(ring.len() + spf * 2, 0);
            }
        }

        let mut packets_this_round = 0u32;
        while ring.len() >= spf * 2 {
            let mut pkt_samples: Vec<i16> = ring.drain(..spf * 2).collect();
            cfg.samples.apply(&mut pkt_samples);
            let payloads = match encoder.encode(&pkt_samples) {
                Ok(frames) => frames,
                Err(e) => {
                    encoder_failed(
                        &cfg.faults,
                        &cfg.stop_flag,
                        format!("AAC-LC encoding failed: {e:#}"),
                        packet_count > 0,
                    );
                    return;
                }
            };

            for payload in payloads {
                let header = buffered_rtp_header(seq, rtptime, ssrc);
                let sealed = sealer.seal(&header, &payload);
                let mut packet = Vec::with_capacity(12 + sealed.len());
                packet.extend_from_slice(&header);
                packet.extend_from_slice(&sealed);
                let framed = frame_buffered_packet(&packet);

                // Pace to wall-clock from the anchor: the receiver plays
                // rtptime-at-anchor 0.5-1.5 s from now, so staying at the
                // sample rate keeps its buffer bounded on both sides.
                let deadline = pace_start + packet_duration.saturating_mul((packet_count + 1) as u32);
                let now = Instant::now();
                if deadline > now {
                    std::thread::sleep(deadline - now);
                }

                if let Err(e) = cfg.stream.write_all(&framed) {
                    if !cfg.stop_flag.load(Ordering::Acquire) {
                        cfg.faults.raise(Ap2Fault::new(
                            "media_write_failed",
                            FaultChannel::Media,
                            true,
                            format!("buffered send failed (receiver stopped reading?): {e}"),
                        ));
                    }
                    return;
                }
                cfg.samples.delivered();
                if packet_count == 0 {
                    cfg.faults.note_playing();
                    info!("AirPlay 2: buffered AAC-LC audio flowing — first packet ({} bytes framed)", framed.len());
                }

                seq = (seq + 1) & BUFFERED_SEQ_MASK;
                rtptime = rtptime.wrapping_add(spf as u32);
                cfg.current_rtptime.store(rtptime, Ordering::Release);
                cfg.last_seq.store(seq, Ordering::Release);
                packet_count += 1;
                if packet_count % 500 == 0 {
                    debug!(
                        "AirPlay 2: {} buffered packets sent ({} s)",
                        packet_count,
                        packet_count * spf as u64 / WIRE_SAMPLE_RATE as u64
                    );
                }
            }
            packets_this_round += 1;
            if packets_this_round > 32 {
                break;
            }
        }
    }
    info!("AirPlay 2 buffered sender stopped after {} packets", packet_count);
}

// ---------------------------------------------------------------------------
// Audio sender (ChaCha20-Poly1305 realtime PCM or ALAC)
// ---------------------------------------------------------------------------

struct Ap2SenderConfig {
    samples: Arc<crate::volume_sync::ReceiverAudio>,
    traffic: super::loss::MediaTraffic,
    render_time: Duration,
    audio_socket: UdpSocket,
    receiver_addr: SocketAddr,
    audio_key: [u8; 32],
    initial_seq: u16,
    initial_rtptime: u32,
    ssrc: u32,
    samples_rx: Receiver<PcmFrame>,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
    /// The next packet's timestamp and slot, shared with the sync sender.
    /// It holds the first packet's slot when the sender starts, which the
    /// sender's schedule starts from, and the sender moves it on after
    /// every packet.
    next: Arc<NextPacket>,
    /// The receiver's delay: how long after its slot a packet plays.
    latency: Duration,
    payload: RealtimeCodec,
    recovery: RealtimeRecovery,
    faults: FaultSlot,
}

/// Makes each packet's payload, on the sender thread.
pub(super) enum PayloadEncoder {
    Pcm,
    Alac(AlacFrames),
    AlacEscape,
}

impl PayloadEncoder {
    pub(super) fn new(payload: RealtimeCodec) -> Self {
        match payload {
            RealtimeCodec::Pcm => PayloadEncoder::Pcm,
            RealtimeCodec::Alac => PayloadEncoder::Alac(AlacFrames::new()),
            RealtimeCodec::AlacEscape => PayloadEncoder::AlacEscape,
        }
    }

    /// One packet's payload from its interleaved stereo samples.
    pub(super) fn encode(&mut self, samples: &[i16]) -> Vec<u8> {
        match self {
            PayloadEncoder::Pcm => pcm_be_payload(samples),
            PayloadEncoder::Alac(frames) => {
                let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                frames.encode(&pcm).to_vec()
            }
            PayloadEncoder::AlacEscape => build_uncompressed_alac_frame(samples),
        }
    }
}

/// How the realtime sender handles retransmission.
enum RealtimeRecovery {
    /// Packets go into the ring a separate responder thread serves.
    Classic { resend: Arc<ResendBuffer> },
    /// HomePods: resend requests are read (1 ms read timeout) and answered
    /// from the media loop after each slot's new audio, only until the
    /// packet's playout deadline (slot + the sender's `latency`).
    Deadline { control_socket: UdpSocket, retransmit: Retransmitter },
}

fn spawn_ap2_sender(cfg: Ap2SenderConfig) -> Result<JoinHandle<()>> {
    let name = format!("stream-to-speaker-ap2-rtp:{}", cfg.receiver_name);
    Ok(std::thread::Builder::new().name(name).spawn(move || run_ap2_sender(cfg))?)
}

fn run_ap2_sender(cfg: Ap2SenderConfig) {
    run_ap2_sender_with(cfg, |socket, packet, to| socket.send_to(packet, to))
}

/// [`run_ap2_sender`], each packet handed to `send` with the socket and
/// the receiver's address (tests stand in for the network with it).
fn run_ap2_sender_with(
    mut cfg: Ap2SenderConfig,
    mut send: impl FnMut(&UdpSocket, &[u8], SocketAddr) -> std::io::Result<usize>,
) {
    #[cfg(windows)]
    let _flow = super::windows_media::MediaFlow::request(&cfg.audio_socket, cfg.receiver_addr);
    #[cfg(windows)]
    let _period = super::windows_media::Period::request();
    let _class = pacing::sender_thread_class("AirPlay 2 RTP sender");
    info!(
        "AirPlay 2 RTP sender → {} (seq={}, rtptime={}, {})",
        cfg.receiver_addr,
        cfg.initial_seq,
        cfg.initial_rtptime,
        cfg.payload.label()
    );
    // One nonce per packet actually sent, counting on from the first seq;
    // resends replay the recorded on-wire bytes and never consume one.
    let mut sealer = AudioSealer::new(&cfg.audio_key, cfg.initial_seq);
    // A failed send is media loss, not a dead session: HomePods have
    // always had the grace, the others have it with
    // SEND_GRACE_ON_EVERY_SENDER.
    let mut send_health = match cfg.recovery {
        RealtimeRecovery::Deadline { .. } => SendHealth::new(Instant::now()),
        RealtimeRecovery::Classic { .. } => SendHealth::for_any_sender(Instant::now()),
    };
    let mut encoder = PayloadEncoder::new(cfg.payload);
    let mut seq = cfg.initial_seq;
    let mut rtptime = cfg.initial_rtptime;
    let mut packet_count: u64 = 0;
    let mut silence_packets: u64 = 0;
    let mut got_real_audio = false;
    let mut idle_warned = false;
    let mut ring: Vec<i16> = Vec::with_capacity(FRAMES_PER_PACKET * 4);
    let mut disconnected = false;
    let stereo = FRAMES_PER_PACKET * 2;

    // Drop frames queued during the multi-second pairing/SETUP handshake —
    // paced sending never drains a backlog, so it would be permanent latency.
    while cfg.samples_rx.try_recv().is_ok() {}

    let start = Instant::now();
    // The schedule: packet n is due n packets after the first packet's
    // slot, which the session gave the sync sender before this thread
    // started, so the first sync and the audio are on one timeline.
    let packet_duration = pacing::packet_duration();
    let (_, first_slot) = cfg.next.get();
    let slot = |n: u64| first_slot + packet_duration.saturating_mul(n as u32);
    // Past this, a packet couldn't play any more: re-glue instead of
    // sending it (see pacing::LATENESS_FOLLOWS_THE_DELAY).
    let reglue_after = pacing::reglue_after(cfg.latency);

    // Deadline-driven with silence-fill — identical discipline to the RAOP
    // sender (rtp.rs `run_sender`): the rtptime must stay glued to
    // wall-clock or the 1 Hz sync re-stamps a frozen timestamp against
    // advancing time and the receiver discards everything as late (the
    // anchor-burn failure proven on this device family).
    loop {
        if cfg.stop_flag.load(Ordering::Acquire) {
            break;
        }
        let deadline = slot(packet_count);

        // Re-glue after a long stall (suspend/resume) instead of flooding.
        let behind = Instant::now().saturating_duration_since(deadline);
        if behind > reglue_after {
            let missed = (behind.as_nanos() / packet_duration.as_nanos().max(1)) as u64 + 1;
            packet_count += missed;
            rtptime = rtptime.wrapping_add((missed as u32).wrapping_mul(FRAMES_PER_PACKET as u32));
            cfg.next.set(rtptime, slot(packet_count));
            ring.clear();
            while cfg.samples_rx.try_recv().is_ok() {}
            warn!(
                "AirPlay 2 RTP sender: stalled {:.1}s; skipped {} packet slots to stay glued \
                 to wall-clock",
                behind.as_secs_f32(),
                missed
            );
            continue;
        }

        loop {
            loop {
                match cfg.samples_rx.try_recv() {
                    Ok(f) => append_samples(&mut ring, &f),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected || ring.len() >= stereo * if packet_count == 0 { pacing::START_CUSHION_PACKETS as usize } else { 1 } {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match cfg.samples_rx.recv_timeout(pacing::audio_wait(deadline - now)) {
                Ok(f) => append_samples(&mut ring, &f),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if cfg.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => disconnected = true,
            }
        }
        if cfg.stop_flag.load(Ordering::Acquire) {
            break;
        }
        if disconnected && ring.len() < stereo {
            break;
        }

        // Diagnose an upstream that never produces audio (nothing playing /
        // wrong default device) — the AirPlay stream itself is fine.
        if !got_real_audio && !idle_warned && start.elapsed() > Duration::from_secs(3) {
            warn!(
                "AirPlay 2: no audio from the source after 3s — is something playing with \
                 Stream To Speaker selected as the Windows output device? (streaming silence \
                 to keep the timeline anchored)"
            );
            idle_warned = true;
        }

        // Cap accumulated backlog (the cap rtp.rs run_sender has): each
        // transient underrun inserts a silence packet ahead of the late
        // real samples, so without a cap per-underrun latency creeps
        // unboundedly over a long session. The oldest samples go once the
        // ring holds more than ~32 ms beyond the audio of the slots the
        // sender is late for (pacing::cap_backlog).
        let late = Instant::now().saturating_duration_since(deadline);
        let dropped = pacing::cap_backlog(&mut ring, stereo, late);
        if dropped > 0 {
            debug!("AirPlay 2 RTP sender: dropped {} samples of backlog to cap latency", dropped);
        }

        let mut pkt_samples: Vec<i16> = if ring.len() >= stereo {
            got_real_audio = true;
            ring.drain(..stereo).collect()
        } else {
            silence_packets += 1;
            vec![0i16; stereo]
        };
        cfg.samples.apply(&mut pkt_samples);
        let payload = encoder.encode(&pkt_samples);
        let header = ap2_rtp_header(seq, rtptime, cfg.ssrc, packet_count == 0);
        let sealed = sealer.seal(&header, &payload);
        let mut packet = Vec::with_capacity(12 + sealed.len());
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&sealed);

        pacing::sleep_until(deadline);

        let sent = cfg.traffic.send(crate::silence::has_sound(&pkt_samples), || send(&cfg.audio_socket, &packet, cfg.receiver_addr));
        // A failed send is media loss, not a dead session — Wi-Fi roams and
        // adapter resets fail a few sends and recover. Only a sustained run
        // without one successful send ends the session.
        if let Err(f) = send_health.after_send(&sent, Instant::now(), format_args!("AirPlay 2 {}", cfg.receiver_name)) {
            cfg.faults.raise(f);
            return;
        }
        // Recorded either way: the receiver may ask for it once the path is
        // back, and the retransmission must carry these bytes.
        match &mut cfg.recovery {
            RealtimeRecovery::Classic { resend } => resend.record(seq, &packet),
            RealtimeRecovery::Deadline { control_socket, retransmit } => {
                retransmit.history.record(seq, packet.clone().into(), deadline, super::ap2_resend::repair_window(cfg.latency, cfg.render_time));
                retransmit.service(control_socket, Instant::now());
            }
        }
        if packet_count == 0 {
            cfg.faults.note_playing();
            info!(
                "AirPlay 2: stream open — first packet ({} bytes) sent to {}",
                packet.len(),
                cfg.receiver_addr
            );
        }

        seq = seq.wrapping_add(1);
        rtptime = rtptime.wrapping_add(FRAMES_PER_PACKET as u32);
        packet_count += 1;
        cfg.next.set(rtptime, slot(packet_count));
    }
    info!(
        "AirPlay 2 RTP sender stopped after {} packets ({} silence-filled, {} send errors)",
        packet_count, silence_packets, send_health.errors
    );
}

/// Buffered sequence numbers have 23 bits (see [`buffered_rtp_header`]).
const BUFFERED_SEQ_MASK: u32 = 0x7F_FFFF;

/// Build the 12-byte header of a buffered (type 103) audio packet the way
/// Apple's senders do: V=2, the marker bit set on every packet, and that
/// bit's remaining 7 bits plus the next two bytes holding a 23-bit
/// sequence number — receivers read `bytes 0..4 & 0x7FFFFF`
/// (shairport-sync's buffered reader) — then the RTP timestamp and the
/// format SSRC ([`BUFFERED_AAC_SSRC`]).
fn buffered_rtp_header(seq: u32, timestamp: u32, ssrc: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    BigEndian::write_u32(&mut h[0..4], 0x8080_0000 | (seq & BUFFERED_SEQ_MASK));
    BigEndian::write_u32(&mut h[4..8], timestamp);
    BigEndian::write_u32(&mut h[8..12], ssrc);
    h
}

/// Build the 12-byte RTP header for an AirPlay 2 realtime audio packet
/// (V=2, PT=96, marker on the first packet only).
fn ap2_rtp_header(seq: u16, timestamp: u32, ssrc: u32, first: bool) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0] = 0x80; // V=2
    h[1] = if first { 0x80 | 0x60 } else { 0x60 }; // marker? + PT=96
    BigEndian::write_u16(&mut h[2..4], seq);
    BigEndian::write_u32(&mut h[4..8], timestamp);
    BigEndian::write_u32(&mut h[8..12], ssrc);
    h
}

fn append_samples(ring: &mut Vec<i16>, frame: &PcmFrame) {
    let bytes = &**frame.0;
    let n = bytes.len() / 2;
    let start = ring.len();
    ring.resize(start + n, 0);
    for i in 0..n {
        ring[start + i] = i16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A failed anchor's log line says which clock the anchor named and
    /// what the clocks were doing: the receiver's answer says neither.
    #[test]
    fn a_failed_anchor_is_logged_with_what_was_sent_and_the_clocks() {
        let timeline = PtpTimeline::new(crate::airplay::ap2_ptp::PtpMasterClock::new(), 0x42);
        let sent = SentAnchor { rtp_time: 9, network_ns: 2_533_000_000_000, timeline_id: 0x77, receivers_clock: true };
        assert_eq!(
            anchor_evidence(Some(sent), &timeline),
            "sent rtpTime 9 at 2533 s on timeline 0x0000000000000077 (the receiver's clock); this PC serves clock \
             0x0000000000000042; nothing arrived from the receiver on the clock ports"
        );
        assert!(anchor_evidence(None, &timeline).starts_with("no anchor was sent; this PC serves clock "));
    }

    /// With a stored pairing, a failed pair-verify ends the attempt with
    /// the outcome that says what happened — and never moves on to
    /// transient pairing, which would hand whoever answered an
    /// unauthenticated session.
    #[test]
    fn a_failed_pair_verify_never_falls_back_to_transient_pairing() {
        use crate::airplay::test_peers::{self, stored_pairing, Peer, M4};
        for (peer, want) in [
            (Peer::StatusAtM1("400 Bad Request"), "not proven"),
            (Peer::OtherDevice, "not proven"),
            (Peer::Genuine(M4::Error(2)), "refused"),
            (Peer::SilentAtM1, "other"),
        ] {
            let what = format!("{peer:?}");
            let (port, seen) = test_peers::spawn(peer);
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let mut rtsp = Ap2Rtsp::connect(ip, port, ip, Duration::from_millis(500)).unwrap();
            let res = pair_member(&mut rtsp, Some(&stored_pairing()), "Apple TV");
            drop(rtsp);
            let got = match res {
                Err(Ap2StartError::PairingNotProven(_)) => "not proven",
                Err(Ap2StartError::PairingRefused(_)) => "refused",
                Err(Ap2StartError::Other(_)) => "other",
                Err(Ap2StartError::NeedsPin) => "needs PIN",
                Ok(_) => "ok",
            };
            assert_eq!(got, want, "{what}");
            let seen = seen.join().unwrap();
            assert!(seen.iter().all(|l| l.starts_with("POST /pair-verify")), "{what}: {seen:?}");
        }
    }

    /// Stands in for the AAC encoder on platforms without one: one payload
    /// per packet, or an error from the `fail_at`-th call on.
    struct ScriptedEncoder {
        calls: usize,
        fail_at: Option<usize>,
    }

    impl BufferedEncoder for ScriptedEncoder {
        fn encode(&mut self, _pcm: &[i16]) -> Result<Vec<Vec<u8>>> {
            self.calls += 1;
            if self.fail_at.is_some_and(|n| self.calls >= n) {
                anyhow::bail!("ProcessInput failed: scripted");
            }
            Ok(vec![vec![0xAA; 16]])
        }
    }

    fn scripted_encoder(fail_at: Option<usize>) -> EncoderFactory {
        Box::new(move || Ok(Box::new(ScriptedEncoder { calls: 0, fail_at }) as Box<dyn BufferedEncoder>))
    }

    /// A buffered sender wired to a scripted receiver on loopback: the
    /// control connection answers SETRATEANCHORTIME with `anchor_status`
    /// (everything else 200); the test reads the data connection.
    struct BufferedRig {
        samples: Option<crossbeam_channel::Sender<PcmFrame>>,
        data: TcpStream,
        stop_flag: Arc<AtomicBool>,
        dead: Arc<AtomicBool>,
        faults: FaultSlot,
        last_seq: Arc<AtomicU32>,
        /// What the sender tells of the anchor: accepted, or refused for good.
        anchor: AnchorWatch,
        sender: Option<JoinHandle<()>>,
    }

    /// What the PTP layer of a [`BufferedRig`] has seen of the receiver's
    /// clock, as the PTP service notes it from the receiver's packets.
    #[derive(Clone, Copy, Debug)]
    enum RigClock {
        /// Nothing arrived from the receiver.
        Unheard,
        /// It follows this PC's clock: its Delay_Req arrived.
        FollowsOurs,
        /// It announced a clock of its own and its Sync/Follow_Up arrived:
        /// this PC follows it.
        OwnFollowed,
        /// It announced a clock of its own; its time signals never came.
        OwnUnfollowed,
    }

    /// The timeline a [`BufferedRig`]'s sender anchors on, having seen
    /// `clock`, with this PC's PTP ports in the state `ports_problem` says.
    fn rig_timeline(clock: RigClock, ports_problem: Option<PortsProblem>) -> PtpTimeline {
        let receiver: IpAddr = "127.0.0.1".parse().unwrap();
        let timeline = PtpTimeline::new(crate::airplay::ap2_ptp::PtpMasterClock::new(), 0x42)
            .serving(&[receiver])
            .with_ports_problem(ports_problem);
        match clock {
            RigClock::Unheard => {}
            RigClock::FollowsOurs => timeline.note_delay_req_for_tests(receiver),
            RigClock::OwnFollowed => {
                timeline.note_announce_for_tests(receiver, 0x77);
                timeline.note_receiver_clock_for_tests(0x77);
            }
            RigClock::OwnUnfollowed => timeline.note_announce_for_tests(receiver, 0x77),
        }
        timeline
    }

    impl BufferedRig {
        /// `name`: the receiver's name, which faults are remembered by.
        fn start(name: &str, encoder: EncoderFactory, initial_seq: u16, anchor_replies: &'static [&'static str]) -> Self {
            Self::start_with(name, encoder, initial_seq, anchor_replies, AnchorRetry::new(), rig_timeline(RigClock::Unheard, None))
        }

        /// `anchor_replies`: the status lines SETRATEANCHORTIME gets, in
        /// order, the last one repeated; `timeline`: what the sender anchors
        /// on (see [`rig_timeline`]).
        fn start_with(
            name: &str,
            encoder: EncoderFactory,
            initial_seq: u16,
            anchor_replies: &'static [&'static str],
            anchor_retry: AnchorRetry,
            timeline: PtpTimeline,
        ) -> Self {
            use crate::airplay::test_peers::{read_request, reply};
            use std::io::BufReader;
            let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let control_port = control.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let Ok((sock, _)) = control.accept() else { return };
                let mut r = BufReader::new(sock.try_clone().unwrap());
                let mut w = sock;
                let mut anchors = 0;
                while let Some((line, cseq, body)) = read_request(&mut r) {
                    let status = if line.starts_with("SETRATEANCHORTIME") {
                        anchors += 1;
                        let plist = plist::Value::from_reader(std::io::Cursor::new(body)).unwrap();
                        if plist.as_dictionary().and_then(|d| d.get("networkTimeFlags")).and_then(plist::Value::as_unsigned_integer) == Some(0) {
                            anchor_replies[(anchors - 1).min(anchor_replies.len() - 1)]
                        } else {
                            "400 Bad Request"
                        }
                    } else {
                        "200 OK"
                    };
                    reply(&mut w, cseq, status, &[]);
                }
            });
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let rtsp = Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5)).unwrap();

            let data_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let stream = TcpStream::connect(data_listener.local_addr().unwrap()).unwrap();
            let (data, _) = data_listener.accept().unwrap();
            data.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

            let (samples, samples_rx) = crossbeam_channel::unbounded();
            let stop_flag = Arc::new(AtomicBool::new(false));
            let dead = Arc::new(AtomicBool::new(false));
            let faults = FaultSlot::new(dead.clone(), name.into());
            // As a session that finished its bring-up.
            faults.arm(Instant::now());
            let last_seq = Arc::new(AtomicU32::new(initial_seq as u32));
            let anchor = AnchorWatch::default();
            let sender = spawn_ap2_buffered_sender(BufferedSenderConfig {
                samples: Default::default(),
                stream,
                audio_key: [3u8; 32],
                initial_seq,
                initial_rtptime: 1_000,
                samples_rx,
                stop_flag: stop_flag.clone(),
                receiver_name: name.into(),
                current_rtptime: Arc::new(AtomicU32::new(1_000)),
                last_seq: last_seq.clone(),
                rtsp: Arc::new(Mutex::new(rtsp)),
                timeline,
                encoder,
                anchor_retry,
                anchor: anchor.clone(),
                homepod: false,
                faults: faults.clone(),
            })
            .unwrap();
            Self { samples: Some(samples), data, stop_flag, dead, faults, last_seq, anchor, sender: Some(sender) }
        }

        /// Queue `frames` stereo frames of a quiet tone. A sender that has
        /// already ended takes nothing (one whose encoder fails to start ends
        /// before it reads any); what it left behind is for the test to look at.
        fn feed(&self, frames: usize) {
            let bytes: Vec<u8> = (0..frames * 2).flat_map(|i| ((i % 64) as i16).to_le_bytes()).collect();
            let _ = self.samples.as_ref().unwrap().send(PcmFrame(Arc::new(bytes)));
        }

        /// The next packet on the data connection (header and sealed
        /// payload, length prefix removed); None once the sender closed it.
        fn packet(&mut self) -> Option<Vec<u8>> {
            use std::io::Read;
            let mut len = [0u8; 2];
            self.data.read_exact(&mut len).ok()?;
            let mut pkt = vec![0u8; (u16::from_be_bytes(len) as usize).checked_sub(2)?];
            self.data.read_exact(&mut pkt).ok()?;
            Some(pkt)
        }

        /// Stop the sender as the session does and wait for it to exit.
        fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            self.samples.take();
            self.sender.take().unwrap().join().unwrap();
        }

        /// Wait for the sender to end on its own (it closes the data
        /// connection as it exits). One that is still running after 10 s is
        /// stopped, so the test reports what it found instead of hanging.
        fn wait_for_exit(&mut self) {
            while self.packet().is_some() {}
            let sender = self.sender.take().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !sender.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !sender.is_finished() {
                self.stop_flag.store(true, Ordering::Release);
                self.samples.take();
            }
            sender.join().unwrap();
        }
    }

    /// The AAC encoder failing ends the session through the fault path:
    /// retryable (the app reconnects), and final, with a sentence for the
    /// person, only when the reconnect fails the same way before it plays.
    /// Failures with playback before them stay retryable.
    #[test]
    fn a_failing_encoder_ends_the_session_and_then_says_why() {
        let failing_start = || -> EncoderFactory { Box::new(|| anyhow::bail!("MFStartup: scripted")) };
        for (round, encoder, retryable) in [
            (1, failing_start(), true),
            (2, failing_start(), false),
            (3, scripted_encoder(Some(3)), true),
            (4, scripted_encoder(Some(3)), true),
        ] {
            let mut rig = BufferedRig::start("Encoder test speaker", encoder, 100, &["200 OK"]);
            rig.feed(BUFFERED_SPF * 8);
            rig.wait_for_exit();
            assert!(rig.dead.load(Ordering::Acquire), "round {round}: session not marked dead");
            let fault = rig.faults.get().unwrap();
            assert_eq!((fault.code, fault.retryable), ("encoder_failed", retryable), "round {round}");
            if !retryable {
                assert!(fault.to_string().contains("AirPlay · Real time on the speaker’s page"), "{fault}");
            }
        }
    }

    /// The final anchor sentence names a cause only where the signal points
    /// at it: another program for an address-in-use error, the firewall when
    /// the receiver's clock never reached this PC (nothing arrived, or it
    /// announced its clock but no time signals came), the realtime setting
    /// for a receiver that follows this PC's clock.
    #[test]
    fn the_anchor_advice_follows_what_the_clock_layer_saw() {
        use crate::airplay::ap2_ptp::PortsProblem;
        let refused = AnchorFailure::Refused { status: 400, detail: "SETRATEANCHORTIME → 400".into() };
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let in_use = PortsProblem { port: 319, ip, in_use: true, error: "address in use".into() };
        let denied = PortsProblem { port: 319, ip, in_use: false, error: "access denied (os error 10013)".into() };
        let ev = |heard, announced, locked| ClockEvidence { heard, announced, locked };
        let none = ev(false, false, false);
        let follows_us = ev(true, false, false);
        let announced_only = ev(true, true, false);
        let locked = ev(true, true, true);
        use AnchorAdvice::*;
        for (failure, ports, clock, want) in [
            (&refused, Some(&in_use), locked, OtherProgram),
            (&refused, Some(&denied), none, PortUnavailable),
            (&refused, None, none, Firewall),
            (&refused, None, announced_only, Firewall),
            (&refused, None, follows_us, FollowsOurClock),
            (&refused, None, locked, RefusedOnItsClock),
            (&AnchorFailure::NoAnswer("timed out".into()), Some(&in_use), none, NoAnswer),
            (&AnchorFailure::BadClock("too far".into()), None, locked, BadClock),
        ] {
            assert_eq!(anchor_advice(failure, ports, clock), want, "{failure:?} {ports:?} {clock:?}");
        }
        // Only where the speaker itself refused does its record hear of it;
        // the other causes are this PC's, or tell nothing about the speaker.
        for (advice, speakers) in [
            (OtherProgram, false),
            (PortUnavailable, false),
            (Firewall, false),
            (FollowsOurClock, true),
            (RefusedOnItsClock, true),
            (NoAnswer, false),
            (BadClock, false),
        ] {
            assert_eq!(advice.is_speakers_refusal(), speakers, "{advice:?}");
        }
        let text = |failure, ports, clock, homepod| anchor_failed_message(failure, ports, clock, homepod);
        assert!(text(&refused, Some(&in_use), locked, false).contains("another program on this PC is using UDP port 319"));
        let neutral = text(&refused, Some(&denied), none, false);
        assert!(neutral.contains("could not open UDP port 319") && !neutral.contains("program"), "{neutral}");
        let firewall = text(&refused, None, none, false);
        assert!(firewall.contains("Windows Firewall") && !firewall.contains("private"), "{firewall}");
        assert!(text(&refused, None, follows_us, false).contains("AirPlay · Real time on the speaker’s page"));
        assert!(text(&refused, None, follows_us, true).contains("AirPlay · Real time on the HomePod’s page"));
        assert!(!text(&refused, None, locked, false).contains("Firewall"));
    }

    /// A receiver that refuses every anchor (the Sonos does on our clock
    /// when this PC never gets its clock) ends the session after the bound
    /// instead of retrying for ever in silence; after the reconnect the
    /// same thing is final, with what to check. Here the cause is on this
    /// PC (the receiver's clock never reached it, or another program holds
    /// its PTP ports), so the speaker's record isn't told: the reconnect
    /// offers the buffered stream again, and the advice can be given. A
    /// receiver that refuses a few and then accepts plays on.
    #[test]
    fn an_anchor_refused_for_good_ends_the_session_and_then_says_why() {
        let start = |name, retry_for, ports_problem| {
            BufferedRig::start_with(
                name,
                scripted_encoder(None),
                7,
                &["400 Bad Request"],
                AnchorRetry::giving_up_after(retry_for),
                rig_timeline(RigClock::Unheard, ports_problem),
            )
        };
        let spf = BUFFERED_SPF;
        for (round, ports_problem, want) in [
            (1, None, None),
            (2, None, Some("UDP ports 319 and 320")),
            (1, Some(true), None),
            (2, Some(true), Some("another program on this PC is using UDP port 319")),
        ] {
            let name = if ports_problem.is_some() { "Ports test speaker" } else { "Anchor test speaker" };
            let problem = ports_problem.map(|in_use| crate::airplay::ap2_ptp::PortsProblem {
                port: 319,
                ip: "10.0.0.5".parse().unwrap(),
                in_use,
                error: "address in use".into(),
            });
            let mut rig = start(name, Duration::from_millis(1500), problem);
            rig.feed(spf * 4);
            rig.wait_for_exit();
            assert!(rig.dead.load(Ordering::Acquire), "round {round}: session not marked dead");
            let fault = rig.faults.get().unwrap();
            assert_eq!((fault.code, fault.retryable), ("anchor_failed", round == 1), "round {round}: {fault:?}");
            if let Some(want) = want {
                assert!(fault.to_string().contains(want), "{fault}");
            }
            assert!(!rig.anchor.is_refused(), "round {round}: this PC's problem is told as the speaker's refusal");
        }

        let mut rig = BufferedRig::start(
            "Late anchor test speaker",
            scripted_encoder(None),
            7,
            &["400 Bad Request", "400 Bad Request", "200 OK"],
        );
        rig.feed(spf * 4);
        assert!(rig.packet().is_some(), "no audio after the anchor was accepted");
        rig.stop();
        assert!(rig.faults.get().is_none());
        assert!(!rig.anchor.is_refused() && rig.anchor.is_accepted(), "an anchor was accepted");
    }

    /// The speaker's record is told of a refused anchor only when the
    /// refusal is the speaker's own: it refused every anchor while it
    /// followed this PC's clock, or while this PC followed its own. A
    /// speaker that announced its own clock whose time signals never came
    /// (a firewall's doing) isn't refusing. The session ends the same way
    /// in every case: retryable, as the first failure.
    #[test]
    fn only_a_speakers_own_refusal_of_every_anchor_is_told() {
        let refused_with = |name: &str, clock| {
            let mut rig = BufferedRig::start_with(
                name,
                scripted_encoder(None),
                7,
                &["400 Bad Request"],
                AnchorRetry::giving_up_after(Duration::from_millis(1500)),
                rig_timeline(clock, None),
            );
            rig.feed(BUFFERED_SPF * 4);
            rig.wait_for_exit();
            let fault = rig.faults.get().unwrap_or_else(|| panic!("{name}: no fault"));
            assert_eq!((fault.code, fault.retryable), ("anchor_failed", true), "{name}: {fault:?}");
            rig.anchor.is_refused()
        };
        assert!(refused_with("Follower anchor test speaker", RigClock::FollowsOurs));
        assert!(refused_with("Own clock anchor test speaker", RigClock::OwnFollowed));
        assert!(!refused_with("Unfollowed clock anchor test speaker", RigClock::OwnUnfollowed));
    }

    /// A session that played clears what was remembered for its speaker,
    /// so "failed again after reconnecting" is only ever said of the
    /// reconnect: fail, play, fail is retryable both times.
    #[test]
    fn a_session_that_played_clears_what_was_remembered() {
        let name = "Played test speaker";
        let fail_at_start = || -> EncoderFactory { Box::new(|| anyhow::bail!("MFStartup: scripted")) };
        let failed = |encoder| {
            let mut rig = BufferedRig::start(name, encoder, 1, &["200 OK"]);
            rig.feed(BUFFERED_SPF * 2);
            rig.wait_for_exit();
            rig.faults.get().expect("a fault")
        };
        assert!(failed(fail_at_start()).retryable, "first failure");
        let mut rig = BufferedRig::start(name, scripted_encoder(None), 1, &["200 OK"]);
        rig.feed(BUFFERED_SPF * 2);
        assert!(rig.packet().is_some(), "the session in between plays");
        rig.stop();
        assert!(rig.faults.get().is_none());
        let again = failed(fail_at_start());
        assert!(again.retryable, "a session played in between: {again:?}");
    }

    /// The audio source going away means the app is replacing or stopping
    /// the session: the sender ends without a fault.
    #[test]
    fn the_source_going_away_ends_the_sender_quietly() {
        let mut rig = BufferedRig::start("Quiet test speaker", scripted_encoder(None), 1, &["200 OK"]);
        rig.feed(BUFFERED_SPF * 2);
        assert!(rig.packet().is_some());
        rig.samples.take();
        rig.wait_for_exit();
        assert!(!rig.dead.load(Ordering::Acquire));
        assert!(rig.faults.get().is_none());
    }

    /// Buffered packets look like an Apple sender's: the marker bit on
    /// every packet with a 23-bit sequence number that runs on past
    /// 0xFFFF, the SSRC naming the format (AAC-LC 44.1 kHz stereo), and
    /// FLUSHBUFFERED's sequence number in the same 23-bit space.
    #[test]
    fn a_zero_flag_anchor_starts_buffered_packets_with_apples_header_and_format_ssrc() {
        let mut rig = BufferedRig::start("Header test speaker", scripted_encoder(None), 65_530, &["200 OK"]);
        rig.feed(BUFFERED_SPF * 12);
        let mut packets = Vec::new();
        for _ in 0..12 {
            packets.push(rig.packet().expect("a packet"));
        }
        rig.stop();
        while let Some(p) = rig.packet() {
            packets.push(p);
        }
        for (i, p) in packets.iter().enumerate() {
            let what = format!("packet {i}: {:02x?}", &p[..12]);
            assert_eq!(p[0], 0x80, "{what}");
            assert_eq!(p[1] & 0x80, 0x80, "marker bit, {what}");
            let seq = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7F_FFFF;
            assert_eq!(seq, 65_530 + i as u32, "{what}");
            assert_eq!(u32::from_be_bytes([p[4], p[5], p[6], p[7]]), 1_000 + (i * BUFFERED_SPF) as u32, "{what}");
            assert_eq!(u32::from_be_bytes([p[8], p[9], p[10], p[11]]), 0x1600_0000, "{what}");
        }
        // FLUSHBUFFERED names the next packet in the same numbering.
        assert_eq!(rig.last_seq.load(Ordering::Acquire), 65_530 + packets.len() as u32);
    }

    /// A bring-up that fails after the event channel is open (here the
    /// receiver refuses the stream SETUP) has stopped that channel's thread
    /// and closed its connection by the time the error is returned,
    /// instead of leaving both behind for every failed attempt.
    #[test]
    fn a_failed_bring_up_closes_what_it_opened_before_returning() {
        use crate::airplay::test_peers::{read_request, reply};
        use std::io::{BufReader, Read};
        let events = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let event_port = events.local_addr().unwrap().port();
        let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_port = control.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (sock, _) = control.accept().unwrap();
            let mut r = BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let mut lines = Vec::new();
            while let Some((line, cseq, _)) = read_request(&mut r) {
                if line.starts_with("SETUP") && !lines.iter().any(|l: &String| l.starts_with("SETUP")) {
                    let mut d = plist::Dictionary::new();
                    d.insert("eventPort".into(), plist::Value::Integer((event_port as u64).into()));
                    let mut body = Vec::new();
                    plist::to_writer_binary(&mut body, &plist::Value::Dictionary(d)).unwrap();
                    reply(&mut w, cseq, "200 OK", &body);
                } else if line.starts_with("SETUP") {
                    reply(&mut w, cseq, "500 Internal Server Error", &[]);
                } else {
                    reply(&mut w, cseq, "200 OK", &[]);
                }
                lines.push(line);
            }
            lines
        });

        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let renderer = AirPlayRenderer {
            friendly_name: "Bring-up test speaker".into(),
            mac_id: "AA".into(),
            ip,
            port: control_port,
            airplay_port: Some(control_port),
            encryption_types: vec![0],
            codecs: vec![0, 1],
            password_protected: false,
            encryption_key_required: false,
            features: None,
            pk: None,
            model: None,
            group: None,
            pair: None,
            raop: Default::default(),
            firmware: None,
        };
        let (_samples, samples_rx) = crossbeam_channel::unbounded();
        let cfg = AirPlay2SessionConfig {
            family: crate::delay::engine::airplay_family(&renderer),
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer,
            local_ip: ip,
            samples_rx,
            initial_volume: None,
            volume_limit: None, initially_muted: false, adopt_volume_up_to: None,
            prefer_realtime: false,
            latency_ms: 2000,
            stored_pairing: None,
            homepod_realtime: true,
            homepod_latency_ms: 200,
            clock_observer: None, preferred_clock: None, buffered_refused_before: false,
        };
        let (audio, control, timing) = (bind_udp(ip).unwrap(), bind_udp(ip).unwrap(), bind_udp(ip).unwrap());
        let sockets = Ap2Sockets {
            control_port: control.local_addr().unwrap().port(),
            timing_port: timing.local_addr().unwrap().port(),
            audio,
            control,
            timing,
        };
        let rtsp = Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5)).unwrap();
        let result = AirPlay2Session::start_paired(cfg, rtsp, [0u8; 32], sockets, BringUpEnv::real());
        assert!(matches!(result, Err(Ap2StartError::Other(_))), "the refused stream SETUP fails the bring-up");

        let (mut event_conn, _) = events.accept().unwrap();
        event_conn.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut b = [0u8; 16];
        assert!(
            matches!(event_conn.read(&mut b), Ok(0)),
            "the event channel was still open after start() returned"
        );
        // The control connection closed with the bring-up too (a paired
        // one sends TEARDOWN first; this test's is unpaired).
        let lines = peer.join().unwrap();
        assert_eq!(lines.len(), 4, "/info, SETUP(timing), RECORD and the refused SETUP(stream): {lines:?}");
    }

    /// A bring-up that fails stops and waits for its threads before it lets
    /// go of its control connections. A receiver that answers the closing
    /// control connection (or its TEARDOWN) by resetting the event channel
    /// is therefore not taken for a session that dropped: no fault, and
    /// nothing for the repeat rule.
    #[test]
    fn a_failed_bring_up_ends_its_threads_before_its_connections() {
        use crate::airplay::test_peers::read_request;
        use std::io::BufReader;
        let events = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let event_port = events.local_addr().unwrap().port();
        let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_port = control.local_addr().unwrap().port();
        let receiver = std::thread::spawn(move || {
            let (ctl, _) = control.accept().unwrap();
            let (event, _) = events.accept().unwrap();
            // Until the sender closes the control connection, then reset
            // the event channel at once.
            let mut r = BufReader::new(ctl);
            while read_request(&mut r).is_some() {}
            socket2::SockRef::from(&event).set_linger(Some(Duration::ZERO)).unwrap();
            drop(event);
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "Order test HomePod".into());
        {
            let mut bring_up = BringUp::new(&stop_flag, &faults);
            let rtsp = Arc::new(Mutex::new(Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5)).unwrap()));
            bring_up.hold(&rtsp);
            bring_up.threads.event =
                spawn_event_channel(ip, event_port, None, stop_flag.clone(), faults.clone(), true, "Order test HomePod".into());
            assert!(bring_up.threads.event.is_some());
            // A later step fails here: everything above is dropped.
        }
        receiver.join().unwrap();
        assert!(faults.get().is_none(), "the bring-up's own teardown was taken for a drop: {:?}", faults.get());
        assert!(!faults.armed());
    }

    /// The NTP wait expires for receivers which never ask. Even then RECORD
    /// precedes the stream SETUP, and stop closes events and sends TEARDOWN.
    #[test]
    fn a_receiver_without_timing_requests_starts_after_a_bounded_wait() {
        use crate::airplay::test_peers::{read_request, reply};
        use std::io::{BufReader, Read};
        let events = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let event_port = events.local_addr().unwrap().port();
        let media = UdpSocket::bind("127.0.0.1:0").unwrap();
        let media_port = media.local_addr().unwrap().port();
        let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_port = control.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (sock, _) = control.accept().unwrap();
            let mut r = BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let mut lines = Vec::new();
            let plist_body = |d: plist::Dictionary| {
                let mut body = Vec::new();
                plist::to_writer_binary(&mut body, &plist::Value::Dictionary(d)).unwrap();
                body
            };
            while let Some((line, cseq, _)) = read_request(&mut r) {
                let setups = lines.iter().filter(|l: &&String| l.starts_with("SETUP")).count();
                let body = match (line.starts_with("SETUP"), setups) {
                    (true, 0) => {
                        let mut d = plist::Dictionary::new();
                        d.insert("eventPort".into(), plist::Value::Integer((event_port as u64).into()));
                        plist_body(d)
                    }
                    (true, _) => {
                        let mut s0 = plist::Dictionary::new();
                        s0.insert("dataPort".into(), plist::Value::Integer((media_port as u64).into()));
                        s0.insert("controlPort".into(), plist::Value::Integer((media_port as u64).into()));
                        let mut d = plist::Dictionary::new();
                        d.insert("streams".into(), plist::Value::Array(vec![plist::Value::Dictionary(s0)]));
                        plist_body(d)
                    }
                    _ => Vec::new(),
                };
                reply(&mut w, cseq, "200 OK", &body);
                lines.push(line);
            }
            lines
        });

        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let renderer = AirPlayRenderer {
            friendly_name: "Session test speaker".into(),
            mac_id: "AA".into(),
            ip,
            port: control_port,
            airplay_port: Some(control_port),
            encryption_types: vec![0],
            codecs: vec![0, 1],
            password_protected: false,
            encryption_key_required: false,
            features: None,
            pk: None,
            model: None,
            group: None,
            pair: None,
            raop: Default::default(),
            firmware: None,
        };
        let (_samples, samples_rx) = crossbeam_channel::unbounded();
        let cfg = AirPlay2SessionConfig {
            family: crate::delay::engine::airplay_family(&renderer),
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer,
            local_ip: ip,
            samples_rx,
            initial_volume: None,
            volume_limit: None, initially_muted: false, adopt_volume_up_to: None,
            prefer_realtime: false,
            latency_ms: 2000,
            stored_pairing: None,
            homepod_realtime: true,
            homepod_latency_ms: 200,
            clock_observer: None, preferred_clock: None, buffered_refused_before: false,
        };
        let (audio, control, timing) = (bind_udp(ip).unwrap(), bind_udp(ip).unwrap(), bind_udp(ip).unwrap());
        let sockets = Ap2Sockets {
            control_port: control.local_addr().unwrap().port(),
            timing_port: timing.local_addr().unwrap().port(),
            audio,
            control,
            timing,
        };
        let rtsp = Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        let session =
            AirPlay2Session::start_paired(cfg, rtsp, [0u8; 32], sockets, BringUpEnv::real()).unwrap_or_else(|e| panic!("{e:#}"));
        assert!((Duration::from_millis(1900)..Duration::from_secs(5)).contains(&start.elapsed()));
        let (mut event_conn, _) = events.accept().unwrap();
        assert!(session.faults.armed(), "a session that came up counts for the repeat rule");
        session.stop();

        event_conn.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut b = [0u8; 16];
        assert!(matches!(event_conn.read(&mut b), Ok(0)), "the event channel was still open after stop()");
        let lines = peer.join().unwrap();
        let methods: Vec<&str> = lines
            .iter()
            .filter(|l| !l.starts_with("POST /feedback"))
            .map(|l| l.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(methods, ["GET", "SETUP", "RECORD", "SETUP", "TEARDOWN"], "{lines:?}");
    }

    /// One general-path session against a scripted receiver that advertises
    /// `features`, brought up and stopped: the request lines and bodies the
    /// receiver got. PTP runs on free ports, never 319/320.
    fn scripted_general_session(
        name: &str,
        features: Option<u64>,
        prefer_realtime: bool,
        aac_encoder: fn() -> Result<()>,
    ) -> Vec<(String, Vec<u8>)> {
        scripted_general_session_with(
            name,
            features,
            prefer_realtime,
            Script::default(),
            aac_encoder,
            aac_encoder_factory_for_tests,
            || {},
            |_| (),
        )
        .0
    }

    /// Where the receiver and the session of [`scripted_general_session_with`]
    /// differ from the usual.
    #[derive(Clone, Copy, Default)]
    struct Script {
        /// An error reply to a buffered stream SETUP (type 103).
        buffered_status: Option<&'static str>,
        /// The receiver answers a buffered stream SETUP with a 200 whose
        /// body isn't a property list.
        garbles_buffered: bool,
        /// The session is told the receiver refused the buffered stream
        /// before.
        buffered_refused_before: bool,
    }

    /// The real factory on Windows would make a real encoder; tests want a
    /// platform-independent one that works.
    fn aac_encoder_factory_for_tests() -> EncoderFactory {
        scripted_encoder(None)
    }

    /// [`scripted_general_session`] with the buffered sender's encoder
    /// chosen, and `inspect` run on the session before it is stopped.
    #[allow(clippy::too_many_arguments)]
    fn scripted_general_session_with<T>(
        name: &str,
        features: Option<u64>,
        prefer_realtime: bool,
        script: Script,
        aac_encoder: fn() -> Result<()>,
        buffered_encoder: fn() -> EncoderFactory,
        after_sender_spawn: fn(),
        inspect: impl FnOnce(&AirPlay2Session) -> T,
    ) -> (Vec<(String, Vec<u8>)>, T) {
        use crate::airplay::test_peers::{read_request, reply};
        use std::io::BufReader;
        let free_udp = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (a, b, c, d) = (free_udp(), free_udp(), free_udp(), free_udp());
        let port = |s: &UdpSocket| s.local_addr().unwrap().port();
        let ptp_ports = PtpPorts { local_event: port(&a), local_general: port(&b), peer_event: port(&c), peer_general: port(&d) };
        drop((a, b, c, d));

        let events = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let event_port = events.local_addr().unwrap().port();
        let buffered_data = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let buffered_port = buffered_data.local_addr().unwrap().port();
        let media = UdpSocket::bind("127.0.0.1:0").unwrap();
        let media_port = media.local_addr().unwrap().port();
        let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_port = control.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (sock, _) = control.accept().unwrap();
            let mut r = BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let mut seen: Vec<(String, Vec<u8>)> = Vec::new();
            let plist_body = |d: plist::Dictionary| {
                let mut body = Vec::new();
                plist::to_writer_binary(&mut body, &plist::Value::Dictionary(d)).unwrap();
                body
            };
            while let Some((line, cseq, body)) = read_request(&mut r) {
                let setups = seen.iter().filter(|(l, _)| l.starts_with("SETUP")).count();
                let mut status = "200 OK";
                let answer = match (line.starts_with("SETUP"), setups) {
                    (true, 0) => {
                        let mut d = plist::Dictionary::new();
                        d.insert("eventPort".into(), plist::Value::Integer((event_port as u64).into()));
                        plist_body(d)
                    }
                    (true, _) => {
                        let buffered = stream_setup(&body).get("type").and_then(|v| v.as_unsigned_integer()) == Some(0x67);
                        if let Some(reply) = script.buffered_status.filter(|_| buffered) {
                            status = reply;
                        }
                        let data = if buffered { buffered_port } else { media_port };
                        let mut s0 = plist::Dictionary::new();
                        s0.insert("dataPort".into(), plist::Value::Integer((data as u64).into()));
                        s0.insert("controlPort".into(), plist::Value::Integer((media_port as u64).into()));
                        let mut d = plist::Dictionary::new();
                        d.insert("streams".into(), plist::Value::Array(vec![plist::Value::Dictionary(s0)]));
                        if buffered && script.garbles_buffered {
                            b"streams: none".to_vec()
                        } else {
                            plist_body(d)
                        }
                    }
                    _ => Vec::new(),
                };
                reply(&mut w, cseq, status, if status == "200 OK" { &answer } else { &[] });
                seen.push((line, body));
            }
            seen
        });

        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let renderer = AirPlayRenderer {
            friendly_name: name.into(),
            // Faults are remembered per receiver id: one per test speaker.
            mac_id: name.into(),
            ip,
            port: control_port,
            airplay_port: Some(control_port),
            encryption_types: vec![0],
            codecs: vec![0, 1],
            password_protected: false,
            encryption_key_required: false,
            features,
            pk: None,
            model: None,
            group: None,
            pair: None,
            raop: Default::default(),
            firmware: None,
        };
        let (_samples, samples_rx) = crossbeam_channel::unbounded();
        let cfg = AirPlay2SessionConfig {
            family: crate::delay::engine::airplay_family(&renderer),
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer,
            local_ip: ip,
            samples_rx,
            initial_volume: None,
            volume_limit: None, initially_muted: false, adopt_volume_up_to: None,
            prefer_realtime,
            latency_ms: 2000,
            stored_pairing: None,
            homepod_realtime: true,
            homepod_latency_ms: 200,
            clock_observer: None, preferred_clock: None, buffered_refused_before: script.buffered_refused_before,
        };
        let (audio, control, timing) = (bind_udp(ip).unwrap(), bind_udp(ip).unwrap(), bind_udp(ip).unwrap());
        // The same reported ports in every run, so stream SETUPs compare.
        let sockets = Ap2Sockets { control_port: 50_000, timing_port: 50_001, audio, control, timing };
        let rtsp = Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5)).unwrap();
        let env = BringUpEnv { ptp_ports, aac_encoder, buffered_encoder, after_sender_spawn };
        let session = AirPlay2Session::start_paired(cfg, rtsp, [0u8; 32], sockets, env).unwrap_or_else(|e| panic!("{e:#}"));
        let seen = inspect(&session);
        drop(events);
        session.stop();
        drop((buffered_data, media));
        (peer.join().unwrap(), seen)
    }

    /// `streams[0]` of a stream SETUP body.
    fn stream_setup(body: &[u8]) -> plist::Dictionary {
        let v = plist::Value::from_reader(std::io::Cursor::new(body)).unwrap();
        let streams = v.as_dictionary().unwrap().get("streams").unwrap().as_array().unwrap();
        streams[0].as_dictionary().unwrap().clone()
    }

    /// An encoder that fails as soon as the buffered sender's thread starts,
    /// while the bring-up is still finishing, counts for the repeat rule:
    /// the reconnect that fails the same way before playing is final.
    #[test]
    fn an_encoder_that_fails_as_the_sender_starts_is_remembered() {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        let available: fn() -> Result<()> = || Ok(());
        let failing: fn() -> EncoderFactory = || Box::new(|| anyhow::bail!("CoCreateInstance: scripted"));
        let fault_of = |s: &AirPlay2Session| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !s.is_dead() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            s.fault()
        };
        for round in [1, 2] {
            let (_, fault) = scripted_general_session_with(
                "Early encoder test speaker",
                Some(FEAT_PTP | FEAT_BUFFERED_AUDIO),
                false,
                Script::default(),
                available,
                failing,
                // The end of the bring-up comes after the sender's failure.
                || std::thread::sleep(Duration::from_millis(200)),
                fault_of,
            );
            let fault = fault.unwrap_or_else(|| panic!("round {round}: no fault"));
            assert_eq!((fault.code, fault.retryable), ("encoder_failed", round == 1), "round {round}");
        }
    }

    /// A receiver that takes the buffered stream gets the realtime one when
    /// Windows' AAC encoder can't be made (a Windows N edition without the
    /// Media Feature Pack): the same requests, and the same stream SETUP a
    /// session sends when the person chose realtime. With the encoder, it
    /// gets buffered AAC as before.
    #[test]
    fn without_the_aac_encoder_a_buffered_receiver_gets_the_realtime_stream() {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        let buffered_receiver = Some(FEAT_PTP | FEAT_BUFFERED_AUDIO);
        let available: fn() -> Result<()> = || Ok(());
        let unavailable: fn() -> Result<()> = || anyhow::bail!("Media Foundation is not installed on this PC");
        let chosen = scripted_general_session("Realtime chosen test speaker", buffered_receiver, true, available);
        let missing = scripted_general_session("No encoder test speaker", buffered_receiver, false, unavailable);
        let with_aac = scripted_general_session("Encoder test speaker 2", buffered_receiver, false, available);

        let methods = |seen: &[(String, Vec<u8>)]| -> Vec<String> {
            seen.iter()
                .filter(|(l, _)| !l.starts_with("POST /feedback"))
                .map(|(l, _)| l.split_whitespace().next().unwrap_or("").to_string())
                .collect()
        };
        assert_eq!(methods(&chosen), ["GET", "SETUP", "RECORD", "SETUP", "SETPEERS", "TEARDOWN"]);
        assert_eq!(methods(&missing), methods(&chosen));
        // The stream SETUP, apart from streamConnectionID: the connection's
        // own random RTSP session id, different in any two sessions.
        let stream = |seen: &[(String, Vec<u8>)]| {
            let mut d = stream_setup(&seen.iter().filter(|(line, _)| line.starts_with("SETUP ")).nth(1).unwrap().1);
            d.remove("streamConnectionID");
            d
        };
        assert_eq!(stream(&missing), stream(&chosen));
        assert_eq!(stream(&chosen).get("type").and_then(|v| v.as_unsigned_integer()), Some(0x60));

        let aac = stream(&with_aac);
        let field = |k: &str| aac.get(k).and_then(|v| v.as_unsigned_integer());
        assert_eq!((field("type"), field("ct"), field("spf"), field("audioFormat")), (Some(0x67), Some(4), Some(1024), Some(0x40_0000)));
    }

    /// A receiver that refuses the buffered stream's SETUP gets the realtime
    /// stream in the same session, as the one a person who chose realtime
    /// gets at the same delay, and the session's evidence says the buffered
    /// stream was refused, for the speaker's record. A receiver whose record
    /// says so gets that realtime stream at once: no buffered SETUP is sent.
    #[test]
    fn only_mode_refusals_are_remembered_for_setup_or_anchor() {
        for status in [408, 425, 429, 453, 500, 502, 503, 504] { assert!(!rejects_buffered_mode(status)); }
        for status in [415, 451, 461, 501] { assert!(rejects_buffered_mode(status)); }
    }

    #[test]
    fn a_refused_buffered_stream_is_told_and_not_offered_again() {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        use crate::airplay::evidence::BufferedRefusal;
        let buffered_receiver = Some(FEAT_PTP | FEAT_BUFFERED_AUDIO);
        let available: fn() -> Result<()> = || Ok(());
        let session = |name, script| {
            scripted_general_session_with(name, buffered_receiver, false, script, available, aac_encoder_factory_for_tests, || {}, |s| {
                s.evidence_probe().read()
            })
        };
        let stream_types = |seen: &[(String, Vec<u8>)]| -> Vec<u64> {
            seen.iter()
                .filter(|(l, _)| l.starts_with("SETUP"))
                .skip(1)
                .filter_map(|(_, b)| stream_setup(b).get("type").and_then(|v| v.as_unsigned_integer()))
                .collect()
        };
        let realtime_setup = |body: &[u8]| {
            let mut d = stream_setup(body);
            d.remove("streamConnectionID");
            d
        };
        let chosen = scripted_general_session("Realtime chosen test speaker 2", buffered_receiver, true, available);

        let (refused, evidence) = session("Refusing test speaker", Script { buffered_status: Some("400 Bad Request"), ..Script::default() });
        assert_eq!(stream_types(&refused), [0x67, 0x60]);
        assert_eq!((evidence.way, evidence.buffered_refused), (AirPlayWay::AIRPLAY2_REALTIME, Some(BufferedRefusal::Setup)));
        let refused_realtime = refused.iter().filter(|(l, _)| l.starts_with("SETUP")).nth(2).unwrap();
        assert_eq!(realtime_setup(&refused_realtime.1), realtime_setup(&chosen.iter().filter(|(line, _)| line.starts_with("SETUP ")).nth(1).unwrap().1));

        let (told, evidence) = session("Refused before test speaker", Script { buffered_refused_before: true, ..Script::default() });
        assert_eq!(stream_types(&told), [0x60], "the buffered stream was offered again");
        assert_eq!((evidence.way, evidence.buffered_refused), (AirPlayWay::AIRPLAY2_REALTIME, None));
        assert_eq!(realtime_setup(&told.iter().filter(|(line, _)| line.starts_with("SETUP ")).nth(1).unwrap().1), realtime_setup(&chosen.iter().filter(|(line, _)| line.starts_with("SETUP ")).nth(1).unwrap().1));

        let (taken, evidence) = session("Taking test speaker", Script::default());
        assert_eq!(stream_types(&taken), [0x67]);
        assert_eq!((evidence.way, evidence.buffered_refused), (AirPlayWay::AIRPLAY2_BUFFERED, None));
    }

    pub(crate) fn evidence_after_a_temporary_buffered_setup_failure() -> EvidenceProbe {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        let (seen, evidence) = scripted_general_session_with(
            "Temporarily unavailable", Some(FEAT_PTP | FEAT_BUFFERED_AUDIO), false,
            Script { buffered_status: Some("503 Service Unavailable"), ..Script::default() },
            || Ok(()), aac_encoder_factory_for_tests, || {}, |s| s.evidence_probe(),
        );
        let types: Vec<_> = seen.iter().filter(|(l, _)| l.starts_with("SETUP")).skip(1)
            .filter_map(|(_, b)| stream_setup(b).get("type")?.as_unsigned_integer()).collect();
        assert_eq!(types, [103, 96]);
        evidence
    }

    /// A buffered SETUP that fails without a refusal (here a 200 whose body
    /// can't be read) still goes on with the realtime stream in the same
    /// session, but says nothing about the receiver: its evidence tells of
    /// no refused buffered stream, so its record keeps offering it.
    #[test]
    fn a_buffered_setup_that_fails_without_a_refusal_is_not_told() {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        let available: fn() -> Result<()> = || Ok(());
        let (seen, evidence) = scripted_general_session_with(
            "Garbling test speaker",
            Some(FEAT_PTP | FEAT_BUFFERED_AUDIO),
            false,
            Script { garbles_buffered: true, ..Script::default() },
            available,
            aac_encoder_factory_for_tests,
            || {},
            |s| s.evidence_probe().read(),
        );
        let types: Vec<u64> = seen
            .iter()
            .filter(|(l, _)| l.starts_with("SETUP"))
            .skip(1)
            .filter_map(|(_, b)| stream_setup(b).get("type").and_then(|v| v.as_unsigned_integer()))
            .collect();
        assert_eq!(types, [0x67, 0x60]);
        assert_eq!((evidence.way, evidence.buffered_refused), (AirPlayWay::AIRPLAY2_REALTIME, None));
    }

    /// Which bring-up a session gets: the HomePod realtime profile for a
    /// stereo pair and for a HomePod on its default setting, as before; and
    /// now also for a HomePod set to the buffered stream when Windows' AAC
    /// encoder can't be made, instead of the general realtime path.
    #[test]
    fn a_homepod_without_the_aac_encoder_gets_the_homepod_profile() {
        use crate::airplay::discovery::{FEAT_BUFFERED_AUDIO, FEAT_PTP};
        let renderer = |model: &str| AirPlayRenderer {
            friendly_name: "Route test".into(),
            mac_id: "AA".into(),
            ip: "10.0.0.2".parse().unwrap(),
            port: 7000,
            airplay_port: Some(7000),
            encryption_types: vec![0],
            codecs: vec![0, 1],
            password_protected: false,
            encryption_key_required: false,
            features: Some(FEAT_PTP | FEAT_BUFFERED_AUDIO),
            pk: None,
            model: Some(model.into()),
            group: None,
            pair: None,
            raop: Default::default(),
            firmware: None,
        };
        let cfg = |model: &str, homepod_realtime: bool, prefer_realtime: bool| AirPlay2SessionConfig {
            family: crate::delay::engine::airplay_family(&renderer(model)),
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer: renderer(model),
            local_ip: "10.0.0.1".parse().unwrap(),
            samples_rx: crossbeam_channel::unbounded().1,
            initial_volume: None,
            volume_limit: None, initially_muted: false, adopt_volume_up_to: None,
            prefer_realtime,
            latency_ms: 2000,
            stored_pairing: None,
            homepod_realtime,
            homepod_latency_ms: 200,
            clock_observer: None, preferred_clock: None, buffered_refused_before: false,
        };
        let available: fn() -> Result<()> = || Ok(());
        let missing: fn() -> Result<()> = || anyhow::bail!("Media Foundation could not be loaded");
        use BringUpRoute::*;
        for (cfg, probe, want) in [
            (cfg("AudioAccessory5,1", true, false), missing, HomePodRealtime),
            (cfg("AudioAccessory5,1", false, false), missing, HomePodRealtime),
            (cfg("AudioAccessory5,1", false, false), available, General),
            (cfg("AudioAccessory5,1", false, true), missing, General),
            (cfg("Sonos-Five", false, false), missing, General),
        ] {
            let what = format!("{:?} homepod_realtime={} prefer_realtime={}", cfg.renderer.model, cfg.homepod_realtime, cfg.prefer_realtime);
            assert_eq!(bring_up_route(&cfg, probe), want, "{what}");
        }
    }

    #[test]
    fn buffered_framing_length_includes_itself() {
        let pkt = [0xAAu8; 10];
        let framed = frame_buffered_packet(&pkt);
        assert_eq!(framed.len(), 12);
        // Receiver reads 2-byte BE length, then len-2 more bytes.
        assert_eq!(u16::from_be_bytes([framed[0], framed[1]]), 12);
        assert_eq!(&framed[2..], &pkt);
    }

    #[test]
    fn resend_across_seq_wrap_replays_original_nonce() {
        // Packets recorded across a 16-bit seq wrap are fetched back
        // byte-for-byte: a retransmission carries the nonce the packet was
        // first sealed with and never consumes a fresh one.
        use crate::airplay::ap2_resend::{History, Lookup};
        let mut sealer = AudioSealer::new(&[5u8; 32], 65_530);
        let mut history = History::new(512);
        let slot = Instant::now();
        let mut originals = Vec::new();
        let mut seq: u16 = 65_530;
        for i in 0..12u32 {
            let header = ap2_rtp_header(seq, 0xFFFF_F000u32.wrapping_add(i * 352), 0xABCD, i == 0);
            let mut packet = header.to_vec();
            packet.extend_from_slice(&sealer.seal(&header, &[i as u8; 16]));
            history.record(seq, packet.clone().into(), slot, Duration::from_secs(2));
            originals.push((seq, packet));
            seq = seq.wrapping_add(1);
        }
        let after = sealer.next_counter();
        for (i, (seq, packet)) in originals.iter().enumerate() {
            let Lookup::Hit(got) = history.lookup(*seq, slot) else { panic!("seq {seq} not resendable") };
            assert_eq!(&got[..], &packet[..]);
            assert_eq!(&got[got.len() - 8..], &(65_530 + i as u64).to_le_bytes());
        }
        assert_eq!(sealer.next_counter(), after);
    }

    /// Windows refuses to start a program whose load-time imports are
    /// missing, and N editions have no Media Foundation unless the Media
    /// Feature Pack is installed. A Media Foundation function called through
    /// the `windows` crate is linked as such an import, so the AAC encoder
    /// must find them at run time instead. This guards the source: every
    /// name taken from `windows::Win32::Media::MediaFoundation` must be an
    /// interface, constant or type, never a function.
    #[test]
    fn media_foundation_functions_are_never_linked() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        /// Interfaces start with `IMF`; constants, GUIDs and structs carry an
        /// underscore or are all capitals. Functions are the rest.
        fn function_shaped(name: &str) -> bool {
            !name.starts_with("IMF") && !name.contains('_') && name.chars().any(|c| c.is_ascii_lowercase())
        }
        let mut files = Vec::new();
        rust_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 20, "found only {} source files", files.len());
        let mut bad = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            let code: String = text.lines().map(|l| l.split("//").next().unwrap_or("")).collect::<Vec<_>>().join("\n");
            let mut rest = code.as_str();
            while let Some(at) = rest.find("MediaFoundation") {
                rest = &rest[at + "MediaFoundation".len()..];
                let after = rest.trim_start();
                let Some(path) = after.strip_prefix("::") else {
                    // `MediaFoundation as m` or a bare module import would
                    // hide the names used through it.
                    if after.starts_with("as ") || after.starts_with(';') || after.starts_with(',') {
                        bad.push(format!("{}: imports the module itself", file.display()));
                    }
                    continue;
                };
                let path = path.trim_start();
                let names: Vec<&str> = if let Some(group) = path.strip_prefix('{') {
                    let end = group.find('}').unwrap_or(group.len());
                    group[..end].split(',').map(|n| n.split_whitespace().next().unwrap_or("")).collect()
                } else {
                    vec![path.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '*')).next().unwrap_or("")]
                };
                for name in names.into_iter().filter(|n| !n.is_empty()) {
                    if name == "*" || name == "self" || function_shaped(name) {
                        bad.push(format!("{}: {name}", file.display()));
                    }
                }
            }
        }
        assert!(
            bad.is_empty(),
            "Media Foundation functions linked at load time: look them up at run time, as aac_mf.rs \
             does (if one of these is a type, not a function, teach `function_shaped` about it): {bad:#?}"
        );
    }

    #[test]
    fn buffered_header_holds_a_23_bit_sequence_number() {
        assert_eq!(
            buffered_rtp_header(0x12_3456, 0xAABB_CCDD, 0x1600_0000),
            [0x80, 0x92, 0x34, 0x56, 0xAA, 0xBB, 0xCC, 0xDD, 0x16, 0x00, 0x00, 0x00]
        );
        assert_eq!(buffered_rtp_header(0x7F_FFFF, 0, 0)[..4], [0x80, 0xFF, 0xFF, 0xFF]);
        assert_eq!(buffered_rtp_header(0, 0, 0)[..4], [0x80, 0x80, 0x00, 0x00]);
        assert_eq!((0x7F_FFFFu32 + 1) & BUFFERED_SEQ_MASK, 0);
    }

    #[test]
    fn ap2_header_layout() {
        let h = ap2_rtp_header(0x1234, 0xAABBCCDD, 0x01020304, true);
        assert_eq!(h[0], 0x80);
        assert_eq!(h[1], 0xE0); // marker + 0x60
        assert_eq!(&h[2..4], &[0x12, 0x34]);
        assert_eq!(&h[4..8], &[0xAA, 0xBB, 0xCC, 0xDD]);
        let h2 = ap2_rtp_header(1, 2, 3, false);
        assert_eq!(h2[1], 0x60); // no marker
    }

    // -----------------------------------------------------------------------
    // The general realtime stream against a scripted receiver that reads it
    // -----------------------------------------------------------------------

    /// What the scripted receiver of [`GeneralRig`] is like.
    struct GeneralRx {
        target_ms: u32,
        render_ms: Option<u32>,
        name: &'static str,
        features: Option<u64>,
        /// Its `cn`.
        codecs: Vec<u8>,
        /// It asks this PC for the time while its session SETUP is in
        /// flight, and answers that SETUP once it has the time (or has
        /// waited 1.5 s for it).
        asks_time_during_setup: bool,
        asks_time_before_connect: bool,
        /// Delay the timing probe until after RECORD; reject a premature stream SETUP.
        rejects_early_setup: bool,
        refuses_feedback: bool,
        refused_limit: Option<Arc<AtomicBool>>,
        volume_db: Option<f64>,
        app_volume: Option<u32>,
        initially_muted: bool,
        volume_limit: Option<u32>,
        adopt_up_to: Option<u32>,
        /// The event keys a pairing would have left the session.
        event_ciphers: Option<(ChannelCipher, ChannelCipher)>,
    }

    impl GeneralRx {
        fn named(name: &'static str) -> Self {
            Self { name, target_ms: 2000, render_ms: None, features: None, codecs: vec![0, 1], asks_time_during_setup: false, asks_time_before_connect: false, rejects_early_setup: false,
                refuses_feedback: false, refused_limit: None, volume_db: None, app_volume: None, initially_muted: false, volume_limit: None, adopt_up_to: None, event_ciphers: None }
        }
    }

    /// A general-path session (pairing skipped, the audio key all zeros)
    /// against a scripted receiver that answers every request 200 and takes
    /// the stream on one UDP socket, `media`, as its data and control port
    /// alike: the test reads the audio and the sync packets there. PTP runs
    /// on free ports, never 319/320.
    struct GeneralRig {
        session: Option<AirPlay2Session>,
        samples: crossbeam_channel::Sender<PcmFrame>,
        media: UdpSocket,
        events: std::net::TcpListener,
        receiver: Option<JoinHandle<Vec<(String, Vec<u8>)>>>,
        /// Whether the timing exchange finished before the receiver needed it.
        timing_answered: Arc<AtomicBool>,
    }

    impl GeneralRig {
        fn start(rx: GeneralRx) -> Self {
            Self::try_start(rx).unwrap_or_else(|e| panic!("{e:#}"))
        }

        fn try_start(rx: GeneralRx) -> std::result::Result<Self, Ap2StartError> {
            use crate::airplay::test_peers::{read_request, reply};
            use std::io::BufReader;
            let free_udp = || UdpSocket::bind("127.0.0.1:0").unwrap();
            let (a, b, c, d) = (free_udp(), free_udp(), free_udp(), free_udp());
            let port = |s: &UdpSocket| s.local_addr().unwrap().port();
            let ptp_ports = PtpPorts { local_event: port(&a), local_general: port(&b), peer_event: port(&c), peer_general: port(&d) };
            drop((a, b, c, d));

            let events = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let event_port = events.local_addr().unwrap().port();
            let media = UdpSocket::bind("127.0.0.1:0").unwrap();
            media.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let media_port = media.local_addr().unwrap().port();
            let control = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let control_port = control.local_addr().unwrap().port();
            let timing_answered = Arc::new(AtomicBool::new(false));
            let answered = timing_answered.clone();
            let asks_time = rx.asks_time_during_setup;
            let pcm_only = rx.codecs.as_slice() == [0];
            let receiver = std::thread::spawn(move || {
                let (sock, _) = control.accept().unwrap();
                let mut r = BufReader::new(sock.try_clone().unwrap());
                let mut w = sock;
                let mut seen: Vec<(String, Vec<u8>)> = Vec::new();
                let plist_body = |d: plist::Dictionary| {
                    let mut body = Vec::new();
                    plist::to_writer_binary(&mut body, &plist::Value::Dictionary(d)).unwrap();
                    body
                };
                while let Some((line, cseq, body)) = read_request(&mut r) {
                    let setups = seen.iter().filter(|(l, _)| l.starts_with("SETUP")).count();
                    let mut status = "200 OK";
                    let answer = match (line.starts_with("SETUP"), setups) {
                        (true, 0) => {
                            if asks_time {
                                answered.store(timing_port_of(&body).is_some_and(asks_for_the_time), Ordering::Release);
                            }
                            let mut d = plist::Dictionary::new();
                            d.insert("eventPort".into(), plist::Value::Integer((event_port as u64).into()));
                            plist_body(d)
                        }
                        (true, _) => {
                            if !seen.iter().any(|(l,b)| l.starts_with("RECORD ") && b.is_empty())
                                || (rx.rejects_early_setup && !answered.load(Ordering::Acquire)) {
                                status = "400 Bad Request";
                            } else if pcm_only {
                                let stream = stream_setup(&body);
                                let field = |key: &str| stream.get(key).and_then(|v| v.as_unsigned_integer());
                                if (field("type"), field("ct"), field("audioFormat")) != (Some(96), Some(1), Some(0x800)) {
                                    status = "415 Unsupported Media Type";
                                }
                            }
                            let mut s0 = plist::Dictionary::new();
                            if let Some(ms) = rx.render_ms {
                                s0.insert("arrivalToRenderLatencyMs".into(), ms.into());
                            }
                            s0.insert("dataPort".into(), plist::Value::Integer((media_port as u64).into()));
                            s0.insert("controlPort".into(), plist::Value::Integer((media_port as u64).into()));
                            let mut d = plist::Dictionary::new();
                            d.insert("streams".into(), plist::Value::Array(vec![plist::Value::Dictionary(s0)]));
                            plist_body(d)
                        }
                        _ if line.starts_with("GET /info ") => {
                            let mut info = plist::Dictionary::new();
                            if let Some(db) = rx.volume_db { info.insert("initialVolume".into(), db.into()); }
                            plist_body(info)
                        }
                        _ if line.starts_with("SET_PARAMETER ") && rx.refused_limit.is_some() => {
                            let expected = format!("volume: {:.6}\r\n", volume_pct_to_raop_db(15));
                            if body == expected.as_bytes() {
                                rx.refused_limit.as_ref().unwrap().store(true, Ordering::Release);
                            }
                            status = "500 Refused";
                            Vec::new()
                        }
                        _ if line.starts_with("FLUSH ") || (rx.refuses_feedback && line.starts_with("POST /feedback ")) => {
                            status = "501 Not Implemented";
                            Vec::new()
                        }
                        _ => Vec::new(),
                    };
                    reply(&mut w, cseq, status, &answer);
                    if rx.rejects_early_setup && line.starts_with("RECORD ") {
                        // A pending RTSP request would have overtaken the timing exchange.
                        w.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
                        let early = !r.buffer().is_empty() || w.peek(&mut [0]).is_ok();
                        w.set_read_timeout(None).unwrap();
                        let (_, setup) = seen.iter().find(|(line, _)| line.starts_with("SETUP ")).unwrap();
                        let port = timing_port_of(setup).unwrap();
                        answered.store(asks_for_the_time(port) && !early, Ordering::Release);
                    }
                    seen.push((line, body));
                }
                seen
            });

            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let renderer = AirPlayRenderer {
                friendly_name: rx.name.into(),
                // Faults are remembered per receiver id: one per test speaker.
                mac_id: rx.name.into(),
                ip,
                port: control_port,
                airplay_port: Some(control_port),
                encryption_types: vec![0],
                codecs: rx.codecs,
                password_protected: false,
                encryption_key_required: false,
                features: rx.features,
                pk: None,
                model: None,
                group: None,
                pair: None,
                raop: Default::default(),
                firmware: None,
            };
            let (samples, samples_rx) = crossbeam_channel::unbounded();
            let cfg = AirPlay2SessionConfig {
                family: crate::delay::engine::airplay_family(&renderer),
                loss_history: Default::default(),
                legacy_sync_depth: false,
            prior_need_ms: None,
                renderer,
                local_ip: ip,
                samples_rx,
                initial_volume: rx.app_volume,
                volume_limit: rx.volume_limit, initially_muted: rx.initially_muted, adopt_volume_up_to: rx.adopt_up_to,
                prefer_realtime: false,
                latency_ms: rx.target_ms,
                stored_pairing: None,
                homepod_realtime: true,
                homepod_latency_ms: 200,
                clock_observer: None, preferred_clock: None, buffered_refused_before: false,
            };
            let (audio, control_socket, timing) = (bind_udp(ip).unwrap(), bind_udp(ip).unwrap(), bind_udp(ip).unwrap());
            let sockets = Ap2Sockets {
                control_port: control_socket.local_addr().unwrap().port(),
                timing_port: timing.local_addr().unwrap().port(),
                audio,
                control: control_socket,
                timing,
            };
            let timing_port = sockets.timing_port;
            let env = BringUpEnv {
                ptp_ports,
                aac_encoder: || Ok(()),
                buffered_encoder: aac_encoder_factory_for_tests,
                after_sender_spawn: || {},
            };
            let session = AirPlay2Session::start_general(cfg, sockets, env, |_| {
                if rx.asks_time_before_connect {
                    assert!(asks_for_the_time(timing_port), "the NTP responder must already be running");
                }
                let mut rtsp = Ap2Rtsp::connect(ip, control_port, ip, Duration::from_secs(5))?;
                if let Some(ciphers) = rx.event_ciphers {
                    rtsp.set_event_ciphers(ciphers);
                }
                Ok((rtsp, [0; 32]))
            })?;
            Ok(Self { session: Some(session), samples, media, events, receiver: Some(receiver), timing_answered })
        }

        fn session(&self) -> &AirPlay2Session {
            self.session.as_ref().unwrap()
        }

        /// The next datagram on `media`, or None after 5 s without one.
        fn next_datagram(&self) -> Option<Vec<u8>> {
            let mut buf = [0u8; 2048];
            let n = self.media.recv(&mut buf).ok()?;
            Some(buf[..n].to_vec())
        }

        /// Stop the session; the requests the receiver got (lines and
        /// bodies).
        fn stop(mut self) -> Vec<(String, Vec<u8>)> {
            self.session.take().unwrap().stop();
            self.receiver.take().unwrap().join().unwrap()
        }
    }

    #[test]
    fn homepod_pair_requires_one_identity_early_record_and_alac_media() {
        exercise_pair(false, false);
    }

    #[test]
    fn a_new_arrival_report_repins_both_members_before_first_audio() {
        exercise_pair(true, false);
    }

    #[test]
    fn a_following_pair_gets_its_member_list_at_record() {
        exercise_pair(false, true);
    }

    fn exercise_pair(repin: bool, follow_first: bool) {
        use crate::airplay::discovery::{StereoPair, FEAT_PTP};
        use crate::airplay::test_peers::{read_request_headers, reply};
        use std::io::{BufReader, Cursor};
        use std::net::TcpListener;
        use plist::{Dictionary, Value};

        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let ptp_ports = {
            let event = UdpSocket::bind((ip, 0)).unwrap();
            let general = UdpSocket::bind((ip, 0)).unwrap();
            PtpPorts { local_event: event.local_addr().unwrap().port(), local_general: general.local_addr().unwrap().port(),
                peer_event: 9, peer_general: 9 }
        };
        let tsid = "24cfc7d4-3218-49d1-b414-d6ca4804680a";
        let mut members = Vec::new();
        let mut receivers = Vec::new();
        let mut sockets = Vec::new();
        for (name, host) in [("Left", "127.0.0.2"), ("Right", "127.0.0.3")] {
            let remote: IpAddr = host.parse().unwrap();
            let control = TcpListener::bind((remote, 0)).unwrap();
            let port = control.local_addr().unwrap().port();
            let events = TcpListener::bind((remote, 0)).unwrap();
            let event_port = events.local_addr().unwrap().port();
            let media = UdpSocket::bind((remote, 0)).unwrap();
            media.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let media_port = media.local_addr().unwrap().port();
            sockets.push(media);
            members.push(AirPlayRenderer {
                friendly_name: name.into(), mac_id: name.into(), ip: remote, port, airplay_port: Some(port),
                encryption_types: vec![0], codecs: vec![0, 1], password_protected: false, encryption_key_required: false,
                features: Some(FEAT_PTP), pk: None, model: Some("AudioAccessory5,1".into()), group: None, pair: None,
                raop: Default::default(), firmware: None,
            });
            receivers.push(std::thread::spawn(move || {
                let accept_session = |second: bool, following: bool| {
                    let (mut sock, _) = control.accept().unwrap();
                    let mut reader = BufReader::new(sock.try_clone().unwrap());
                    let mut identity = None;
                    let mut event_connection = None;
                    let mut recorded = false;
                    let mut pc_clock = None;
                    let mut stream_received = false;
                    let mut peers_received = false;
                    let mut flushed = false;
                    let mut volume_writes = Vec::new();
                    let mut opener = true;
                    while let Some((line, seq, headers, body)) = read_request_headers(&mut reader) {
                        let mut dict = Dictionary::new();
                        let mut status = "200 OK";
                        match line.split_whitespace().next().unwrap() {
                            "GET" if opener => {
                                dict.insert("initialVolume".into(), (-6.0).into());
                                opener = false;
                            }
                            "SETUP" if identity.is_none() => {
                                let session = Value::from_reader(Cursor::new(body)).unwrap().into_dictionary().unwrap();
                                assert_eq!(session["groupUUID"].as_string(), Some(tsid));
                                assert_eq!(session["senderSupportsRelay"].as_boolean(), Some(true));
                                assert_eq!(session["groupContainsGroupLeader"].as_boolean(), Some(false));
                                assert_eq!(session["macAddress"], session["deviceID"]);
                                pc_clock = session["timingPeerInfo"].as_dictionary().unwrap()["ClockID"].as_unsigned_integer();
                                let id = if name == "Left" { 41 } else { 73 };
                                dict.insert("timingPeerInfo".into(), Value::Dictionary(crate::airplay::ap2_rtsp::timing_peer(remote, name, id)));
                                identity = Some((session["deviceID"].clone(), session["sessionUUID"].clone()));
                                dict.insert("eventPort".into(), event_port.into());
                            }
                            "RECORD" => {
                                assert!(body.is_empty() && !headers.iter().any(|(k, _)| k == "rtp-info"));
                                // The connection must already be in the accept queue.
                                events.set_nonblocking(true).unwrap();
                                event_connection = Some(events.accept().expect("event channel before RECORD"));
                                recorded = true;
                            }
                            "SETPEERS" => {
                                assert!(following && recorded && !stream_received);
                                let peers = Value::from_reader(Cursor::new(body)).unwrap().into_array().unwrap();
                                assert_eq!(peers, ["127.0.0.2", "127.0.0.3", "127.0.0.1"].map(|s| Value::String(s.into())));
                                peers_received = true;
                            }
                            "SETPEERSX" => {
                                assert!(!following && recorded && stream_received);
                                assert!(headers.iter().any(|(k,v)| k == "content-type" && v == "application/x-apple-binary-plist"));
                                let peers = Value::from_reader(Cursor::new(body)).unwrap().into_array().unwrap();
                                assert_eq!(peers.len(), 3);
                                for ((entry, id), host) in peers.iter().zip([41,73,pc_clock.unwrap()]).zip(["127.0.0.2", "127.0.0.3", "127.0.0.1"]) {
                                    let peer = entry.as_dictionary().unwrap();
                                    assert_eq!(peer["ClockID"].as_unsigned_integer(), Some(id));
                                    assert_eq!(peer["Addresses"].as_array().unwrap()[0].as_string(), Some(host));
                                    assert!(peer["ID"].as_string().is_some());
                                    assert_eq!(peer["SupportsClockPortMatchingOverride"].as_boolean(), Some(false));
                                    assert_eq!(peer["DeviceType"].as_unsigned_integer(), Some(0));
                                }
                                let mut delay = [0u8; 44];
                                delay[..4].copy_from_slice(&[0x11, 2, 0, 44]);
                                delay[20..28].copy_from_slice(&41u64.to_be_bytes());
                                UdpSocket::bind((remote, 0)).unwrap().send_to(&delay, (ip, ptp_ports.local_event)).unwrap();
                                peers_received = true;
                            }
                            "SETUP" => {
                                let stream = stream_setup(&body);
                                let pin = if second { 10_143 } else { 8_820 };
                                for key in ["latencyMin", "latencyMax"] {
                                    assert_eq!(stream[key].as_unsigned_integer(), Some(pin));
                                }
                                stream_received = true;
                                if !recorded || stream["ct"].as_unsigned_integer() != Some(2)
                                    || stream["audioFormat"].as_unsigned_integer() != Some(0x40000) {
                                    status = "400 Bad Request";
                                }
                                let mut ports = Dictionary::new();
                                let need: u32 = if repin && name == "Right" { 180 } else { 69 };
                                ports.insert("arrivalToRenderLatencyMs".into(), need.into());
                                ports.insert("dataPort".into(), media_port.into());
                                ports.insert("controlPort".into(), media_port.into());
                                dict.insert("streams".into(), Value::Array(vec![Value::Dictionary(ports)]));
                            }
                            "FLUSH" => { flushed = true; status = "400 Bad Request"; }
                            "SET_PARAMETER" => volume_writes.push(body),
                            _ => {}
                        }
                        let mut answer = Vec::new();
                        plist::to_writer_binary(&mut answer, &Value::Dictionary(dict)).unwrap();
                        reply(&mut sock, seq, status, &answer);
                    }
                    drop(event_connection);
                    assert!(peers_received && !flushed);
                    let volume = |pct| format!("volume: {:.6}\r\n", volume_pct_to_raop_db(pct)).into_bytes();
                    if following || repin && !second {
                        assert!(volume_writes.is_empty());
                    } else {
                        assert_eq!(volume_writes, vec![volume(40), volume(55)]);
                    }
                    identity.unwrap()
                };
                if follow_first { accept_session(false, true); }
                if repin { accept_session(false, false); }
                accept_session(repin, false)
            }));
        }
        let mut renderer = members[0].clone();
        renderer.pair = Some(StereoPair { tsid: tsid.into(), members, expected: 2 });
        let (capture, samples_rx) = crossbeam_channel::unbounded();
        let cfg = AirPlay2SessionConfig {
            family: crate::delay::engine::airplay_family(&renderer),
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer, local_ip: ip, samples_rx, initial_volume: Some(25), volume_limit: None, initially_muted: false, adopt_volume_up_to: Some(40), prefer_realtime: true,
            latency_ms: 200, stored_pairing: None, homepod_realtime: true, homepod_latency_ms: 200, clock_observer: None, preferred_clock: follow_first.then_some(ClockMode::Follow), buffered_refused_before: false,
        };
        let session = AirPlay2Session::start_homepod_realtime(cfg, Duration::from_millis(100), |_, _, _| Ok([8; 32]), |members, local, name, mode| {
            crate::airplay::ap2_ptp::spawn_clock_on(members, local, ptp_ports, name, true, mode)
        }).unwrap();
        assert_eq!(session.lead_ms, if repin {230} else {200});
        let end = Instant::now() + Duration::from_secs(1);
        while !session.clock_status().unwrap().ready && Instant::now() < end { std::thread::sleep(Duration::from_millis(5)); }
        let state = session.clock_status().unwrap();
        assert!(state.ready && state.mode == ClockMode::Serve);
        let marker = Arc::new([321i16.to_le_bytes(), (-321i16).to_le_bytes()].concat().repeat(352));
        for media in &sockets {
            let mut anchored = false;
            let mut heard_silence = false;
            let mut data = [0; 2048];
            let mut decoder = alac::Decoder::new(alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap());
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(Instant::now() < deadline, "no audio received");
                let n = media.recv(&mut data).unwrap();
                if data[1] == 0xd7 {
                    let ts = u64::from_be_bytes(data[8..16].try_into().unwrap());
                    anchored = state.grandmaster == Some(u64::from_be_bytes(data[20..28].try_into().unwrap()))
                        && ts.abs_diff(session.ptp_session.as_ref().unwrap().timeline.our_now_ns()) < 200_000_000;
                    continue;
                }
                if data[1] & 0x7f != 96 || !anchored { continue; }
                assert_eq!(&data[8..12], &[0; 4]);
                let frame = crate::airplay::test_audio::open_audio(&[8; 32], &data[..n]);
                let mut out = [1i16; 704];
                let decoded = decoder.decode_packet(&frame, &mut out).unwrap();
                if decoded == [0; 704] {
                    assert!(frame.len() < 100, "compressed silence, {} bytes", frame.len());
                    heard_silence = true;
                    capture.send(PcmFrame(marker.clone())).unwrap();
                    continue;
                }
                assert!(heard_silence);
                assert_eq!(decoded.len(), 704);
                assert!(decoded.chunks_exact(2).all(|stereo| stereo == [321, -321]));
                break;
            }
        }
        session.set_volume_pct(55).unwrap();
        session.stop();
        let identities: Vec<_> = receivers.into_iter().map(|r| r.join().unwrap()).collect();
        assert_eq!(identities[0].0, identities[1].0, "one sender deviceID for the pair");
        assert_ne!(identities[0].1, identities[1].1, "independent sessionUUIDs");
    }

    /// The `timingPort` a session SETUP names.
    fn timing_port_of(setup_body: &[u8]) -> Option<u16> {
        let v = plist::Value::from_reader(std::io::Cursor::new(setup_body)).ok()?;
        v.as_dictionary()?.get("timingPort")?.as_unsigned_integer().map(|p| p as u16)
    }

    /// Ask this PC's timing port for the time as an NTP receiver does:
    /// whether the answer came within 1.5 s.
    fn asks_for_the_time(port: u16) -> bool {
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.set_read_timeout(Some(Duration::from_millis(1500))).unwrap();
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xD2;
        request[3] = 0x07;
        probe.send_to(&request, ("127.0.0.1", port)).unwrap();
        let mut answer = [0u8; 64];
        matches!(probe.recv(&mut answer), Ok(32) if answer[1] == 0xD3)
    }

    #[test]
    fn a_pcm_only_receiver_can_start_a_realtime_stream() {
        use crate::airplay::discovery::{FEAT_AUDIO, FEAT_TRANSIENT_PAIRING};
        let rig = GeneralRig::start(GeneralRx {
            codecs: vec![0],
            features: Some(FEAT_AUDIO | FEAT_TRANSIENT_PAIRING),
            ..GeneralRx::named("PCM-only speaker")
        });
        let tone = [12_000i16, -6_000];
        let source = PcmFrame(Arc::new([tone[0].to_le_bytes(), tone[1].to_le_bytes()].concat().repeat(FRAMES_PER_PACKET)));
        let expected = [tone[0].to_be_bytes(), tone[1].to_be_bytes()].concat().repeat(FRAMES_PER_PACKET);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            rig.samples.send(source.clone()).unwrap();
            let packet = rig.next_datagram().expect("media from the accepted PCM stream");
            if packet[1] & 0x7f == 0x60 && crate::airplay::test_audio::open_audio(&[0; 32], &packet) == expected { break; }
            assert!(Instant::now() < deadline, "the PCM-only receiver never decoded the source tone");
        }
        rig.stop();
    }

    /// A Sonos advertising PCM and an ALAC-only receiver both decode the
    /// original samples from compressed ALAC with the format in their SETUP.
    #[test]
    fn sonos_advertising_pcm_receives_compressed_alac() {
        use crate::airplay::test_audio::{feed_marked, marked_frame, open_audio};
        for (name, cn, features) in [
            ("Sonos test speaker", vec![0, 1], Some(crate::airplay::discovery::FEAT_PTP)),
            ("ALAC test speaker", vec![1], None),
        ] {
            let rig = GeneralRig::start(GeneralRx { codecs: cn, features, ..GeneralRx::named(name) });
            let feeder = {
                let samples = rig.samples.clone();
                std::thread::spawn(move || feed_marked(samples, 441 * 60))
            };
            let mut alac = alac::Decoder::new(
                alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap(),
            );
            let (mut heard, mut sizes) = (0, Vec::new());
            let until = Instant::now() + Duration::from_secs(10);
            while heard < 20 && Instant::now() < until {
                let Some(packet) = rig.next_datagram() else { break };
                if packet[1] & 0x7F != 0x60 {
                    continue; // a sync packet
                }
                if features.is_some() {
                    assert_eq!(&packet[8..12], &[0; 4], "PTP media SSRC");
                }
                let payload = open_audio(&[0u8; 32], &packet);
                sizes.push(payload.len());
                let mut out = vec![0i16; FRAMES_PER_PACKET * 2];
                let samples = alac.decode_packet(&payload, &mut out).expect("the receiver decodes the ALAC frame");
                assert_eq!(samples.len(), FRAMES_PER_PACKET * 2, "{name}");
                if samples.iter().all(|&s| s == 0) {
                    continue; // silence, while nothing was fed
                }
                let first = samples[0] as u16 as usize;
                for (j, frame) in samples.chunks_exact(2).enumerate() {
                    assert_eq!((frame[0], frame[1]), marked_frame(first + j), "{name}: frame {j} of a packet");
                }
                heard += 1;
            }
            drop(feeder.join());
            let seen = rig.stop();
            assert_eq!(heard, 20, "{name}: the receiver heard the audio");
            let stream = stream_setup(&seen.iter().filter(|(line, _)| line.starts_with("SETUP ")).nth(1).unwrap().1);
            let field = |k: &str| stream.get(k).and_then(|v| v.as_unsigned_integer());
            assert_eq!((field("ct"), field("audioFormat")), (Some(2), Some(0x40000)), "{name}");
            assert!(sizes.iter().all(|&n| n < 1416), "{name}: compressed frames: {sizes:?}");
        }
    }

    /// A receiver other than a HomePod gets its event requests answered as
    /// well: one encrypted request on the event channel gets an encrypted
    /// 200 back.
    #[test]
    fn event_requests_are_answered_whatever_the_receiver() {
        use crate::airplay::ap2_crypto::{HapReader, SessionKeys};
        use std::io::{Read, Write};
        let keys = SessionKeys::from_shared(&[8u8; 64]);
        let (mut receiver_tx, receiver_rx) = keys.receiver_event_ciphers();
        let rig = GeneralRig::start(GeneralRx { event_ciphers: Some(keys.event_ciphers()), ..GeneralRx::named("Event test speaker") });
        let (mut channel, _) = rig.events.accept().unwrap();
        channel.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = HapReader::new(receiver_rx);
        for (event, expected) in [
            ("POST /command RTSP/1.0\r\nCSeq: 5\r\nContent-Length: 0\r\n\r\n", "RTSP/1.0 200 OK\r\nServer: AirTunes/550.10\r\nCSeq: 5\r\n\r\n"),
            ("POST /command HTTP/1.1\r\n\r\n", "RTSP/1.0 200 OK\r\nServer: AirTunes/550.10\r\n\r\n"),
        ] {
            channel.write_all(&receiver_tx.encrypt(event.as_bytes())).unwrap();
            let mut got = Vec::new();
            while !got.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 256];
                let n = channel.read(&mut b).expect("an answer on the event channel");
                assert!(n > 0, "the event channel closed");
                got.extend(reader.push(&b[..n]).unwrap());
            }
            assert_eq!(got, expected.as_bytes());
        }
        assert!(!rig.session().is_dead());
        rig.stop();
    }

    /// Over NTP, a receiver that asks this PC for the time while its session
    /// SETUP is in flight gets the answer before it answers the SETUP, as
    /// an AirPlay 1 receiver does; the session then knows it has reached
    /// this PC.
    #[test]
    fn a_receiver_that_asks_the_time_during_session_setup_is_answered() {
        let rig = GeneralRig::start(GeneralRx { asks_time_during_setup: true, ..GeneralRx::named("Timing test speaker") });
        assert!(rig.timing_answered.load(Ordering::Acquire), "the time request during SETUP went unanswered");
        // The responder notes the request right after it answers.
        let until = Instant::now() + Duration::from_secs(5);
        while rig.session().reached() != crate::airplay::Reached::Yes && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(rig.session().reached(), crate::airplay::Reached::Yes);
        rig.stop();
    }

    #[test]
    fn ntp_responds_before_the_first_control_connection() {
        let rig = GeneralRig::start(GeneralRx { asks_time_before_connect: true, ..GeneralRx::named("Early timing receiver") });
        rig.stop();
    }

    #[test]
    fn apple_tv_waits_for_timing_after_record_before_stream_setup() {
        let rig = GeneralRig::start(GeneralRx { rejects_early_setup: true, ..GeneralRx::named("NTP Apple TV") });
        assert!(rig.timing_answered.load(Ordering::Acquire));
        let requests = rig.stop();
        assert!(!requests.iter().any(|(line, _)| line.starts_with("FLUSH ")));
    }

    #[test]
    fn refused_feedback_stops_while_audio_and_volume_continue() {
        let rig = GeneralRig::start(GeneralRx { refuses_feedback: true, ..GeneralRx::named("Feedback test receiver") });
        std::thread::sleep(FEEDBACK_INTERVAL * 2 + Duration::from_millis(350));
        assert!(!rig.session().is_dead());
        rig.session().set_volume_pct(32).unwrap();
        rig.media.set_nonblocking(true).unwrap();
        while rig.media.recv(&mut [0; 2048]).is_ok() {}
        rig.media.set_nonblocking(false).unwrap();
        crate::airplay::test_audio::feed_marked(rig.samples.clone(), 441 * 4);
        let mut decoder = alac::Decoder::new(
            alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < until, "no marked audio after the refusal");
            let packet = rig.next_datagram().expect("audio after the refusal");
            if packet[1] & 0x7f == 96 {
                let frame = crate::airplay::test_audio::open_audio(&[0; 32], &packet);
                let mut samples = [0; FRAMES_PER_PACKET * 2];
                let pcm = decoder.decode_packet(&frame, &mut samples).unwrap();
                if pcm.iter().any(|&sample| sample != 0) {
                    break;
                }
            }
        }
        let requests = rig.stop();
        assert_eq!(requests.iter().filter(|(l, _)| l.starts_with("POST /feedback ")).count(), 1);
        assert!(requests.iter().any(|(l, b)| l.starts_with("SET_PARAMETER ") && b.starts_with(b"volume: ")));
    }

    #[test]
    fn an_accepted_mute_leaves_the_samples_alone_so_an_unmute_is_heard_at_once() {
        let rig = GeneralRig::start(GeneralRx {
            app_volume: Some(50), adopt_up_to: Some(50), volume_limit: Some(50), initially_muted: true,
            ..GeneralRx::named("Test receiver")
        });
        let session = rig.session();
        let mut initial = [30_000, -30_000];
        session.samples.apply(&mut initial);
        assert_eq!(initial, [30_000, -30_000]);
        for muted in [false, true, false] {
            session.set_mute(muted).unwrap();
            let mut pcm = [30_000, -30_000];
            session.samples.apply(&mut pcm);
            assert_eq!(pcm, [30_000, -30_000]);
        }
        let levels: Vec<_> = rig.stop().into_iter().filter(|(line, _)| line.starts_with("SET_PARAMETER ")).map(|(_, body)| body).collect();
        let expected = [50, 0, 50, 0, 50].map(|pct| format!("volume: {:.6}\r\n", volume_pct_to_raop_db(pct)).into_bytes());
        assert_eq!(levels, expected);
    }

    #[test]
    fn a_limited_airplay_speaker_gets_unchanged_samples_once_it_accepted_a_level() {
        let rig = GeneralRig::start(GeneralRx {
            app_volume: Some(50), adopt_up_to: Some(50), volume_limit: Some(50), initially_muted: false,
            ..GeneralRx::named("Test receiver")
        });
        let session = rig.session();
        for change in [None, Some(30), Some(50)] {
            if let Some(level) = change { session.set_volume_pct(level).unwrap(); }
            let mut pcm = [30_000, -30_000];
            session.samples.apply(&mut pcm);
            assert_eq!(pcm, [30_000, -30_000], "after {change:?}");
        }
        let levels: Vec<_> = rig.stop().into_iter().filter(|(line, _)| line.starts_with("SET_PARAMETER ")).map(|(_, body)| body).collect();
        let expected = [50, 30, 50].map(|pct| format!("volume: {:.6}\r\n", volume_pct_to_raop_db(pct)).into_bytes());
        assert_eq!(levels, expected);
    }

    #[test]
    fn realtime_audio_respects_a_refused_starting_limit() {
        let refused = Arc::new(AtomicBool::new(false));
        let rig = GeneralRig::try_start(GeneralRx {
            volume_db: Some(0.0), app_volume: Some(15), adopt_up_to: Some(15),
            refused_limit: Some(refused.clone()), ..GeneralRx::named("Refused limit")
        });
        assert!(refused.load(Ordering::Acquire), "receiver was asked to apply the limit");
        if let Ok(rig) = rig {
            crate::airplay::test_audio::check_refused_limit(&rig.media, &rig.samples, |p| {
                crate::airplay::test_audio::open_audio(&[0; 32], p)
            });
            rig.stop();
        }
    }

    #[test]
    fn apple_tv_adopts_initial_volume_and_honors_a_newer_level_or_limit() {
        for (app_volume, adopt_up_to, level, writes) in [
            (Some(25), Some(100), 67, vec![]),
            (Some(25), Some(40), 40, vec![40]),
            (Some(35), None, 35, vec![35]),
            (Some(0), None, 0, vec![1, 0]),
        ] {
            let rig = GeneralRig::start(GeneralRx {
                features: Some(crate::airplay::discovery::FEAT_PTP),
                volume_db: Some(-10.0), app_volume, adopt_up_to,
                ..GeneralRx::named("Apple TV volume")
            });
            assert_eq!(rig.session().volume_pct(), level);
            let received: Vec<_> = rig.stop().into_iter().filter(|(l, _)| l.starts_with("SET_PARAMETER ")).map(|(_, b)| b).collect();
            let expected: Vec<_> = writes.into_iter().map(|pct| format!("volume: {:.6}\r\n", volume_pct_to_raop_db(pct)).into_bytes()).collect();
            assert_eq!(received, expected);
        }
    }

    #[test]
    fn general_receiver_renders_the_compensated_sync_after_its_reported_floor() {
        for (target_ms, need, heard) in [(300, None, 300), (100, None, 200), (300, Some(330), 380)] {
            let rig = GeneralRig::start(GeneralRx { target_ms, render_ms: need, asks_time_during_setup: true,
                ..GeneralRx::named("General render-delay receiver") });
            let pkt = rig.next_datagram().unwrap();
            assert_eq!(pkt[1], 0xd4);
            let at = |i| u32::from_be_bytes(pkt[i..i+4].try_into().unwrap());
            let audible_now = at(4); // no advertised or known receiver offset
            assert_eq!(at(16).wrapping_sub(audible_now), super::super::timing::latency_ms_to_samples(heard));
            assert_eq!(rig.session().lead_ms, heard);
            rig.stop();
        }
    }

    /// Every sync packet of the general realtime stream names the next
    /// packet at that packet's slot, over NTP and over PTP: all of them lie
    /// on the one line that maps timestamps to slots, to the rounding of
    /// the time they carry.
    #[test]
    fn general_syncs_name_the_slot_of_their_packet() {
        use crate::airplay::discovery::FEAT_PTP;
        use crate::airplay::timing::{ntp_to_ns, SyncOrder};
        for (name, features) in [("NTP sync test speaker", None), ("PTP sync test speaker", Some(FEAT_PTP))] {
            let rig = GeneralRig::start(GeneralRx { features, ..GeneralRx::named(name) });
            let mut syncs = Vec::new();
            let until = Instant::now() + Duration::from_secs(10);
            while syncs.len() < 3 && Instant::now() < until {
                let Some(d) = rig.next_datagram() else { break };
                if matches!(d[1], 0xD4 | 0xD7) {
                    syncs.push(d);
                }
            }
            rig.stop();
            assert_eq!(syncs.len(), 3, "{name}");
            let next_at = match AIRPLAY2_SYNC_ORDER {
                SyncOrder::PlayingFirst => 16,
                SyncOrder::NextFirst => 4,
            };
            let next = |s: &[u8]| u32::from_be_bytes(s[next_at..next_at + 4].try_into().unwrap());
            let time = |s: &[u8]| {
                let t = u64::from_be_bytes(s[8..16].try_into().unwrap());
                if s[1] == 0xD4 {
                    ntp_to_ns(t)
                } else {
                    t
                }
            };
            for s in &syncs[1..] {
                let packets = (next(s).wrapping_sub(next(&syncs[0])) / FRAMES_PER_PACKET as u32) as u64;
                assert!(packets > 0, "{name}");
                let slot = pacing::packet_duration().as_nanos() as u64 * packets;
                let named = time(s) - time(&syncs[0]);
                assert!(named.abs_diff(slot) <= 2, "{name}: the sync naming packet {packets} is {} ns off", named.abs_diff(slot));
            }
        }
    }

    /// What happens to one packet the general sender hands over.
    #[derive(Clone, Copy)]
    enum Fate {
        Sent,
        Failed,
        /// Sent after the sender has been held up this long.
        SentAfter(Duration),
    }

    /// The general realtime sender to a receiver other than a HomePod, as
    /// the session starts it, sending PCM sealed with the key
    /// [`SenderRig::KEY`] to a stand-in receiver socket, the `n`th packet
    /// it hands over meeting `fate(n)`. It sends silence until audio is fed
    /// into `samples`.
    struct SenderRig {
        stop: Arc<AtomicBool>,
        dead: Arc<AtomicBool>,
        resend: Arc<ResendBuffer>,
        /// (sequence number, timestamp) of each packet handed over.
        handed: Arc<Mutex<Vec<(u16, u32)>>>,
        receiver: UdpSocket,
        sender: Option<JoinHandle<()>>,
        samples: crossbeam_channel::Sender<PcmFrame>,
    }

    impl SenderRig {
        /// The audio key the rig's sender seals its packets with.
        const KEY: [u8; 32] = [4u8; 32];

        fn start(name: &str, latency: Duration, fate: impl Fn(usize) -> Fate + Send + 'static) -> Self {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (samples, samples_rx) = crossbeam_channel::unbounded();
            let stop = Arc::new(AtomicBool::new(false));
            let dead = Arc::new(AtomicBool::new(false));
            let resend = ResendBuffer::new(RESEND_BUFFER_PACKETS);
            let handed = Arc::new(Mutex::new(Vec::new()));
            let cfg = Ap2SenderConfig {
                samples: Default::default(),
                traffic: Default::default(),
                render_time: Duration::ZERO,
                audio_socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
                receiver_addr: receiver.local_addr().unwrap(),
                audio_key: Self::KEY,
                initial_seq: 100,
                initial_rtptime: 1_000,
                ssrc: 7,
                samples_rx,
                stop_flag: stop.clone(),
                receiver_name: name.into(),
                next: NextPacket::new(1_000, Instant::now() + pacing::packet_duration()),
                latency,
                payload: RealtimeCodec::Pcm,
                recovery: RealtimeRecovery::Classic { resend: resend.clone() },
                faults: FaultSlot::new(dead.clone(), name.into()),
            };
            let log = handed.clone();
            let sender = std::thread::spawn(move || {
                run_ap2_sender_with(cfg, move |socket, packet, to| {
                    let n = {
                        let mut log = log.lock().unwrap();
                        log.push((BigEndian::read_u16(&packet[2..4]), BigEndian::read_u32(&packet[4..8])));
                        log.len() - 1
                    };
                    match fate(n) {
                        Fate::Sent => socket.send_to(packet, to),
                        Fate::Failed => Err(std::io::Error::new(std::io::ErrorKind::Other, "network unreachable")),
                        Fate::SentAfter(stall) => {
                            std::thread::sleep(stall);
                            socket.send_to(packet, to)
                        }
                    }
                })
            });
            Self { stop, dead, resend, handed, receiver, sender: Some(sender), samples }
        }

        /// Whether the sender handed over `n` packets (it may have ended
        /// first).
        fn wait_for(&self, n: usize) -> bool {
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until {
                if self.handed.lock().unwrap().len() >= n {
                    return true;
                }
                if self.sender.as_ref().is_some_and(|s| s.is_finished()) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }

        /// Stop the sender; what it handed over.
        fn stop(&mut self) -> Vec<(u16, u32)> {
            self.stop.store(true, Ordering::Release);
            self.sender.take().unwrap().join().unwrap();
            self.handed.lock().unwrap().clone()
        }
    }

    #[test]
    fn the_fiftieth_consecutive_undelivered_packet_ends_the_sender() {
        let mut rig = SenderRig::start("Disconnected speaker", Duration::from_millis(200), |n| {
            if n == 49 { Fate::Sent } else { Fate::Failed }
        });
        let mut packet = [0; 2048];
        rig.receiver.recv(&mut packet).unwrap();
        assert_eq!(BigEndian::read_u16(&packet[2..4]), 149);
        assert!(!rig.wait_for(101));
        assert!(rig.dead.load(Ordering::Acquire));
        assert_eq!(rig.stop().len(), 100);
    }

    /// A run of failed sends (a Wi-Fi roam) on the general stream to a
    /// receiver other than a HomePod is media loss, as it is for a HomePod:
    /// the sender goes on, the receiver gets the packets after the run with
    /// the sequence numbers running on, and the lost ones are kept for
    /// resends.
    #[test]
    fn a_failed_general_send_is_loss_not_the_end_of_the_session() {
        let mut rig = SenderRig::start("Send test speaker", Duration::from_millis(300), |n| {
            if (5..25).contains(&n) {
                Fate::Failed
            } else {
                Fate::Sent
            }
        });
        assert!(rig.wait_for(40), "the sender stopped at the failed sends");
        assert!(!rig.dead.load(Ordering::Acquire), "the session was ended");
        let mut buf = [0u8; 2048];
        let mut seqs = Vec::new();
        while seqs.len() < 10 {
            rig.receiver.recv(&mut buf).expect("the packets after the failed ones");
            seqs.push(BigEndian::read_u16(&buf[2..4]));
        }
        let handed = rig.stop();
        assert_eq!(seqs, [100, 101, 102, 103, 104, 125, 126, 127, 128, 129]);
        assert!(rig.resend.get(110).is_some(), "a packet whose send failed is kept for a resend");
        assert!(handed.windows(2).all(|w| w[1].0 == w[0].0.wrapping_add(1)));
    }

    /// Held up longer than the receiver's delay, the general sender
    /// re-glues; held up for less, it sends the late packets on the
    /// timeline they had: the timestamps run on. (What those late packets
    /// carry: the next test.)
    #[test]
    fn a_general_stall_longer_than_the_delay_re_glues_and_a_shorter_one_does_not() {
        let ms = Duration::from_millis;
        let packet = pacing::packet_duration();
        for (delay, stall, reglues) in [(ms(300), ms(450), true), (ms(2000), ms(1300), false)] {
            let mut rig = SenderRig::start("Stall test speaker", delay, move |n| {
                if n == 10 {
                    Fate::SentAfter(stall)
                } else {
                    Fate::Sent
                }
            });
            let behind = (stall.as_nanos() / packet.as_nanos()) as usize;
            assert!(rig.wait_for(12 + behind + 5), "{delay:?}: the sender stopped");
            let handed = rig.stop();
            let (stalled, after) = (handed[10], handed[11]);
            assert_eq!(after.0, stalled.0.wrapping_add(1), "sequence numbers run on");
            let advanced = (after.1.wrapping_sub(stalled.1) / FRAMES_PER_PACKET as u32) as usize;
            if reglues {
                assert!(advanced + 2 >= behind, "{delay:?}: a {stall:?} stall re-glues (+{advanced} packets)");
            } else {
                assert_eq!(advanced, 1, "{delay:?}: a {stall:?} stall keeps the late packets");
            }
        }
    }

    /// Held up for less than the receiver's delay, the general sender sends
    /// the late slots with the audio that queued for them meanwhile, and the
    /// receiver hears all of it: every frame in order, and the slots after
    /// the stall carry audio, not silence. At Less delay (300 ms) and at
    /// Steadier (2 s).
    #[test]
    fn a_general_stall_shorter_than_the_delay_keeps_its_audio() {
        use crate::airplay::test_audio::{assert_late_slots_carried_their_audio, feed_marked, marked_start, open_audio};
        const STALLED: usize = 30;
        let ms = Duration::from_millis;
        for (delay, stall) in [(ms(300), ms(150)), (ms(2000), ms(200))] {
            let mut rig = SenderRig::start("Stall audio test speaker", delay, move |n| {
                if n == STALLED {
                    Fate::SentAfter(stall)
                } else {
                    Fate::Sent
                }
            });
            let feeder = {
                let samples = rig.samples.clone();
                std::thread::spawn(move || feed_marked(samples, 441 * 80))
            };
            let late = (stall.as_nanos() / pacing::packet_duration().as_nanos()) as u16;
            let mut heard = Vec::new();
            let mut buf = [0u8; 2048];
            while heard.len() < STALLED + late as usize + 20 {
                let n = rig.receiver.recv(&mut buf).expect("the stream");
                let pcm = open_audio(&SenderRig::KEY, &buf[..n]);
                let samples: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])).collect();
                heard.push((BigEndian::read_u16(&buf[2..4]), marked_start(&samples)));
            }
            rig.stop();
            drop(feeder.join());
            assert_late_slots_carried_their_audio(&heard, 100 + STALLED as u16, late);
        }
    }
}

#[cfg(test)]
mod clock_tests;
