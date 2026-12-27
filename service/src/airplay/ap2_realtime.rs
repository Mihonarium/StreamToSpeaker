//! Realtime (type 96) media scheduler for the HomePod profile: one RTP
//! timeline driving one or more receivers (a single HomePod, or every
//! member of a stereo pair).
//!
//! All members share the initial RTP timestamp, the wall-clock schedule
//! and the audio itself; each has its own sequence number, SSRC, audio key
//! (from its own pairing) and so its own ciphertext. The pair splits
//! left/right itself, so every member gets identical PCM.
//!
//! Per slot (352 frames): a sync packet first when one is due (every
//! 100 ms, and before the very first audio packet), then the new packet to
//! **every** member, and only then each member's retransmit queue. A sender
//! held up (a scheduler stall) for less than half the delay sends the late
//! slots at once, each with the audio that queued for it, as they can still
//! play ([`pacing::LATE_SLOTS_CARRY_THEIR_AUDIO`]). If it falls further
//! behind (see [`pacing::LATENESS_FOLLOWS_THE_DELAY`]), the expired slots
//! are skipped on every member alike — timestamps and sequence numbers
//! advance by the same count, stale capture audio is dropped and a sync is
//! sent straight away — instead of bursting audio too late to play.

use byteorder::{BigEndian, ByteOrder};
use crossbeam_channel::{Receiver, TryRecvError};
use log::{debug, info, warn};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::airplay::ap2_session::PayloadEncoder;
use crate::airplay::ap2_crypto::AudioSealer;
use crate::airplay::ap2_health::{Ap2Fault, FaultChannel, FaultSlot, SendHealth};
use crate::airplay::ap2_ptp::{ClockMap, ClockMode, PtpMasterClock, PtpTimeline};
use crate::airplay::ap2_resend::Retransmitter;
use crate::airplay::ap2_rtsp::RealtimeCodec;
use crate::airplay::pacing::{self, packet_duration};
use crate::airplay::rtp::FRAMES_PER_PACKET;
use crate::airplay::timing::{build_sync, SyncClock, HOMEPOD_SYNC_ORDER, SYNC_AT_SCHEDULED_TIME};
use crate::http_server::PcmFrame;

/// Sync packet cadence.
pub const SYNC_INTERVAL: Duration = Duration::from_millis(100);

/// Slots to skip when `behind` the current slot's deadline: none under
/// `threshold` ([`RealtimeGroup::skip_after`]), else every whole slot
/// already expired, so the next deadline lands within one packet of now.
pub fn slots_to_skip(behind: Duration, packet: Duration, threshold: Duration) -> u64 {
    if behind < threshold || packet.is_zero() {
        return 0;
    }
    (behind.as_nanos() / packet.as_nanos()) as u64
}

/// Big-endian interleaved 16-bit PCM payload (1408 bytes per packet).
pub fn pcm_be_payload(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_be_bytes());
    }
    out
}

/// 12-byte RTP header: V=2, PT 0x60, marker on the stream's first packet.
pub fn rtp_header(seq: u16, timestamp: u32, ssrc: u32, first: bool) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0] = 0x80;
    h[1] = if first { 0xE0 } else { 0x60 };
    BigEndian::write_u16(&mut h[2..4], seq);
    BigEndian::write_u32(&mut h[4..8], timestamp);
    BigEndian::write_u32(&mut h[8..12], ssrc);
    h
}

/// One receiver's end of the shared timeline.
pub struct MemberLink {
    pub(super) rtsp: Option<Arc<std::sync::Mutex<super::ap2_rtsp::Ap2Rtsp>>>,
    pub traffic: super::loss::MediaTraffic,
    pub render_time: Duration,
    pub name: String,
    pub audio_socket: UdpSocket,
    pub data_addr: SocketAddr,
    /// Non-blocking; sends sync, reads resend requests, sends resends.
    pub control_socket: UdpSocket,
    pub control_addr: SocketAddr,
    pub sealer: AudioSealer,
    pub seq: u16,
    pub ssrc: u32,
    /// Effective receiver latency in samples (reported, else requested).
    pub latency_samples: u32,
    pub retransmit: Retransmitter,
    pub health: SendHealth,
    pub packets: u64,
}

impl MemberLink {
    fn latency(&self) -> Duration {
        crate::airplay::timing::samples_to_duration(self.latency_samples)
    }
}

/// The shared timeline and its members.
pub struct RealtimeGroup {
    pub members: Vec<MemberLink>,
    /// RTP timestamp of the next packet.
    pub rtptime: u32,
    timeline: PtpTimeline,
    pub(super) switch_on_own_clock: bool,
    pub(super) clock_observer: Option<super::evidence::ClockObserver>,
    sync_gm: Option<u64>,
    first_packet: bool,
    first_sync: bool,
    last_sync: Option<Instant>,
}

impl RealtimeGroup {
    pub fn new(members: Vec<MemberLink>, initial_rtptime: u32, clock: Arc<PtpMasterClock>, clock_id: u64) -> Self {
        Self::on_timeline(members, initial_rtptime, PtpTimeline::new(clock, clock_id))
    }

    pub fn on_timeline(members: Vec<MemberLink>, initial_rtptime: u32, timeline: PtpTimeline) -> Self {
        Self {
            members,
            rtptime: initial_rtptime,
            timeline,
            switch_on_own_clock: true,
            clock_observer: None,
            sync_gm: None,
            first_packet: true,
            first_sync: true,
            last_sync: None,
        }
    }

    pub fn sync_due(&self, now: Instant) -> bool {
        self.last_sync.map_or(true, |t| now.saturating_duration_since(t) >= SYNC_INTERVAL)
    }

    /// How far behind its slots the group may fall before it skips the late
    /// ones: [`pacing::skip_after`] the shortest member delay.
    pub fn skip_after(&self) -> Duration {
        pacing::skip_after(self.members.iter().map(MemberLink::latency).min().unwrap_or_default())
    }

    /// Finish the old mapping on every receiver before any member gets the new one.
    fn flush_for_anchor(&mut self) -> anyhow::Result<()> {
        for member in &mut self.members {
            if let Some(conn) = &member.rtsp {
                conn.lock().unwrap().flush(member.seq, self.rtptime)?;
            }
            member.retransmit.flushed();
        }
        self.first_packet = true;
        self.first_sync = true;
        self.last_sync = None;
        Ok(())
    }

    /// Send a sync packet to every member's control port, mapping the
    /// next packet's RTP timestamp to `slot`, the time on our clock that
    /// packet is due (with [`SYNC_AT_SCHEDULED_TIME`]; else to `now`, the
    /// time the sync goes out).
    pub fn send_sync(&mut self, slot: Instant, now: Instant) {
        self.send_sync_at(slot, now, None);
    }

    fn send_sync_at(&mut self, slot: Instant, now: Instant, scheduled: Option<(u64, u64)>) {
        let at = self.timeline.our_ns_at(if SYNC_AT_SCHEDULED_TIME { slot } else { now });
        let (ns, clock_id) = if self.timeline.mode() == ClockMode::Follow {
            let (Some(map), true) = self.timeline.followed_map(now) else { return };
            let ns = match scheduled.filter(|_| SYNC_AT_SCHEDULED_TIME) {
                Some((gm, ns)) if gm == map.gm => ns,
                Some(_) => return, // election while sleeping: schedule the next slot on the new GM
                None => map.peer_at(at),
            };
            (ns, map.gm)
        } else {
            (at, self.timeline.clock_id)
        };
        let clock = SyncClock::Ptp { ns, clock_id };
        self.sync_gm = Some(clock_id);
        for m in &self.members {
            let pkt = build_sync(self.first_sync, self.rtptime, m.latency_samples, clock, HOMEPOD_SYNC_ORDER);
            if let Err(e) = m.control_socket.send_to(&pkt, m.control_addr) {
                debug!("AirPlay 2 {}: sync send failed: {}", m.name, e);
            }
        }
        self.first_sync = false;
        self.last_sync = Some(now);
    }

    /// Send one slot: the same payload, sealed per member, to every member,
    /// then service each member's retransmit queue. `slot` is the packet's
    /// scheduled time (its playout deadline is `slot` + latency). Returns
    /// a fault when a member's sends have failed past the grace period.
    pub fn send_slot(&mut self, payload: &[u8], slot: Instant) -> Result<(), Ap2Fault> {
        self.send_slot_with(payload, slot, true, &mut |socket, packet, to| socket.send_to(packet, to))
    }

    /// [`Self::send_slot`], each member's packet handed to `send` with the
    /// member's audio socket and address.
    fn send_slot_with(
        &mut self,
        payload: &[u8],
        slot: Instant,
        sounding: bool,
        send: &mut impl FnMut(&UdpSocket, &[u8], SocketAddr) -> std::io::Result<usize>,
    ) -> Result<(), Ap2Fault> {
        let first = std::mem::replace(&mut self.first_packet, false);
        let rtptime = self.rtptime;
        for m in &mut self.members {
            let header = rtp_header(m.seq, rtptime, m.ssrc, first);
            let mut packet = Vec::with_capacity(12 + payload.len() + 24);
            packet.extend_from_slice(&header);
            packet.extend_from_slice(&m.sealer.seal(&header, payload));
            let sent = m.traffic.send(sounding, || send(&m.audio_socket, &packet, m.data_addr));
            if let Err(mut f) = m.health.after_send(&sent, Instant::now(), format_args!("AirPlay 2 {}", m.name)) {
                f.message = format!("{}: {}", m.name, f.message);
                return Err(f);
            }
            let latency = m.latency();
            m.retransmit.history.record(m.seq, packet.into(), slot, super::ap2_resend::repair_window(latency, m.render_time));
            m.seq = m.seq.wrapping_add(1);
            m.packets += 1;
        }
        let now = Instant::now();
        for m in &mut self.members {
            m.retransmit.service(&m.control_socket, now);
        }
        self.rtptime = rtptime.wrapping_add(FRAMES_PER_PACKET as u32);
        Ok(())
    }

    /// Skip `slots` expired slots on every member alike. Each member's
    /// nonce counter jumps with its sequence number, so the nonce suffix
    /// keeps tracking it (and still never repeats).
    pub fn skip(&mut self, slots: u64) {
        let n = slots as u32;
        self.rtptime = self.rtptime.wrapping_add(n.wrapping_mul(FRAMES_PER_PACKET as u32));
        for m in &mut self.members {
            m.seq = m.seq.wrapping_add(n as u16);
            m.sealer.advance(n as u64);
        }
    }
}

/// saundo's capture cushion for Windows audio arriving in blocks.
/// Reducing it lowers startup latency and leaves less room for jitter.
const CAPTURE_CUSHION_MS: usize = 50;
const CUSHION_FRAMES: usize = crate::WIRE_SAMPLE_RATE as usize * CAPTURE_CUSHION_MS / 1000;
/// Rate adjustment in either direction. Zero disables capture steering.
const MAX_STEER_PPM: f64 = 500.0;
/// Proportional gain (ppm/frame) and integral gain (ppm/frame/second).
/// Zeroing either removes that term. The integral tracks a sustained
/// difference between capture and receiver rates.
const STEER_KP: f64 = 0.6;
const STEER_KI: f64 = 0.012;
/// Re-anchor on a time step as well as an election (tuxplay's 20 ms).
const REANCHOR_STEP_NS: u64 = 20_000_000;
/// Confirm a step on distinct filtered measurements. One re-anchors on the first.
const REANCHOR_MEASUREMENTS: usize = 3;

#[derive(Default)]
struct CaptureSteering {
    integral: f64,
    fraction: f64,
}
impl CaptureSteering {
    fn input_frames(&mut self, available: usize) -> usize {
        let error = available as f64 - CUSHION_FRAMES as f64;
        let dt = FRAMES_PER_PACKET as f64 / crate::WIRE_SAMPLE_RATE as f64;
        self.integral = (self.integral + error * dt * STEER_KI).clamp(-MAX_STEER_PPM, MAX_STEER_PPM);
        let ppm = (error * STEER_KP + self.integral).clamp(-MAX_STEER_PPM, MAX_STEER_PPM);
        self.fraction += FRAMES_PER_PACKET as f64 * ppm / 1e6;
        let correction = self.fraction.trunc();
        self.fraction -= correction;
        (FRAMES_PER_PACKET as isize + correction as isize) as usize
    }

    /// Consume the whole input interval. Interpolate both channels on the
    /// same fractional positions, retaining the endpoints at packet seams.
    fn packet(&mut self, ring: &mut Vec<i16>) -> Vec<i16> {
        let frames = self.input_frames(ring.len() / 2);
        let input: Vec<_> = ring.drain(..frames * 2).collect();
        if frames == FRAMES_PER_PACKET { return input; }
        let mut out = Vec::with_capacity(FRAMES_PER_PACKET * 2);
        let denom = (FRAMES_PER_PACKET - 1) as i32;
        for f in 0..FRAMES_PER_PACKET {
            let pos = f * (frames - 1);
            let i = pos / (FRAMES_PER_PACKET - 1);
            let frac = (pos % (FRAMES_PER_PACKET - 1)) as i32;
            for ch in 0..2 {
                let a = i32::from(input[2*i+ch]);
                let b = i32::from(input[2*(i+1).min(frames-1)+ch]);
                out.push((a + (b-a)*frac/denom) as i16);
            }
        }
        out
    }
}

/// RTP advances at exactly the wire sample rate in grandmaster time. Use
/// the latest mapping to invert that slot to a local monotonic deadline.
/// On an election, carry the *scheduled local slot* into the new epoch.
#[derive(Default)]
struct SlotClock {
    anchor: Option<(u64, u64)>, // slot, receiver time
    map: Option<ClockMap>,
    step_direction: Option<std::cmp::Ordering>,
    // The last measurement evaluated, independent of media slot cadence.
    last_measurement: Option<u64>,
    step_count: usize,
    reanchored: bool,
}
impl SlotClock {
    fn stamp(&self, slot: u64) -> Option<(u64, u64)> {
        let (first, time) = self.anchor?;
        let elapsed = (packet_duration().as_nanos() as u64).saturating_mul(slot - first);
        Some((self.map?.gm, time.saturating_add(elapsed)))
    }

    fn update_map(&mut self, new: ClockMap, previous: u64, target: u64, slot: u64) {
        let peer = new.peer_at(previous);
        let election = self.map.is_none_or(|old| old.gm != new.gm);
        if !election && peer.abs_diff(target) > REANCHOR_STEP_NS {
            if self.last_measurement == Some(new.measured_at) { return; }
            self.last_measurement = Some(new.measured_at);
            let direction = Some(peer.cmp(&target));
            if self.step_direction != direction { self.step_count = 0; }
            self.step_direction = direction;
            self.step_count += 1;
            if self.step_count < REANCHOR_MEASUREMENTS { return; }
        }
        if election || self.step_count >= REANCHOR_MEASUREMENTS {
            self.reanchored = self.map.is_some();
            self.anchor = Some((slot, peer));
        }
        self.step_direction = None;
        self.step_count = 0;
        self.last_measurement = Some(new.measured_at);
        self.map = Some(new);
    }

    fn deadline(&mut self, timeline: &PtpTimeline, start: Instant, slot: u64, now: Instant) -> Instant {
        let period = packet_duration().as_nanos() as u64;
        let fallback = timeline.our_ns_at(start).saturating_add(period.saturating_mul(slot));
        let (anchor_slot, origin) = self.anchor.unwrap_or((slot, 0));
        let target = origin.saturating_add(period.saturating_mul(slot - anchor_slot));
        let previous = self.map.map_or(fallback, |m| m.local_at(target));
        if timeline.mode() == ClockMode::Follow {
            if let (Some(new), true) = timeline.followed_map(now) {
                self.update_map(new, previous, target, slot);
            }
        }
        if let (Some((_, target)), Some(map)) = (self.stamp(slot), self.map) {
            timeline.instant_at(map.local_at(target))
        } else {
            timeline.instant_at(previous)
        }
    }
}

pub(crate) const PTP_FOLLOW_RECEIVER: &str = "ptp_follow_receiver";
pub(crate) const PAIR_IDLE_RESUME: &str = "pair_idle_resume";

/// saundo observed a native pair wedged after long quiet despite healthy
/// replies. None keeps the session warm indefinitely. A single stays warm.
const PAIR_SILENCE_REBUILD: Option<Duration> = Some(Duration::from_secs(30 * 60));

struct PairSilence { last_sound: Instant, pair: bool }
impl PairSilence {
    fn resumes_after_idle(&mut self, sounding: bool, now: Instant) -> bool {
        if !self.pair || !sounding { return false; }
        let quiet = now.saturating_duration_since(self.last_sound);
        self.last_sound = now;
        PAIR_SILENCE_REBUILD.is_some_and(|limit| quiet > limit)
    }
}

/// Everything the media thread owns.
pub struct RealtimeRun {
    pub samples: Arc<crate::volume_sync::ReceiverAudio>,
    pub group: RealtimeGroup,
    pub codec: RealtimeCodec,
    pub samples_rx: Receiver<PcmFrame>,
    pub stop_flag: Arc<AtomicBool>,
    pub faults: FaultSlot,
    pub name: String,
}

pub fn spawn(run: RealtimeRun) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("stream-to-speaker-ap2-realtime:{}", run.name))
        .spawn(move || run_realtime(run))
}

fn append_samples(ring: &mut Vec<i16>, frame: &PcmFrame) {
    let bytes = &**frame.0;
    ring.extend(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
}

fn run_realtime(run: RealtimeRun) {
    run_realtime_with(run, |socket, packet, to| socket.send_to(packet, to))
}

/// [`run_realtime`], each member's packet handed to `send` with the
/// member's audio socket and address (tests stand in for the network with
/// it).
fn run_realtime_with(
    run: RealtimeRun,
    send: impl FnMut(&UdpSocket, &[u8], SocketAddr) -> std::io::Result<usize>,
) {
    run_with_idle_clock(run, Instant::now, send);
}

fn run_with_idle_clock(
    mut run: RealtimeRun,
    idle_now: impl Fn() -> Instant,
    mut send: impl FnMut(&UdpSocket, &[u8], SocketAddr) -> std::io::Result<usize>,
) {
    #[cfg(windows)]
    let _flows: Vec<_> = run.group.members.iter().filter_map(|m| super::windows_media::MediaFlow::request(&m.audio_socket, m.data_addr)).collect();
    #[cfg(windows)]
    let _period = super::windows_media::Period::request();
    let _class = pacing::sender_thread_class("AirPlay 2 realtime sender");
    let mut encoder = PayloadEncoder::new(run.codec);
    let stereo = FRAMES_PER_PACKET * 2;
    let packet = packet_duration();
    let skip_after = run.group.skip_after();
    let mut ring: Vec<i16> = Vec::with_capacity(stereo * 4);
    let mut slot: u64 = 0;
    let mut played = false;
    let mut silence_packets: u64 = 0;
    let mut late_recoveries: u64 = 0;
    let mut got_real_audio = false;
    let mut idle_warned = false;
    let mut disconnected = false;

    // Drop audio queued during the handshake — paced sending never drains
    // a backlog, so it would be permanent latency.
    while run.samples_rx.try_recv().is_ok() {}

    let mut start = Instant::now();
    let mut schedule = SlotClock::default();
    let mut steering = CaptureSteering::default();
    let mut silence = PairSilence { last_sound: idle_now(), pair: run.group.members.len() > 1 };
    let mut primed = false;
    let mut refilling = false;
    if run.group.timeline.mode() == ClockMode::Serve {
        start += pacing::startup_cushion();
        run.group.send_sync(start, Instant::now());
    }
    info!(
        "AirPlay 2 realtime {} stream to {} member(s) started (rtptime {})",
        run.codec.label(),
        run.group.members.len(),
        run.group.rtptime
    );

    while !run.stop_flag.load(Ordering::Acquire) {
        let following = run.group.timeline.mode() == ClockMode::Follow;
        if following && !primed {
            if ring.len() < CUSHION_FRAMES * 2 {
                match run.samples_rx.recv_timeout(pacing::WAIT_SLICE) {
                    Ok(f) => append_samples(&mut ring, &f),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }
            start = Instant::now();
            slot = 0;
            schedule = SlotClock::default();
            run.group.last_sync = None;
            primed = true;
        }
        if following && run.group.first_sync && !run.group.timeline.clock_status(Instant::now()).ready {
            std::thread::sleep(pacing::WAIT_SLICE);
            start = Instant::now();
            continue;
        }
        let mut deadline = schedule.deadline(&run.group.timeline, start, slot, Instant::now());

        // Scheduler stall: skip the expired slots on every member.
        let behind = Instant::now().saturating_duration_since(deadline);
        let skip = slots_to_skip(behind, packet, skip_after);
        if skip > 0 {
            run.group.skip(skip);
            slot += skip;
            deadline = schedule.deadline(&run.group.timeline, start, slot, Instant::now());
            ring.clear();
            while run.samples_rx.try_recv().is_ok() {}
            late_recoveries += 1;
            warn!(
                "AirPlay 2 {}: sender_late_recovered — {:.0} ms behind, skipped {} slot(s) on every member",
                run.name,
                behind.as_secs_f64() * 1000.0,
                skip
            );
            if following { refilling = true; }
            else { run.group.send_sync(deadline, Instant::now()); }
        }

        if following && (skip > 0 || schedule.reanchored) {
            if let Err(e) = run.group.flush_for_anchor() {
                run.faults.raise(Ap2Fault::new("flush_failed", FaultChannel::Control, true, format!("AP2 FLUSH: {e}")));
                break;
            }
            // FLUSH can take longer than a slot. Establish the new mapping only after its reply.
            start = Instant::now() + pacing::startup_cushion();
            slot = 0;
            schedule = SlotClock::default();
            continue;
        }

        // Gather a packet's worth of audio, or give up at the deadline and
        // fill silence so the timeline stays glued to wall-clock.
        loop {
            loop {
                match run.samples_rx.try_recv() {
                    Ok(f) => append_samples(&mut ring, &f),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            let needed = if slot == 0 && !following { pacing::START_CUSHION_PACKETS as usize } else { 1 };
            if disconnected || ring.len() >= stereo * needed {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match run.samples_rx.recv_timeout((deadline - now).min(pacing::WAIT_SLICE)) {
                Ok(f) => append_samples(&mut ring, &f),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => disconnected = true,
            }
            if run.stop_flag.load(Ordering::Acquire) {
                break;
            }
        }
        if run.stop_flag.load(Ordering::Acquire) || (disconnected && ring.len() < stereo) {
            break;
        }
        if !got_real_audio && !idle_warned && start.elapsed() > Duration::from_secs(3) {
            warn!(
                "AirPlay 2: no audio from the source after 3s — is something playing with \
                 Stream To Speaker selected as the Windows output device? (streaming silence \
                 to keep the timeline anchored)"
            );
            idle_warned = true;
        }
        // Bound the capture backlog (~32 ms beyond the audio of the slots
        // the sender is late for) so underrun-inserted silence can't make
        // latency creep, while the late slots of a stall shorter than
        // `skip_after` keep their audio (pacing::cap_backlog).
        if !following {
            pacing::cap_backlog(&mut ring, stereo, Instant::now().saturating_duration_since(deadline));
        }
        let mut samples: Vec<i16> = if following {
            // Keep the elected timeline running through a capture gap. Allow a
            // cushion to accumulate again while transmitting encoded silence.
            if ring.len() < stereo + 2 { refilling = true; }
            if refilling && ring.len() < CUSHION_FRAMES * 2 {
                silence_packets += 1;
                vec![0; stereo]
            } else {
                refilling = false;
                got_real_audio = true;
                steering.packet(&mut ring)
            }
        } else if ring.len() >= stereo {
            got_real_audio = true;
            ring.drain(..stereo).collect()
        } else {
            silence_packets += 1;
            vec![0i16; stereo]
        };
        let sounding = crate::silence::has_sound(&samples);
        if silence.resumes_after_idle(sounding, idle_now()) {
            run.faults.raise(Ap2Fault::new(PAIR_IDLE_RESUME, FaultChannel::Media, true, PAIR_IDLE_RESUME));
            break;
        }
        run.samples.apply(&mut samples);
        let payload = encoder.encode(&samples);

        // Pace to the slot in short steps.
        pacing::sleep_until_in_slices(deadline, pacing::WAIT_SLICE);
        let now = Instant::now();
        if run.group.sync_due(now) || (following && schedule.map.map(|m| m.gm) != run.group.sync_gm) {
            // Some receivers start announcing only after stream SETUP. End
            // this serving attempt so the new connection can subscribe
            // and acquire the elected clock before its own stream SETUP.
            if !following && (run.group.switch_on_own_clock || run.group.clock_observer.is_some()) {
                use super::evidence::{ClockEvent, PtpContact};
                match run.group.timeline.peer_contact(now) {
                    PtpContact::KeepsOwn if run.group.switch_on_own_clock => {
                        if let Some(observer) = &run.group.clock_observer { observer(ClockEvent::Learned(ClockMode::Follow)); }
                        run.faults.raise(Ap2Fault::new(PTP_FOLLOW_RECEIVER, FaultChannel::Control, true, "PTP grandmaster changed"));
                        break;
                    }
                    PtpContact::Follows => {
                        if let Some(observer) = run.group.clock_observer.take() { observer(ClockEvent::Learned(ClockMode::Serve)); }
                    }
                    PtpContact::KeepsOwn | PtpContact::Neither => {}
                }
            }
            run.group.send_sync_at(deadline, now, schedule.stamp(slot));
            if following && run.group.first_sync { continue; }
        }
        if let Err(f) = run.group.send_slot_with(&payload, deadline, sounding, &mut send) {
            if !run.stop_flag.load(Ordering::Acquire) {
                run.faults.raise(f);
            }
            break;
        }
        if !std::mem::replace(&mut played, true) {
            run.faults.note_playing();
        }
        slot += 1;
    }
    for m in &run.group.members {
        info!(
            "AirPlay 2 {}: realtime sender stopped — {} packets, {} send errors",
            m.name, m.packets, m.health.errors
        );
    }
    info!(
        "AirPlay 2 {}: {} silence-filled packets, {} late recoveries",
        run.name, silence_packets, late_recoveries
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::timing::ResendStats;

    fn member(name: &str, seq: u16) -> (MemberLink, UdpSocket, UdpSocket) {
        let data_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let ctrl_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        data_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        ctrl_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let control_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        control_socket.set_nonblocking(true).unwrap();
        let link = MemberLink {
            rtsp: None,
            traffic: Default::default(),
            render_time: Duration::ZERO,
            name: name.into(),
            audio_socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
            data_addr: data_rx.local_addr().unwrap(),
            control_socket,
            control_addr: ctrl_rx.local_addr().unwrap(),
            sealer: AudioSealer::new(&[name.len() as u8; 32], seq),
            seq,
            ssrc: seq as u32 * 7,
            latency_samples: 8820,
            retransmit: Retransmitter::new(
                "127.0.0.1".parse().unwrap(),
                Arc::new(ResendStats::default()),
                name.into(),
            ),
            health: SendHealth::new(Instant::now()),
            packets: 0,
        };
        (link, data_rx, ctrl_rx)
    }

    fn recv(sock: &UdpSocket) -> Vec<u8> {
        let mut buf = [0u8; 2048];
        let n = sock.recv(&mut buf).unwrap();
        buf[..n].to_vec()
    }

    #[test]
    fn only_a_native_pair_rebuilds_on_sound_after_thirty_quiet_minutes() {
        let start = Instant::now();
        for pair in [true, false] {
            let mut state = PairSilence { last_sound: start, pair };
            let limit = Duration::from_secs(1800);
            assert!(!state.resumes_after_idle(true, start + limit));
            assert!(!state.resumes_after_idle(false, start + limit * 2 + Duration::from_secs(1)));
            assert_eq!(state.resumes_after_idle(true, start + limit * 2 + Duration::from_secs(2)), pair);
            assert!(!state.resumes_after_idle(true, start + limit * 2 + Duration::from_secs(3)));
        }
    }

    #[test]
    fn first_sound_retires_the_idle_pairs_media_session() {
        let (a, left, left_control) = member("left", 10);
        let (b, right, _right_control) = member("right", 20);
        let clock = PtpMasterClock::new();
        let traffic = a.traffic.stats.clone();
        let group = RealtimeGroup::new(vec![a,b], 1, clock.clone(), 1);
        let (tx, samples_rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "pair".into());
        let run = RealtimeRun { samples: Default::default(), group, codec: RealtimeCodec::Pcm, samples_rx,
            stop_flag: stop.clone(), faults: faults.clone(), name: "pair".into() };
        let now = std::cell::Cell::new(Instant::now());
        let mut count = 0;
        let before_start = clock.ns_at(Instant::now());
        run_with_idle_clock(run, || now.get(), |socket, packet, to| {
            count += 1;
            if count == 2 {
                now.set(now.get() + Duration::from_secs(1801));
                let mut capture = crate::audio_source::AudioPacket {
                    samples: vec![0; FRAMES_PER_PACKET * 2], sample_rate: 44100, channels: 2,
                    timestamp_qpc: 0, stream_position: 0, flags: 0,
                };
                crate::silence::SilenceDetector::new(1, true).process(&mut capture);
                let bytes = capture.samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>();
                assert!(bytes.iter().any(|&b| b != 0));
                assert!(!crate::silence::pcm_has_sound(&bytes));
                tx.send(PcmFrame(Arc::new(bytes))).unwrap();
            }
            if count == 4 {
                tx.send(PcmFrame(Arc::new(vec![1; FRAMES_PER_PACKET * 4]))).unwrap();
            }
            if count > 4 { stop.store(true, Ordering::Release); }
            socket.send_to(packet,to)
        });
        let sync = recv(&left_control);
        let first_slot = u64::from_be_bytes(sync[8..16].try_into().unwrap());
        assert!(first_slot >= before_start + 3 * packet_duration().as_nanos() as u64);
        assert_eq!(count, 4, "both members receive the capture noise until sound resumes");
        assert_eq!(traffic.loss().sounding, 0);
        for (socket, key) in [(left,4), (right,5)] {
            assert_eq!(crate::airplay::test_audio::open_audio(&[key;32], &recv(&socket)), vec![0; FRAMES_PER_PACKET * 4]);
        }
        let fault = faults.get().expect("pair session ended");
        assert!(fault.retryable && fault.code == "pair_idle_resume");
    }

    #[test]
    #[ignore = "open: after a long idle the pair is rebuilt when sound returns, and a sound shorter than the rebuild is lost"]
    fn both_pair_members_receive_the_one_sound_that_ends_a_long_idle() {
        let hub = crate::http_server::StreamHub::new();
        let now = std::cell::Cell::new(Instant::now());
        let mut heard = [false; 2];
        let mut input = vec![0; FRAMES_PER_PACKET * 4];
        let marker = [24_000i16, -12_000];
        for (bytes, sample) in input[..4].chunks_exact_mut(2).zip(marker) {
            bytes.copy_from_slice(&sample.to_le_bytes());
        }
        let impulse = PcmFrame(Arc::new(input));
        let on_wire = [marker[0].to_be_bytes(), marker[1].to_be_bytes()].concat();
        for attempt in 0..2 {
            let (left, _left_media, _left_control) = member("left", 10);
            let (right, _right_media, _right_control) = member("right", 20);
            let left_addr = left.data_addr;
            let group = RealtimeGroup::new(vec![left, right], 1, PtpMasterClock::new(), 1);
            let stop = Arc::new(AtomicBool::new(false));
            let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "idle pair".into());
            let run = RealtimeRun { samples: Default::default(), group, codec: RealtimeCodec::Pcm, samples_rx: hub.subscribe(),
                stop_flag: stop.clone(), faults: faults.clone(), name: "idle pair".into() };
            let mut sent = 0;
            run_with_idle_clock(run, || now.get(), |_, packet, to| {
                let side = usize::from(to != left_addr);
                let key = if side == 0 { 4 } else { 5 };
                let pcm = crate::airplay::test_audio::open_audio(&[key; 32], packet);
                heard[side] |= pcm.chunks_exact(4).any(|frame| frame == on_wire.as_slice());
                sent += 1;
                if attempt == 0 && sent == 2 {
                    now.set(now.get() + Duration::from_secs(1801));
                    hub.publish(impulse.clone());
                }
                if sent >= 20 { stop.store(true, Ordering::Release); }
                Ok(packet.len())
            });
            // The app reconnects on this fault with a fresh subscription to the same hub.
            if !faults.get().is_some_and(|f| f.retryable && f.code == PAIR_IDLE_RESUME) { break; }
        }
        assert_eq!(heard, [true, true], "members that received the waking impulse across the reconnect: {heard:?}");
    }

    #[test]
    fn a_pair_member_repeats_its_sealed_original_and_stops_repairs_before_render() {
        use crate::airplay::loss::LossHistory;
        let (mut left, left_media, left_control) = member("Left", 65535);
        let (right, right_media, _) = member("Right", 10);
        let history = LossHistory::default();
        let old = history.start("left".into(), 200);
        let mut repair = Retransmitter::new(left.data_addr.ip(), old.stats.clone(), "Left".into());
        old.stats.originals.store(100, Ordering::Relaxed);
        let request = [0x80, 0xd5, 0, 1, 0xff, 0xff, 0, 1];
        assert!(repair.intake(&request, left.control_addr));
        left.traffic = history.start("left".into(), 200);
        left.render_time = Duration::from_millis(69);
        left.retransmit = Retransmitter::new(left.data_addr.ip(), left.traffic.stats.clone(), "Left".into());
        let mut group = RealtimeGroup::new(vec![left,right], 0, PtpMasterClock::new(), 1);
        let slot = Instant::now();
        group.send_slot(&[0xcd; 33], slot).unwrap();
        let original = recv(&left_media);
        assert_eq!(&original[..4], &[0x80,0xe0,0xff,0xff]);
        assert_eq!(recv(&left_media), original);
        assert_eq!(&recv(&right_media)[..4], &[0x80,0xe0,0,10]);
        right_media.set_nonblocking(true).unwrap();
        assert_eq!(right_media.recv(&mut [0; 64]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let left = &mut group.members[0];
        for (ms, replies) in [(130,1), (131,0)] {
            assert!(left.retransmit.intake(&request, left_control.local_addr().unwrap()));
            let mut sent = 0;
            left.retransmit.drain(slot + Duration::from_millis(ms), |reply,_| {
                assert_eq!(&reply[4..], original);
                sent += 1;
                Ok(())
            });
            assert_eq!(sent, replies);
        }
        assert_eq!(left.traffic.stats.loss().expired, 1);
    }

    /// Decode fresh media only when the anchor maps its RTP slot to this
    /// HomePod's own time. "heard" is a stand-in condition, never telemetry.
    fn accepts_sync(sync: &[u8], head: u32, gm: u64, peer_slot: u64) -> bool {
        sync.len() == 28 && sync[1] == 0xd7 && sync[2..4] == [0, 6]
            && sync[4..8] == head.to_be_bytes()
            && sync[16..20] == head.wrapping_sub(8820).to_be_bytes()
            && sync[20..28] == gm.to_be_bytes()
            && u64::from_be_bytes(sync[8..16].try_into().unwrap()).abs_diff(peer_slot) < 200_000
    }

    #[test]
    fn pair_hears_the_nonleaders_clock_and_reanchors_together() {
        hears_after_election(true);
    }

    #[test]
    fn single_homepod_hears_again_after_its_grandmaster_changes() {
        hears_after_election(false);
    }

    fn hears_after_election(pair: bool) {
        use crate::airplay::ap2_ptp::clock_peer::ClockPod;
        let mut pod = ClockPod::new(pair, 46);
        let (left, left_data, left_ctrl) = member("left", 42);
        let (right, right_data, right_ctrl) = member("right", 321);
        let mut members = vec![left];
        let mut receivers = vec![("left", left_data, left_ctrl)];
        if pair { members.push(right); receivers.push(("right", right_data, right_ctrl)); }
        let mut g = RealtimeGroup::on_timeline(members, 100, pod.timeline.clone());
        let mut schedule = SlotClock::default();
        let start = pod.timeline.instant_at(500_000_000);
        for round in 0..2 {
            let epoch = round * 500_000_000;
            if round == 1 {
                g.skip(59);
                pod.change_clock(epoch);
                assert!(!pod.timeline.clock_status(pod.timeline.instant_at(epoch)).ready);
                let last_sync = g.last_sync;
                g.send_sync(start, pod.timeline.instant_at(epoch));
                assert_eq!(g.last_sync, last_sync, "no sync using the previous epoch");
            }
            for tick in 0..3 { pod.tick(epoch + tick * 125_000_000); }
            let slot = schedule.deadline(&pod.timeline, start, round * 60, pod.timeline.instant_at(epoch + 300_000_000));
            let expected = start + packet_duration() * (round as u32 * 60);
            assert!(slot.max(expected) - slot.min(expected) < Duration::from_millis(1));
            let now = slot + Duration::from_millis(6);
            let head = g.rtptime;
            g.send_sync_at(slot, now, schedule.stamp(round * 60));
            g.send_slot(&pcm_be_payload(&[123; 704]), slot).unwrap();
            for (name, data, ctrl) in &receivers {
                assert!(accepts_sync(&recv(ctrl), head, pod.gm, pod.time(pod.timeline.our_ns_at(slot))));
                let pkt = recv(data);
                assert_eq!(pkt[4..8], head.to_be_bytes());
                let audio = crate::airplay::test_audio::open_audio(&[name.len() as u8; 32], &pkt);
                assert!(audio.chunks_exact(2).all(|s| s == [0, 123]));
            }
        }
    }

    #[test]
    fn a_clock_step_requires_consecutive_distinct_filtered_measurements() {
        let mut schedule = SlotClock::default();
        let base = ClockMap { gm: 7, local: 0, measured_at: 0, offset: 100_000_000, ppm: 0.0, rate_measured: false };
        schedule.update_map(base, 0, 0, 0);
        let measurement = |t, offset| ClockMap { local: t, measured_at: t, offset, ..base };
        let mut apply = |t, offset| {
            schedule.update_map(measurement(t, offset), t, base.peer_at(t), t);
            (schedule.map.unwrap().offset, schedule.reanchored)
        };
        assert_eq!(apply(1, 125_000_000), (base.offset, false));
        for _ in 0..10 { assert_eq!(apply(1, 125_000_000), (base.offset, false)); }
        assert_eq!(apply(2, base.offset), (base.offset, false));
        assert_eq!(apply(3, 75_000_000), (base.offset, false));
        assert_eq!(apply(4, 125_000_000), (base.offset, false));
        assert_eq!(apply(5, 125_000_000), (base.offset, false));
        assert_eq!(apply(6, 125_000_000), (125_000_000, true));
    }

    #[test]
    fn follower_splices_capture_silence_and_flushes_before_a_new_anchor() {
        use super::super::ap2_ptp::clock_peer::ClockPod;
        use super::super::test_peers::{read_request_headers, reply};
        use std::io::BufReader;
        use std::net::TcpListener;
        let mut pod = ClockPod::new(false, 0);
        for i in 0..3 { pod.tick(i * 125_000_000); }
        let (mut link, _media, ctrl) = member("solo", 10);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let rtsp = super::super::ap2_rtsp::Ap2Rtsp::connect(addr.ip(), addr.port(), addr.ip(), Duration::from_secs(1)).unwrap();
        link.rtsp = Some(Arc::new(std::sync::Mutex::new(rtsp)));
        let flushed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = flushed.clone();
        let receiver = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            while let Some((line, seq, headers, _)) = read_request_headers(&mut reader) {
                if line.starts_with("FLUSH ") {
                    let info = headers.into_iter().find(|(h, _)| h == "rtp-info").unwrap().1;
                    requests.lock().unwrap().push(info);
                }
                reply(&mut sock, seq, "200 OK", &[]);
            }
        });
        let group = RealtimeGroup::on_timeline(vec![link], 500, pod.timeline.clone());
        let (tx, samples_rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let run = RealtimeRun { samples: Default::default(), group, codec: RealtimeCodec::Pcm, samples_rx, stop_flag: stop.clone(),
            faults: FaultSlot::new(Arc::new(AtomicBool::new(false)), "gap".into()), name: "gap".into() };
        let block = PcmFrame(Arc::new(vec![1; CUSHION_FRAMES * 4]));
        let prime = tx.clone();
        let first = block.clone();
        let guard = stop.clone();
        let feeder = std::thread::spawn(move || {
            // Keep offering a first block until the media thread has passed its startup drain.
            for _ in 0..3 {
                std::thread::sleep(Duration::from_millis(10));
                if prime.send(first.clone()).is_err() { return; }
            }
            let end = Instant::now() + Duration::from_secs(3);
            while !guard.load(Ordering::Acquire) && Instant::now() < end { std::thread::sleep(Duration::from_millis(10)); }
            guard.store(true, Ordering::Release);
        });
        ctrl.set_nonblocking(true).unwrap();
        let mut quiet = 0;
        let mut stall = false;
        let mut resumed = false;
        let mut expected = 500u32;
        run_realtime_with(run, |_, pkt, _| {
            let seq = u16::from_be_bytes(pkt[2..4].try_into().unwrap());
            let head = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
            let mut sync = [0; 64];
            let mut first_sync = None;
            while ctrl.recv(&mut sync).is_ok() {
                if sync[0] == 0x90 {
                    first_sync = Some(u32::from_be_bytes(sync[4..8].try_into().unwrap()));
                }
            }
            if stall {
                assert!(head.wrapping_sub(expected) >= FRAMES_PER_PACKET as u32);
                assert_eq!(pkt[1], 0xe0);
                assert_eq!(first_sync, Some(head));
                assert_eq!(*flushed.lock().unwrap(), [format!("seq={seq};rtptime={head}")]);
                resumed = true;
                stop.store(true, Ordering::Release);
            } else {
                assert_eq!(head, expected);
                assert_eq!(first_sync, (head == 500).then_some(head));
                assert!(flushed.lock().unwrap().is_empty());
                let samples = super::super::test_audio::open_audio(&[4; 32], pkt);
                if samples.iter().all(|b| *b == 0) {
                    quiet += 1;
                    if quiet == 4 { tx.send(block.clone()).unwrap(); }
                } else if quiet >= 4 {
                    stall = true;
                    std::thread::sleep(Duration::from_millis(180));
                }
            }
            expected = head.wrapping_add(FRAMES_PER_PACKET as u32);
            Ok(pkt.len())
        });
        feeder.join().unwrap();
        receiver.join().unwrap();
        assert!(resumed, "the receiver resumed after both gaps");
    }

    #[test]
    fn fast_homepod_hears_an_hour_without_losing_its_200ms_lead() {
        use crate::airplay::ap2_ptp::clock_peer::ClockPod;
        let mut pod = ClockPod::new(false, 46);
        let (link, _data, ctrl) = member("solo", 42);
        let mut g = RealtimeGroup::on_timeline(vec![link], u32::MAX - 1000, pod.timeline.clone());
        let start_ns = 500_000_000;
        let start = pod.timeline.instant_at(start_ns);
        let mut next_tick = 0;
        let mut now = start;
        let mut schedule = SlotClock::default();
        let mut steering = CaptureSteering::default();
        let mut ring = vec![123i16; 2 * CUSHION_FRAMES];
        let mut capture_blocks = 0;
        let mut heard = 0u64;
        let mut accepted = false;
        let mut slot = 0;
        loop {
            let local = pod.timeline.our_ns_at(now);
            while next_tick <= local {
                pod.tick(next_tick);
                next_tick += 125_000_000;
            }
            let due = schedule.deadline(&pod.timeline, start, slot, now);
            let host = pod.timeline.our_ns_at(due);
            if host - start_ns >= 3_600_000_000_000 { break; }
            // The PC supplies 441 stereo frames per 10 ms of PC time.
            let blocks = (host - start_ns) / 10_000_000;
            ring.resize(ring.len() + (blocks - capture_blocks) as usize * 882, 123);
            capture_blocks = blocks;
            assert!((353..4410).contains(&(ring.len()/2)), "capture backlog at slot {slot}");
            let samples = steering.packet(&mut ring);
            let media = pcm_be_payload(&samples);
            let wake = due + Duration::from_millis(2);
            if g.sync_due(wake) {
                g.send_sync_at(due, wake, schedule.stamp(slot));
                accepted = accepts_sync(&recv(&ctrl), g.rtptime, pod.gm, pod.time(host));
            }
            let head = g.rtptime;
            g.send_slot_with(&media, due, true, &mut |_, packet, _| {
                if accepted && packet[4..8] == head.to_be_bytes() {
                    let audio = crate::airplay::test_audio::open_audio(&[4; 32], packet);
                    assert_eq!(audio.len(), 1408);
                    assert!(audio.chunks_exact(2).all(|s| s == [0, 123]), "silence at slot {slot}");
                    heard += FRAMES_PER_PACKET as u64;
                }
                Ok(packet.len())
            }).unwrap();
            let elapsed = pod.time(host) - pod.time(start_ns);
            let consumed = elapsed as i128 * 44_100 / 1_000_000_000;
            let lead = 8820 + heard as i128 - FRAMES_PER_PACKET as i128 - consumed;
            assert!((8800..8840).contains(&lead), "speaker lead {lead} frames at slot {slot}");
            slot += 1;
            now = due;
        }
        assert_eq!(heard, slot * FRAMES_PER_PACKET as u64);
        assert!(slot > 450_000);
        assert!((pod.timeline.clock_status(now).drift_ppm.unwrap() - 46.0).abs() < 0.1);
    }

    #[test]
    fn late_keeper_reconnects_as_a_follower_even_before_its_mode_is_saved() {
        use crate::airplay::evidence::{next_homepod_clock, EvidenceProbe, KEEPS_OWN_CLOCK_AFTER};
        let (link, _data, _ctrl) = member("late", 11);
        let ip = link.data_addr.ip();
        let timeline = PtpTimeline::new(PtpMasterClock::new(), 55)
            .served_since(&[ip], Instant::now() - KEEPS_OWN_CLOCK_AFTER);
        let evidence = EvidenceProbe::homepod(timeline.clone());
        let group = RealtimeGroup::on_timeline(vec![link], 9000, timeline.clone());
        let (_capture, samples_rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "late".into());
        let run = RealtimeRun { samples: Default::default(),
            group, codec: RealtimeCodec::Pcm, samples_rx, stop_flag: stop.clone(), faults: faults.clone(), name: "late".into(),
        };
        let mut count = 0;
        run_realtime_with(run, |_, pkt, _| {
            count += 1;
            timeline.note_receiver_announce(ip, 95);
            if count > 50 { stop.store(true, Ordering::Release); }
            Ok(pkt.len())
        });
        let fault = faults.get().expect("the serving session must end");
        assert!(fault.retryable && fault.code == "ptp_follow_receiver");
        assert_eq!(next_homepod_clock(Some(evidence.read()), Some(ClockMode::Serve)), Some(ClockMode::Follow));
        assert_eq!(next_homepod_clock(None, None), None);
    }

    /// The count of slots skipped, for a given threshold (the group's own
    /// comes from its delay: see the next test).
    #[test]
    fn skip_math() {
        let p = packet_duration();
        let threshold = Duration::from_millis(60);
        assert_eq!(slots_to_skip(Duration::from_millis(59), p, threshold), 0);
        for stall_ms in [80u64, 200, 500] {
            let behind = Duration::from_millis(stall_ms);
            let k = slots_to_skip(behind, p, threshold);
            // After skipping, the next deadline is within 8 ms of now.
            let next_deadline_lag = behind.saturating_sub(p.saturating_mul(k as u32));
            assert!(next_deadline_lag < p, "{stall_ms} ms → {k} slots");
            assert!(p.as_millis() <= 8);
        }
    }

    /// A stall skips late slots only once the group is more than half its
    /// shortest member delay behind: a HomePod at 2 s sends the late slots
    /// of a 200 ms stall (a fixed 60 ms skipped them), a pair whose shorter
    /// delay is 200 ms sends those of an 80 ms stall and skips at 120 ms.
    /// (What the late slots carry: the next test.)
    #[test]
    fn late_slots_are_skipped_only_past_half_the_delay() {
        let p = packet_duration();
        let ms = Duration::from_millis;
        let (mut deep, _, _) = member("deep", 1);
        deep.latency_samples = 88_200;
        let solo = RealtimeGroup::new(vec![deep], 0, PtpMasterClock::new(), 1);
        assert_eq!(solo.skip_after(), ms(1000));
        assert_eq!(slots_to_skip(ms(200), p, solo.skip_after()), 0);
        assert_eq!(slots_to_skip(ms(1200), p, solo.skip_after()), 150);

        let (mut deep, _, _) = member("deep", 1);
        deep.latency_samples = 88_200;
        let (short, _, _) = member("short", 2);
        let pair = RealtimeGroup::new(vec![deep, short], 0, PtpMasterClock::new(), 1);
        assert_eq!(pair.skip_after(), ms(100));
        assert_eq!(slots_to_skip(ms(80), p, pair.skip_after()), 0);
        assert_eq!(slots_to_skip(ms(120), p, pair.skip_after()), 15);
    }

    /// Held up for less than half the delay, the running profile sends the
    /// late slots at once, each with the audio that queued for it
    /// meanwhile, and the HomePod hears all of it: every frame in order, and
    /// the slots after the stall carry audio, not silence. At the default
    /// 200 ms and at 2 s.
    #[test]
    fn a_stall_shorter_than_half_the_delay_keeps_its_audio() {
        use crate::airplay::test_audio::{assert_late_slots_carried_their_audio, feed_marked, marked_start, open_audio};
        const STALLED: usize = 30;
        let ms = Duration::from_millis;
        for (latency_samples, stall) in [(8_820, ms(50)), (88_200, ms(200))] {
            let (mut a, a_data, _a_ctrl) = member("solo", 10);
            a.latency_samples = latency_samples;
            let key = [4u8; 32]; // member() keys a member by its name's length
            let group = RealtimeGroup::new(vec![a], 0x1000, PtpMasterClock::new(), 0x77);
            let (samples, samples_rx) = crossbeam_channel::unbounded::<PcmFrame>();
            let stop = Arc::new(AtomicBool::new(false));
            let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "Stall test HomePod".into());
            let run = RealtimeRun { samples: Default::default(),
                group,
                codec: RealtimeCodec::Pcm,
                samples_rx,
                stop_flag: stop.clone(),
                faults,
                name: "Stall test HomePod".into(),
            };
            let sender = std::thread::spawn(move || {
                let mut handed = 0;
                run_realtime_with(run, move |socket, packet, to| {
                    if handed == STALLED {
                        std::thread::sleep(stall);
                    }
                    handed += 1;
                    socket.send_to(packet, to)
                })
            });
            let feeder = std::thread::spawn(move || feed_marked(samples, 441 * 80));
            let late = (stall.as_nanos() / packet_duration().as_nanos()) as u16;
            let mut heard = Vec::new();
            while heard.len() < STALLED + late as usize + 20 {
                let packet = recv(&a_data);
                let pcm = open_audio(&key, &packet);
                let samples: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])).collect();
                heard.push((u16::from_be_bytes([packet[2], packet[3]]), marked_start(&samples)));
            }
            stop.store(true, Ordering::Release);
            sender.join().unwrap();
            drop(feeder.join());
            assert_late_slots_carried_their_audio(&heard, 10 + STALLED as u16, late);
        }
    }

    /// A sync names the next packet at that packet's slot on our clock, also
    /// when it goes out after the slot (here 5 ms after).
    #[test]
    fn a_sync_names_the_slot_of_the_packet_it_precedes() {
        let (a, _a_data, a_ctrl) = member("solo", 10);
        let clock = PtpMasterClock::new();
        let mut g = RealtimeGroup::new(vec![a], 7_000, clock.clone(), 0x77);
        let slot = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        g.send_sync(slot, Instant::now());
        let s = recv(&a_ctrl);
        assert_eq!(u64::from_be_bytes(s[8..16].try_into().unwrap()), clock.ns_at(slot));
        assert_eq!(u64::from_be_bytes(s[20..28].try_into().unwrap()), 0x77);
    }

    /// The running profile's syncs all lie on its schedule, the one line
    /// that maps timestamps to slots: each names the slot of the packet it
    /// precedes, however late the sender woke for it.
    #[test]
    fn the_running_profile_s_syncs_lie_on_its_schedule() {
        let (a, a_data, a_ctrl) = member("solo", 10);
        let clock = PtpMasterClock::new();
        let group = RealtimeGroup::new(vec![a], 0x1000, clock, 0x77);
        let (samples, samples_rx) = crossbeam_channel::unbounded::<PcmFrame>();
        let stop = Arc::new(AtomicBool::new(false));
        let faults = FaultSlot::new(Arc::new(AtomicBool::new(false)), "Schedule test HomePod".into());
        let sender = spawn(RealtimeRun { samples: Default::default(),
            group,
            codec: RealtimeCodec::Pcm,
            samples_rx,
            stop_flag: stop.clone(),
            faults,
            name: "Schedule test HomePod".into(),
        })
        .unwrap();
        let syncs: Vec<Vec<u8>> = (0..4).map(|_| recv(&a_ctrl)).collect();
        stop.store(true, Ordering::Release);
        sender.join().unwrap();
        drop((samples, a_data));

        let next_at = match HOMEPOD_SYNC_ORDER {
            crate::airplay::timing::SyncOrder::NextFirst => 4,
            crate::airplay::timing::SyncOrder::PlayingFirst => 16,
        };
        let rtp = |s: &[u8]| u32::from_be_bytes(s[next_at..next_at + 4].try_into().unwrap());
        let ns = |s: &[u8]| u64::from_be_bytes(s[8..16].try_into().unwrap());
        assert_eq!(rtp(&syncs[0]), 0x1000);
        for s in &syncs[1..] {
            let packets = rtp(s).wrapping_sub(0x1000) / FRAMES_PER_PACKET as u32;
            assert!(packets > 0);
            assert_eq!(
                ns(s) - ns(&syncs[0]),
                packet_duration().as_nanos() as u64 * packets as u64,
                "the sync naming packet {packets} is off the schedule"
            );
        }
    }

    #[test]
    fn pcm_payload_is_big_endian_1408_bytes() {
        let samples: Vec<i16> = (0..704).map(|i| i as i16 - 300).collect();
        let p = pcm_be_payload(&samples);
        assert_eq!(p.len(), 1408);
        assert_eq!(&p[..2], &(-300i16).to_be_bytes());
        // On the wire: 12 header + 1408 + 16 tag + 8 nonce.
        let mut s = AudioSealer::new(&[1; 32], 0);
        assert_eq!(12 + s.seal(&rtp_header(0, 0, 0, true), &p).len(), 1444);
    }

    /// Two members: identical timestamps, independent seq/SSRC/ciphertext;
    /// a stall skips both by the same count, nonce counters included (the
    /// suffix keeps tracking the sequence number); sync precedes audio and
    /// maps the unshifted next timestamp.
    #[test]
    fn two_members_share_timeline_and_skip_together() {
        let (a, a_data, a_ctrl) = member("left", 65_534);
        let (b, b_data, b_ctrl) = member("right-member", 100);
        let mut g = RealtimeGroup::new(vec![a, b], 0xFFFF_FE00, PtpMasterClock::new(), 0x1234);
        let now = Instant::now();
        g.send_sync(now, now);
        let payload = vec![0x11u8; 1408];
        g.send_slot(&payload, now).unwrap();
        let skip = slots_to_skip(Duration::from_millis(200), packet_duration(), g.skip_after());
        assert!(skip > 0);
        g.skip(skip);
        g.send_sync(now, now);
        g.send_slot(&payload, now).unwrap();

        for (ctrl, data, seq0) in [(&a_ctrl, &a_data, 65_534u16), (&b_ctrl, &b_data, 100)] {
            let s1 = recv(ctrl);
            assert_eq!((s1[0], s1[1]), (0x90, 0xD7));
            assert_eq!(u32::from_be_bytes(s1[4..8].try_into().unwrap()), 0xFFFF_FE00);
            let p1 = recv(data);
            assert_eq!(p1[1], 0xE0);
            assert_eq!(u16::from_be_bytes([p1[2], p1[3]]), seq0);
            assert_eq!(u32::from_be_bytes(p1[4..8].try_into().unwrap()), 0xFFFF_FE00);
            assert_eq!(&p1[p1.len() - 8..], &(seq0 as u64).to_le_bytes());
            let s2 = recv(ctrl);
            assert_eq!(s2[0], 0x80);
            let ts2 = 0xFFFF_FE00u32.wrapping_add((1 + skip as u32) * 352);
            assert_eq!(u32::from_be_bytes(s2[4..8].try_into().unwrap()), ts2);
            let p2 = recv(data);
            assert_eq!(p2[1], 0x60);
            assert_eq!(u16::from_be_bytes([p2[2], p2[3]]), seq0.wrapping_add(1 + skip as u16));
            assert_eq!(u32::from_be_bytes(p2[4..8].try_into().unwrap()), ts2);
            assert_eq!(&p2[p2.len() - 8..], &(seq0 as u64 + 1 + skip).to_le_bytes());
        }
        assert_ne!(g.members[0].ssrc, g.members[1].ssrc);
    }

    /// A resend request on a member's control socket is answered with the
    /// original bytes after that slot's new audio, without moving the live
    /// sequence number.
    #[test]
    fn resend_is_served_after_new_audio_with_original_bytes() {
        let (a, a_data, a_ctrl) = member("solo", 10);
        let mut g = RealtimeGroup::new(vec![a], 1000, PtpMasterClock::new(), 1);
        let now = Instant::now();
        g.send_slot(&[1u8; 8], now).unwrap();
        let original = recv(&a_data);
        // Receiver asks for seq 10 from its control socket.
        let mut req = [0x80, 0xD5, 0, 1, 0, 0, 0, 1];
        req[4..6].copy_from_slice(&10u16.to_be_bytes());
        a_ctrl
            .send_to(&req, g.members[0].control_socket.local_addr().unwrap())
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        g.send_slot(&[2u8; 8], now).unwrap();
        let live = recv(&a_data);
        assert_eq!(u16::from_be_bytes([live[2], live[3]]), 11);
        let resent = recv(&a_ctrl);
        assert_eq!(&resent[..2], &[0x80, 0xD6]);
        assert_eq!(&resent[4..], &original[..]);
        assert_eq!(g.members[0].seq, 12);
    }
}
