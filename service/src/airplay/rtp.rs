//! RTP audio packetizer + sender thread.
//!
//! Per the RAOP convention every audio packet carries exactly 352
//! stereo sample frames (the `frame_length` advertised in the ANNOUNCE
//! SDP). The driver source delivers 10 ms packets (= 441 frames at 44.1
//! kHz), so we re-frame: accumulate samples in a ring, slice into 352-
//! frame chunks, build an ALAC frame, encrypt, and send.
//!
//! Audio scheduling is paced to wall-clock: each packet is 352 / 44100
//! ≈ 7.98 ms of audio, so we sleep until the cumulative deadline before
//! sending. **If the upstream source stalls, we synthesize silence** so
//! the rtptime stays glued to wall-clock: the 1 Hz sync packets anchor
//! rtptime→NTP on the receiver, and audio arriving with an rtptime that
//! lags the advancing anchor is classified "late" and silently discarded
//! (field-proven on Sonos in AP2 buffered mode; same rule here). The
//! driver only starts delivering frames at the first KSSTATE_RUN, so a
//! session opened before any app plays audio WILL stall without this.
//!
//! Audio is encoded as **real compressed ALAC** (Apple's encoder, the
//! `alac-encoder` port) — what iTunes, OwnTone, AirConnect and
//! node_airtunes2 all send. The uncompressed-ALAC escape we used to
//! ship is only proven on shairport-class receivers; the one field
//! sender that uses it (PipeWire) reproduces the connected-but-silent
//! symptom on Sonos. `uncompressed_alac` in the config flips back for
//! A/B debugging.
//!
//! ## RTP packet layout
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |V=2|P|X| CC=0  |M|     PT=96     |       sequence number         |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                           timestamp                           |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                             SSRC                              |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                  encrypted ALAC frame ...
//! ```
//!
//! Marker bit (M) is set on the very first audio packet of a session;
//! 0 thereafter. We deliberately do NOT set it on the per-resync first
//! packet — RAOP receivers treat M=1 as a "this is the start of a
//! brand-new stream" flush, which would re-introduce the prebuffer
//! latency.

use alac_encoder::{AlacEncoder, FormatDescription};
use anyhow::{Context, Result};
use byteorder::{BigEndian, ByteOrder};
use crossbeam_channel::{Receiver, TryRecvError};
use log::{debug, info, warn};
use rand::Rng;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::airplay::alac::build_uncompressed_alac_frame;
use crate::airplay::ap2_health::SendHealth;
use crate::airplay::crypto::Cipher;
use crate::airplay::pacing;
use crate::airplay::timing::{NextPacket, ResendBuffer};
use crate::http_server::PcmFrame;
use crate::WIRE_SAMPLE_RATE;

/// Sample frames per RTP packet — matches the ANNOUNCE `fmtp` value.
pub const FRAMES_PER_PACKET: usize = 352;

/// Bytes of PCM per packet: 352 frames × 2 channels × 2 bytes.
const PACKET_BYTES: usize = FRAMES_PER_PACKET * 4;

/// One packet of digital silence, used by the silence-fill path.
const SILENCE_PCM: [u8; PACKET_BYTES] = [0u8; PACKET_BYTES];

/// Real compressed ALAC frames from Apple's encoder, one per 352-frame
/// packet, under the stream parameters both protocols use (44.1 kHz,
/// 16-bit, stereo; RAOP announces them as the fmtp
/// `352 0 16 40 10 14 2 255 0 0 44100`). The encoder carries its predictor
/// state from frame to frame, so one belongs to one stream.
pub struct AlacFrames {
    encoder: AlacEncoder,
    input: FormatDescription,
    frame: Vec<u8>,
}

impl AlacFrames {
    pub fn new() -> Self {
        let output = FormatDescription::alac(WIRE_SAMPLE_RATE as f64, FRAMES_PER_PACKET as u32, 2);
        Self {
            encoder: AlacEncoder::new(&output),
            input: FormatDescription::pcm::<i16>(WIRE_SAMPLE_RATE as f64, 2),
            frame: vec![0u8; output.max_packet_size()],
        }
    }

    /// The frame for one packet of `pcm`: little-endian 16-bit stereo, as
    /// [`PcmFrame`] carries it.
    pub fn encode(&mut self, pcm: &[u8]) -> &[u8] {
        let n = self.encoder.encode(&self.input, pcm, &mut self.frame);
        &self.frame[..n]
    }
}

impl Default for AlacFrames {
    fn default() -> Self {
        Self::new()
    }
}

/// RTP payload type. RAOP fixes this at 96 (dynamic, first in range).
const RTP_PT_AUDIO: u8 = 0x60;

/// RTP version 2 in the top two bits of byte 0.
const RTP_V2: u8 = 0x80;

/// Initial RTP sequence number — we pick a random 16-bit value at
/// session start so successive sessions don't collide in any receiver-
/// side sequence-tracking state.
pub fn random_initial_seq() -> u16 {
    rand::thread_rng().gen()
}

/// Initial RTP timestamp — random 32-bit per RFC 3550 recommendation.
pub fn random_initial_rtptime() -> u32 {
    rand::thread_rng().gen()
}

/// Random SSRC for the session.
pub fn random_ssrc() -> u32 {
    rand::thread_rng().gen()
}

/// Configuration passed into the audio sender thread.
pub struct RtpSenderConfig {
    pub samples: Arc<crate::volume_sync::ReceiverAudio>,
    pub traffic: super::loss::MediaTraffic,
    /// Local UDP socket to send audio from. Bound by the session
    /// before the thread starts so its local port can be reported in
    /// SETUP.
    pub audio_socket: UdpSocket,
    /// Receiver IP + port — destination for the audio stream (from
    /// the SETUP response's `server_port=`).
    pub receiver_addr: SocketAddr,
    /// Per-session cipher — either AES-RSA or no-op for receivers
    /// that advertise `et=0`. Shared with the packet builder by Arc
    /// so we don't clone the (potentially large) SessionKey buffer
    /// every packet.
    pub cipher: Arc<Cipher>,
    /// Initial RTP sequence number (echoed in the RECORD `RTP-Info`
    /// header, so must match what the session declared).
    pub initial_seq: u16,
    /// Initial RTP timestamp.
    pub initial_rtptime: u32,
    /// SSRC.
    pub ssrc: u32,
    /// PCM source — a subscription to `StreamHub`. PcmFrame.0 holds
    /// little-endian i16 samples, interleaved L,R,L,R,...
    pub samples_rx: Receiver<PcmFrame>,
    /// Stop signal — when true, the thread drains its pending audio
    /// and exits.
    pub stop_flag: Arc<AtomicBool>,
    /// Friendly receiver name, for log lines.
    pub receiver_name: String,
    /// Shared "current RTP timestamp" (the next packet's): what plays now
    /// is this minus the latency (the track text's `RTP-Info`, the FLUSH
    /// at the end).
    pub current_rtptime: Arc<AtomicU32>,
    /// The next packet's timestamp and slot, shared with the sync sender.
    /// It holds the first packet's slot when the sender starts, which the
    /// sender's schedule starts from, and the sender moves it on after
    /// every packet.
    pub next: Arc<NextPacket>,
    /// The receiver's delay: how long after its slot a packet plays.
    pub latency: Duration,
    /// Recent-packet ring so the resend responder can retransmit packets
    /// the receiver reports missing.
    pub resend: Arc<ResendBuffer>,
    /// Debug escape hatch: ship the uncompressed-ALAC escape instead of
    /// real compressed ALAC (see module docs). Default false.
    pub uncompressed_alac: bool,
    /// Set when the sender detects the session is dead (audio sends
    /// failing for the grace period), which the engine takes as a dropout.
    pub session_dead: Arc<AtomicBool>,
}

/// Spawn the audio sender thread. Returns once the thread is running.
/// The thread terminates when `stop_flag` is set OR when the PCM channel
/// disconnects (which happens when the StreamHub drops the subscription).
pub fn spawn_audio_sender(cfg: RtpSenderConfig) -> Result<std::thread::JoinHandle<()>> {
    let name = format!("stream-to-speaker-airplay-rtp:{}", cfg.receiver_name);
    let handle = std::thread::Builder::new()
        .name(name)
        .spawn(move || run_sender(cfg))
        .context("spawning AirPlay audio sender")?;
    Ok(handle)
}

fn run_sender(cfg: RtpSenderConfig) {
    run_sender_with(cfg, |socket, packet, to| socket.send_to(packet, to))
}

/// [`run_sender`], each packet handed to `send` with the socket and the
/// receiver's address (tests stand in for the network with it).
fn run_sender_with(
    cfg: RtpSenderConfig,
    mut send: impl FnMut(&UdpSocket, &[u8], SocketAddr) -> std::io::Result<usize>,
) {
    #[cfg(windows)]
    let _flow = super::windows_media::MediaFlow::request(&cfg.audio_socket, cfg.receiver_addr);
    #[cfg(windows)]
    let _period = super::windows_media::Period::request();
    let _class = pacing::sender_thread_class("AirPlay RTP sender");
    info!(
        "AirPlay RTP sender starting → {} (initial seq={}, rtptime={}, codec={})",
        cfg.receiver_addr,
        cfg.initial_seq,
        cfg.initial_rtptime,
        if cfg.uncompressed_alac { "alac-escape" } else { "alac" },
    );

    let mut seq = cfg.initial_seq;
    let mut rtptime = cfg.initial_rtptime;
    let mut packet_count: u64 = 0;
    let mut silence_packets: u64 = 0;
    // PCM staging ring, raw LE bytes — the same layout PcmFrame delivers
    // and the ALAC encoder consumes, so the default path never converts.
    let mut sample_ring: Vec<u8> = Vec::with_capacity(PACKET_BYTES * 8);
    let mut pkt_pcm = [0u8; PACKET_BYTES];
    let mut disconnected = false;

    // Real compressed ALAC (Apple's encoder). Stateful per session —
    // retained predictor coefficients across frames improve the ratio.
    let mut alac = AlacFrames::new();
    // A failed send is media loss until sends have failed for the grace
    // period (see ap2_health::SEND_GRACE_ON_EVERY_SENDER).
    let mut health = SendHealth::for_any_sender(Instant::now());

    // Drop any frames that queued up while the RTSP handshake ran —
    // they're seconds stale, and pacing means a backlog never drains,
    // so it would otherwise become permanent added latency.
    let mut stale = 0usize;
    loop {
        match cfg.samples_rx.try_recv() {
            Ok(_) => stale += 1,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                info!("AirPlay RTP sender: PCM source disconnected, exiting");
                return;
            }
        }
    }
    if stale > 0 {
        debug!("AirPlay RTP sender: dropped {} stale pre-handshake frames", stale);
    }

    // The schedule: packet n is due n packets after the first packet's
    // slot, which the session gave the sync sender before this thread
    // started, so the first sync and the audio are on one timeline.
    let packet_duration = pacing::packet_duration();
    let (_, first_slot) = cfg.next.get();
    let slot = |n: u64| first_slot + packet_duration.saturating_mul(n as u32);
    // Past this, a packet couldn't play any more: re-glue instead of
    // sending it (see pacing::LATENESS_FOLLOWS_THE_DELAY).
    let reglue_after = pacing::reglue_after(cfg.latency);

    loop {
        if cfg.stop_flag.load(Ordering::Acquire) {
            debug!("AirPlay RTP sender: stop flag set, exiting");
            break;
        }

        // One packet per iteration, sent at its absolute wall-clock
        // deadline (computed from packet_count so jitter never drifts).
        let deadline = slot(packet_count);

        // Re-glue after a long stall (system suspend, debugger pause):
        // skip the missed slots on the RTP timeline instead of replaying
        // them, and drop the stale backlog from before the stall.
        let behind = Instant::now().saturating_duration_since(deadline);
        if behind > reglue_after {
            let missed = (behind.as_nanos() / packet_duration.as_nanos().max(1)) as u64 + 1;
            packet_count += missed;
            rtptime = rtptime.wrapping_add((missed as u32).wrapping_mul(FRAMES_PER_PACKET as u32));
            cfg.current_rtptime.store(rtptime, Ordering::Release);
            cfg.next.set(rtptime, slot(packet_count));
            sample_ring.clear();
            while let Ok(_stale) = cfg.samples_rx.try_recv() {}
            warn!(
                "AirPlay RTP sender: stalled {:.1} s; skipped {} packet slots to stay \
                 glued to wall-clock",
                behind.as_secs_f32(),
                missed
            );
            continue;
        }

        // Fill the ring until we have a full packet or the deadline hits.
        // The opportunistic drain runs even when we're already past the
        // deadline, so queued real audio is preferred over silence-fill
        // when we're running marginally behind.
        loop {
            loop {
                match cfg.samples_rx.try_recv() {
                    Ok(frame) => append_frame_bytes(&mut sample_ring, &frame),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected || sample_ring.len() >= PACKET_BYTES * if packet_count == 0 { pacing::START_CUSHION_PACKETS as usize } else { 1 } {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match cfg.samples_rx.recv_timeout(pacing::audio_wait(deadline - now)) {
                Ok(frame) => append_frame_bytes(&mut sample_ring, &frame),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if cfg.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                }
            }
        }
        if cfg.stop_flag.load(Ordering::Acquire) {
            break;
        }
        if disconnected && sample_ring.len() < PACKET_BYTES {
            info!("AirPlay RTP sender: PCM source disconnected, exiting");
            break;
        }

        // Cap accumulated backlog: each transient underrun shifts queued
        // real audio one packet later, so past a few packets the oldest is
        // dropped and session latency stays bounded (~32 ms) instead of
        // growing for hours. While the sender is late, the audio queued
        // for the late slots stays for them (pacing::cap_backlog).
        let late = Instant::now().saturating_duration_since(deadline);
        let dropped = pacing::cap_backlog(&mut sample_ring, PACKET_BYTES, late);
        if dropped > 0 {
            debug!("AirPlay RTP sender: dropped {} bytes of backlog to cap latency", dropped);
        }

        // Real audio if a full packet is ready; otherwise silence-fill
        // so rtptime stays glued to wall-clock (any partial audio stays
        // queued for the next packet — chronological order preserved).
        let pcm: &[u8] = if sample_ring.len() >= PACKET_BYTES {
            pkt_pcm.copy_from_slice(&sample_ring[..PACKET_BYTES]);
            sample_ring.drain(..PACKET_BYTES);
            cfg.samples.apply_le(&mut pkt_pcm);
            &pkt_pcm
        } else {
            silence_packets += 1;
            &SILENCE_PCM
        };

        let escape_frame;
        let alac_frame: &[u8] = if cfg.uncompressed_alac {
            let samples: Vec<i16> = pcm
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            escape_frame = build_uncompressed_alac_frame(&samples);
            &escape_frame
        } else {
            alac.encode(pcm)
        };

        let pkt_bytes = build_rtp_packet(
            seq,
            rtptime,
            cfg.ssrc,
            packet_count == 0,
            alac_frame,
            &cfg.cipher,
        );

        pacing::sleep_until(deadline);

        let sent = cfg.traffic.send(crate::silence::pcm_has_sound(pcm), || send(&cfg.audio_socket, &pkt_bytes, cfg.receiver_addr));
        // Keep a copy so we can retransmit on a resend request, whether or
        // not it went out: the receiver may ask for it once the path is back.
        cfg.resend.record(seq, &pkt_bytes);
        if let Err(fault) = health.after_send(&sent, Instant::now(), format_args!("AirPlay {}", cfg.receiver_name)) {
            warn!("AirPlay RTP sender to {}: {}", cfg.receiver_name, fault.message);
            // The receiver is gone — flag the session dead: the engine
            // takes it as a dropout.
            cfg.session_dead.store(true, Ordering::Release);
            return;
        }

        seq = seq.wrapping_add(1);
        rtptime = rtptime.wrapping_add(FRAMES_PER_PACKET as u32);
        cfg.current_rtptime.store(rtptime, Ordering::Release);
        packet_count += 1;
        cfg.next.set(rtptime, slot(packet_count));
    }

    info!(
        "AirPlay RTP sender stopped after {} packets ({} s of audio, {} silence-filled)",
        packet_count,
        packet_count * (FRAMES_PER_PACKET as u64) / (WIRE_SAMPLE_RATE as u64),
        silence_packets,
    );
}

/// Append a PcmFrame's raw little-endian PCM bytes to the staging ring,
/// truncated to whole stereo frames so the ring never misaligns.
fn append_frame_bytes(ring: &mut Vec<u8>, frame: &PcmFrame) {
    let bytes = &**frame.0;
    ring.extend_from_slice(&bytes[..bytes.len() & !3]);
}

/// Build a complete RTP packet: 12-byte header + (optionally encrypted) payload.
fn build_rtp_packet(
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    is_first_packet: bool,
    alac_frame: &[u8],
    cipher: &Cipher,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 12 + alac_frame.len()];

    pkt[0] = RTP_V2;
    let marker = if is_first_packet { 0x80 } else { 0x00 };
    pkt[1] = marker | RTP_PT_AUDIO;
    BigEndian::write_u16(&mut pkt[2..4], seq);
    BigEndian::write_u32(&mut pkt[4..8], timestamp);
    BigEndian::write_u32(&mut pkt[8..12], ssrc);

    pkt[12..].copy_from_slice(alac_frame);
    cipher.encrypt_payload_in_place(&mut pkt[12..]);
    pkt
}

/// Bind a single UDP socket to the same local IP we'll advertise in
/// SDP. Lets the OS pick the port. Used for the audio, control, and
/// timing sockets — each session needs three.
pub fn bind_udp(local_ip: IpAddr) -> Result<UdpSocket> {
    let sock = UdpSocket::bind(SocketAddr::new(local_ip, 0))
        .with_context(|| format!("bind UDP on {}", local_ip))?;
    sock.set_nonblocking(false)?;
    Ok(sock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_header_layout() {
        let cipher = Cipher::None;
        // Empty ALAC frame so we can inspect the header byte-by-byte.
        let pkt = build_rtp_packet(0x1234, 0xABCD_0123, 0xDEAD_BEEF, true, &[], &cipher);
        assert_eq!(pkt.len(), 12);
        assert_eq!(pkt[0], 0x80); // V=2 P=0 X=0 CC=0
        assert_eq!(pkt[1], 0x80 | 0x60); // marker + PT=96
        assert_eq!(&pkt[2..4], &[0x12, 0x34]);
        assert_eq!(&pkt[4..8], &[0xAB, 0xCD, 0x01, 0x23]);
        assert_eq!(&pkt[8..12], &[0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn rtp_subsequent_packets_have_no_marker() {
        let cipher = Cipher::None;
        let pkt = build_rtp_packet(0, 0, 0, false, &[], &cipher);
        assert_eq!(pkt[1], 0x60); // PT=96, no marker
    }

    #[test]
    fn rtp_unencrypted_payload_is_passed_through() {
        let cipher = Cipher::None;
        let payload = [0xAA, 0xBB, 0xCC, 0xDD];
        let pkt = build_rtp_packet(0, 0, 0, false, &payload, &cipher);
        assert_eq!(&pkt[12..], &payload);
    }

    /// Generate a deterministic full-scale-ish stereo test signal.
    fn test_signal(frames: usize) -> Vec<i16> {
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / WIRE_SAMPLE_RATE as f32;
            let l = ((t * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
            let r = ((t * 554.37 * std::f32::consts::TAU).sin() * 9000.0) as i16;
            samples.push(l);
            samples.push(r);
        }
        samples
    }

    /// The load-bearing codec test: frames from Apple's encoder must
    /// decode losslessly under the exact fmtp parameters our ANNOUNCE
    /// advertises (`352 0 16 40 10 14 2 255 0 0 44100`). Uses the
    /// independent `alac` decoder crate as the reference receiver.
    #[test]
    fn compressed_alac_round_trips_under_announced_fmtp() {
        let output_format =
            FormatDescription::alac(WIRE_SAMPLE_RATE as f64, FRAMES_PER_PACKET as u32, 2);
        let input_format = FormatDescription::pcm::<i16>(WIRE_SAMPLE_RATE as f64, 2);
        let mut encoder = AlacEncoder::new(&output_format);
        let mut alac_buf = vec![0u8; output_format.max_packet_size()];

        let stream_info =
            alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100")
                .expect("our fmtp line parses as ALAC stream info");
        let mut decoder = alac::Decoder::new(stream_info);

        // Multiple packets so the encoder's retained predictor state is
        // exercised across frames, exactly as in a live session.
        let signal = test_signal(FRAMES_PER_PACKET * 5);
        for chunk in signal.chunks_exact(FRAMES_PER_PACKET * 2) {
            let mut pcm_bytes = Vec::with_capacity(chunk.len() * 2);
            for s in chunk {
                pcm_bytes.extend_from_slice(&s.to_le_bytes());
            }
            let n = encoder.encode(&input_format, &pcm_bytes, &mut alac_buf);
            assert!(n > 0, "encoder produced an empty frame");

            let mut out = vec![0i16; FRAMES_PER_PACKET * 2];
            let decoded = decoder
                .decode_packet(&alac_buf[..n], &mut out)
                .expect("reference decoder accepts our frame");
            assert_eq!(decoded, chunk, "ALAC round-trip must be lossless");
        }
    }

    /// Silence must also encode into small valid frames (the silence-fill
    /// path sends these whenever the upstream source stalls).
    #[test]
    fn compressed_alac_silence_frame_is_small_and_valid() {
        let output_format =
            FormatDescription::alac(WIRE_SAMPLE_RATE as f64, FRAMES_PER_PACKET as u32, 2);
        let input_format = FormatDescription::pcm::<i16>(WIRE_SAMPLE_RATE as f64, 2);
        let mut encoder = AlacEncoder::new(&output_format);
        let mut alac_buf = vec![0u8; output_format.max_packet_size()];

        let pcm_bytes = vec![0u8; FRAMES_PER_PACKET * 2 * 2];
        let n = encoder.encode(&input_format, &pcm_bytes, &mut alac_buf);
        assert!(n > 0);
        assert!(
            n < 100,
            "352 frames of digital silence should compress to a few dozen bytes, got {}",
            n
        );

        let stream_info =
            alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100")
                .unwrap();
        let mut decoder = alac::Decoder::new(stream_info);
        let mut out = vec![0i16; FRAMES_PER_PACKET * 2];
        let decoded = decoder.decode_packet(&alac_buf[..n], &mut out).unwrap();
        assert!(decoded.iter().all(|&s| s == 0));
        assert_eq!(decoded.len(), FRAMES_PER_PACKET * 2);
    }

    /// What happens to one packet the sender hands over.
    #[derive(Clone, Copy)]
    enum Fate {
        Sent,
        Failed,
        /// Sent after the sender has been held up this long.
        SentAfter(Duration),
    }

    /// A sender as the session starts one, sending unencrypted compressed
    /// ALAC to a stand-in receiver socket, the `n`th packet it hands over
    /// meeting `fate(n)`. It sends silence until audio is fed into
    /// `samples`.
    struct SenderRig {
        stop: Arc<AtomicBool>,
        dead: Arc<AtomicBool>,
        resend: Arc<ResendBuffer>,
        /// (sequence number, timestamp) of each packet handed over.
        handed: Arc<std::sync::Mutex<Vec<(u16, u32)>>>,
        receiver: UdpSocket,
        sender: Option<std::thread::JoinHandle<()>>,
        samples: crossbeam_channel::Sender<PcmFrame>,
    }

    impl SenderRig {
        fn start(latency: Duration, fate: impl Fn(usize) -> Fate + Send + 'static) -> Self {
            let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (samples, samples_rx) = crossbeam_channel::unbounded();
            let stop = Arc::new(AtomicBool::new(false));
            let dead = Arc::new(AtomicBool::new(false));
            let resend = ResendBuffer::new(512);
            let handed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let cfg = RtpSenderConfig {
                samples: Default::default(),
                traffic: Default::default(),
                audio_socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
                receiver_addr: receiver.local_addr().unwrap(),
                cipher: Arc::new(Cipher::None),
                initial_seq: 100,
                initial_rtptime: 1_000,
                ssrc: 7,
                samples_rx,
                stop_flag: stop.clone(),
                receiver_name: "Sender test speaker".into(),
                current_rtptime: Arc::new(AtomicU32::new(1_000)),
                next: NextPacket::new(1_000, Instant::now() + pacing::packet_duration()),
                latency,
                resend: resend.clone(),
                uncompressed_alac: false,
                session_dead: dead.clone(),
            };
            let log = handed.clone();
            let sender = std::thread::spawn(move || {
                run_sender_with(cfg, move |socket, packet, to| {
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

    /// A run of failed sends (a Wi-Fi roam) is media loss, not the end of
    /// the session: the sender goes on through it, the receiver gets the
    /// packets after it with the sequence numbers running on, and the lost
    /// ones are kept for when it asks for them again.
    #[test]
    fn a_failed_send_is_loss_not_the_end_of_the_session() {
        let mut rig = SenderRig::start(Duration::from_millis(300), |n| if (5..25).contains(&n) { Fate::Failed } else { Fate::Sent });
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

    /// Held up longer than the receiver's delay, the sender re-glues: the
    /// packet after the stall carries its own slot's timestamp, as nothing
    /// that late could play. Held up for less, it sends the late packets on
    /// the timeline they had: the timestamps run on. (What those late
    /// packets carry: the next test.)
    #[test]
    fn a_stall_longer_than_the_delay_re_glues_and_a_shorter_one_does_not() {
        let ms = Duration::from_millis;
        let packet = pacing::packet_duration();
        for (delay, stall, reglues) in [(ms(300), ms(450), true), (ms(2000), ms(1300), false)] {
            let mut rig = SenderRig::start(delay, move |n| if n == 10 { Fate::SentAfter(stall) } else { Fate::Sent });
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

    /// Held up for less than the receiver's delay, the sender sends the
    /// late slots with the audio that queued for them meanwhile, and the
    /// receiver hears all of it: every frame in order, and the slots after
    /// the stall carry audio, not silence. At Less delay (300 ms) and at
    /// Steadier (2 s).
    #[test]
    fn a_stall_shorter_than_the_delay_keeps_its_audio() {
        use crate::airplay::test_audio::{assert_late_slots_carried_their_audio, feed_marked, marked_start};
        const STALLED: usize = 30;
        let ms = Duration::from_millis;
        for (delay, stall) in [(ms(300), ms(150)), (ms(2000), ms(200))] {
            let mut rig = SenderRig::start(delay, move |n| if n == STALLED { Fate::SentAfter(stall) } else { Fate::Sent });
            let feeder = {
                let samples = rig.samples.clone();
                std::thread::spawn(move || feed_marked(samples, 441 * 80))
            };
            let mut alac = alac::Decoder::new(
                alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap(),
            );
            let late = (stall.as_nanos() / pacing::packet_duration().as_nanos()) as u16;
            let mut heard = Vec::new();
            let mut buf = [0u8; 2048];
            while heard.len() < STALLED + late as usize + 20 {
                let n = rig.receiver.recv(&mut buf).expect("the stream");
                let mut out = vec![0i16; FRAMES_PER_PACKET * 2];
                let samples = alac.decode_packet(&buf[12..n], &mut out).expect("the receiver decodes the ALAC frame");
                heard.push((BigEndian::read_u16(&buf[2..4]), marked_start(samples)));
            }
            rig.stop();
            drop(feeder.join());
            assert_late_slots_carried_their_audio(&heard, 100 + STALLED as u16, late);
        }
    }
}
