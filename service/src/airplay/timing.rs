//! Sync + timing packet handlers.
//!
//! Two concurrent UDP responsibilities:
//!
//! ## Timing channel (required)
//!
//! The receiver periodically sends a 32-byte timing **request** to
//! our `timing_port`. We must echo a 32-byte **response** within a
//! sensible window — failure to respond causes most receivers to
//! drift audibly or drop the session within ~10 seconds.
//!
//! Request layout (32 bytes):
//!
//! ```text
//!  0..1  : 0x80                 # V=2
//!  1..2  : 0xD2                 # M=1, PT=82=0x52 (timing request)
//!  2..4  : sequence (BE u16)
//!  4..8  : zero padding
//!  8..16 : zero / "origin"
//! 16..24 : zero / "received"
//! 24..32 : NTP timestamp of when the receiver sent this  (echo back)
//! ```
//!
//! Response layout (32 bytes):
//!
//! ```text
//!  0..1  : 0x80
//!  1..2  : 0xD3                 # M=1, PT=83=0x53 (timing response)
//!  2..4  : sequence             # the request's, echoed (Sonos always sends 0x0007)
//!  4..8  : zero padding
//!  8..16 : NTP "reference"   ← copy bytes 24..32 of request
//! 16..24 : NTP "received"    ← capture immediately at recv
//! 24..32 : NTP "transmit"    ← capture immediately before send
//! ```
//!
//! ## Sync channel (advisory)
//!
//! We send a sync packet to the receiver's `control_port` roughly
//! once a second to keep its drift estimator anchored. Most receivers
//! cope without this in the short term but eventually re-buffer or
//! glitch without it.
//!
//! Sync packet layout, NTP form (20 bytes; [`build_sync`] makes both forms):
//!
//! ```text
//!  0..1  : 0x80 (or 0x90 on first packet, X bit set)
//!  1..2  : 0xD4                 # M=1, PT=84=0x54
//!  2..4  : 0x0007               # constant
//!  4..8  : RTP timestamp − latency (BE u32) — "plays at the time below"
//!  8..16 : NTP time of the next packet's slot
//! 16..20 : the next packet's RTP timestamp (BE u32)
//! ```
//!
//! The PTP form (0xD7, 28 bytes) carries nanoseconds on a PTP clock in
//! bytes 8..16 and that clock's identity in 20..28. Which timestamp goes in
//! 4..8 and which in 16..20 is set per receiver family ([`SyncOrder`]).

use byteorder::{BigEndian, ByteOrder};
use log::{debug, info, warn};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Convert a latency in milliseconds to sample frames at the wire rate —
/// the unit the sync-packet anchor and `Audio-Latency` speak. 2000 ms →
/// 88200, the iTunes constant.
pub fn latency_ms_to_samples(ms: u32) -> u32 {
    (ms as u64 * crate::WIRE_SAMPLE_RATE as u64 / 1000) as u32
}

/// How long `samples` sample frames last at the wire rate.
pub fn samples_to_duration(samples: u32) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / crate::WIRE_SAMPLE_RATE as u64)
}

/// NTP epoch offset — seconds between 1900-01-01 and 1970-01-01.
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;

/// The clock NTP timestamps are read from: one wall-clock reading
/// paired with one monotonic reading, taken once; every stamp is that
/// wall-clock time plus the monotonic time since. The audio is paced on
/// the same monotonic clock (`rtp.rs`), so the timeline a receiver is
/// given stays one clock: a step of the Windows clock (a resync after
/// resume, "Sync now", a manual change) or a slew never shifts it. OwnTone
/// does the same with `CLOCK_MONOTONIC`.
#[derive(Clone, Copy, Debug)]
pub struct NtpClock {
    /// The wall-clock reading, since the Unix epoch.
    base_wall: Duration,
    base_mono: Instant,
}

impl NtpClock {
    pub fn starting(wall: SystemTime, mono: Instant) -> Self {
        Self { base_wall: wall.duration_since(UNIX_EPOCH).unwrap_or_default(), base_mono: mono }
    }

    /// The NTP timestamp of `mono` (seconds since 1900-01-01 in the high
    /// 32 bits, fractional seconds in the low 32 bits).
    pub fn stamp(&self, mono: Instant) -> u64 {
        let t = self.base_wall + mono.saturating_duration_since(self.base_mono);
        let secs = t.as_secs().wrapping_add(NTP_EPOCH_OFFSET);
        let frac = ((t.subsec_nanos() as u64) << 32) / 1_000_000_000;
        (secs << 32) | frac
    }
}

/// The process's [`NtpClock`], started the first time it is read.
fn clock() -> &'static NtpClock {
    static CLOCK: std::sync::OnceLock<NtpClock> = std::sync::OnceLock::new();
    CLOCK.get_or_init(|| NtpClock::starting(SystemTime::now(), Instant::now()))
}

/// Now, as an NTP timestamp of the process's [`NtpClock`].
pub fn ntp_now() -> u64 {
    ntp_at(Instant::now())
}

/// `at`, as an NTP timestamp of the process's [`NtpClock`].
pub fn ntp_at(at: Instant) -> u64 {
    clock().stamp(at)
}

/// An NTP timestamp in nanoseconds (since 1900), for tests that compare
/// the times sync packets carry.
#[cfg(test)]
pub(crate) fn ntp_to_ns(ntp: u64) -> u64 {
    (ntp >> 32) * 1_000_000_000 + (((ntp & 0xFFFF_FFFF) * 1_000_000_000) >> 32)
}

/// Spawn the timing responder. Owns the timing socket. Exits when
/// `stop_flag` is set OR when the socket errors persistently. `asked`
/// counts the receiver's requests: from the first, the receiver has
/// reached this PC; a receiver that goes on asking keeps time with this
/// PC (see `airplay::evidence`).
pub fn spawn_timing_responder(
    timing_socket: UdpSocket,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
    receiver_ip: IpAddr,
    asked: Arc<AtomicU32>,
) -> std::io::Result<thread::JoinHandle<()>> {
    timing_socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    thread::Builder::new()
        .name(format!("stream-to-speaker-airplay-timing:{}", receiver_name))
        .spawn(move || {
            let _class = super::pacing::timing_thread_class("AirPlay control/timing");
            let mut buf = [0u8; 64];
            let mut served: u64 = 0;
            while !stop_flag.load(Ordering::Acquire) {
                match timing_socket.recv_from(&mut buf) {
                    Ok((n, peer)) if n >= 32 && from_receiver(peer.ip(), receiver_ip) => {
                        let received_ntp = ntp_now();
                        let answered = handle_timing_request(
                            &buf[..n],
                            peer,
                            received_ntp,
                            &timing_socket,
                        );
                        if !answered || buf[..2] != [0x80, 0xd2] {
                            continue;
                        }
                        served += 1;
                        asked.store(u32::try_from(served).unwrap_or(u32::MAX), Ordering::Release);
                        if served == 1 {
                            info!(
                                "AirPlay NTP timing: receiver engaged (first timing request from {})",
                                peer
                            );
                        }
                    }
                    Ok((n, _)) => {
                        debug!("AirPlay timing: short packet ({} bytes), ignoring", n);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(e) => {
                        warn!("AirPlay timing recv error: {}", e);
                    }
                }
            }
            debug!("AirPlay timing responder: exiting");
        })
}

fn handle_timing_request(req: &[u8], peer: SocketAddr, received_ntp: u64, sock: &UdpSocket) -> bool {
    // Sanity: byte 0 should be 0x80, byte 1 should be 0xD2 (timing
    // request, M=1 PT=82). We accept anything as long as it's 32+ bytes
    // — some receivers send slightly off values.
    let mut resp = [0u8; 32];
    resp[0] = 0x80;
    resp[1] = 0xD3;
    // Echo the request's sequence field (libraop copies the whole
    // header). Sonos always sends the constant 0x0007 so this is
    // byte-identical there, but receivers that increment the timing
    // seq need the echo to pair request and reply.
    resp[2..4].copy_from_slice(&req[2..4]);
    // bytes 4..8 stay zero (padding)
    // reference_time: echo the request's bytes 24..32 (the receiver's
    // "transmit" timestamp).
    resp[8..16].copy_from_slice(&req[24..32]);
    // received_time: when we recv'd
    BigEndian::write_u64(&mut resp[16..24], received_ntp);
    // transmit_time: now (just before send)
    let transmit_ntp = ntp_now();
    BigEndian::write_u64(&mut resp[24..32], transmit_ntp);

    if let Err(e) = sock.send_to(&resp, peer) {
        warn!("AirPlay timing: failed to reply to {}: {}", peer, e);
        return false;
    }
    true
}

/// Sleep for `total` in 100 ms slices, returning `false` early the moment
/// `stop_flag` is set (so shutdown latency stays bounded regardless of the
/// caller's cadence). Returns `true` when the full duration elapsed.
pub fn sleep_unless_stopped(stop_flag: &AtomicBool, total: Duration) -> bool {
    let slices = (total.as_millis() / 100).max(1);
    for _ in 0..slices {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !stop_flag.load(Ordering::Acquire)
}

/// Whether a sync packet names the next packet's timestamp at that
/// packet's slot on the sender's schedule, rather than at the time the sync
/// is built. Every sync then lies on the one line that maps timestamps to
/// slots, so the anchor a receiver takes from it no longer moves by the
/// 0–8 ms between a sync and the next packet's slot (or by however late the
/// sender is). Going back (false): the time the sync is built, as before.
pub const SYNC_AT_SCHEDULED_TIME: bool = true;

/// The next packet a realtime sender will send: its RTP timestamp and the
/// slot it is due at on the sender's schedule. The session sets it to the
/// first packet before it starts the sync sender and the audio sender; the
/// audio sender moves it on after every packet and after a re-glue; the
/// sync sender names it in each sync packet.
pub struct NextPacket {
    next: Mutex<(u32, Instant)>,
}

impl NextPacket {
    pub fn new(rtptime: u32, slot: Instant) -> Arc<Self> {
        Arc::new(Self { next: Mutex::new((rtptime, slot)) })
    }

    pub fn set(&self, rtptime: u32, slot: Instant) {
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = (rtptime, slot);
    }

    /// `(timestamp, slot)` of the next packet.
    pub fn get(&self) -> (u32, Instant) {
        *self.next.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What a sync packet built now names: the next packet's timestamp, at
    /// its slot (see [`SYNC_AT_SCHEDULED_TIME`]).
    fn for_sync(&self) -> (u32, Instant) {
        let (rtptime, slot) = self.get();
        (rtptime, if SYNC_AT_SCHEDULED_TIME { slot } else { Instant::now() })
    }
}

/// Spawn the sync packet sender. Sends one 20-byte sync packet per
/// second to the receiver's `control_port` until `stop_flag` is set.
///
/// `latency_samples` is the anchor depth: the larger of the receiver's
/// `Audio-Latency` (if it sends one) and the configured
/// `airplay_latency_ms` (default 2000 ms = 88200 samples) — it gives the
/// "now should be playing" timestamp, current − latency. `order` is the
/// receiver family's field order ([`AIRPLAY1_SYNC_ORDER`],
/// [`AIRPLAY2_SYNC_ORDER`]).
///
/// The initial (`0x90` extension-bit) sync is sent **synchronously,
/// before this function returns** — every field-proven sender strictly
/// orders the first sync before the first audio packet (iTunes: 254 µs
/// before; libraop sends it under the same lock as the first chunk), so
/// callers get anchor-before-audio by construction as long as they call
/// this before spawning their audio sender.
pub fn spawn_sync_sender(
    control_socket: UdpSocket,
    receiver_addr: SocketAddr,
    next: Arc<NextPacket>,
    latency_samples: u32,
    order: SyncOrder,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
) -> std::io::Result<thread::JoinHandle<()>> {
    // NTP path: classic 20-byte 0xD4 sync, time field = our NTP clock.
    spawn_sync_sender_inner(control_socket, receiver_addr, stop_flag, receiver_name, "NTP", move |first| {
        let (rtptime, at) = next.for_sync();
        build_sync(first, rtptime, latency_samples, SyncClock::Ntp(ntp_at(at)), order)
    })
}

/// PTP path: the sync packet is OwnTone's **28-byte 0xD7** form
/// (`sync_packet_ptp_make`) carrying a raw nanosecond clock value plus the
/// 8-byte identity of the clock it's expressed on. Field-tested nuance:
/// some receivers (current Sonos fw) only respect times on **their own**
/// timeline — so once the PTP layer has locked onto the receiver's
/// Sync/Follow_Up stream, the sync packet uses the receiver's clock
/// (id + time); until then it falls back to our grandmaster clock.
#[allow(clippy::too_many_arguments)]
pub fn spawn_sync_sender_ptp(
    control_socket: UdpSocket,
    receiver_addr: SocketAddr,
    next: Arc<NextPacket>,
    latency_samples: u32,
    timeline: crate::airplay::ap2_ptp::PtpTimeline,
    order: SyncOrder,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
) -> std::io::Result<thread::JoinHandle<()>> {
    spawn_sync_sender_inner(control_socket, receiver_addr, stop_flag, receiver_name, "PTP", move |first| {
        let (rtptime, at) = next.for_sync();
        let (clock_id, ns) = match timeline.receiver_ns_at(at) {
            Some((id, ns)) => (id, ns),
            None => (timeline.clock_id, timeline.our_ns_at(at)),
        };
        build_sync(first, rtptime, latency_samples, SyncClock::Ptp { ns, clock_id }, order)
    })
}

fn spawn_sync_sender_inner<F>(
    control_socket: UdpSocket,
    receiver_addr: SocketAddr,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
    kind: &'static str,
    build_packet: F,
) -> std::io::Result<thread::JoinHandle<()>>
where
    F: Fn(bool) -> Vec<u8> + Send + 'static,
{
    // Anchor first: the initial (extension-bit) sync goes out on the
    // caller's thread, before this function returns — so "first sync
    // precedes first audio" holds by construction when the caller spawns
    // its audio sender afterwards, with no flag to keep consistent.
    let first_pkt = build_packet(true);
    match control_socket.send_to(&first_pkt, receiver_addr) {
        Ok(_) => info!(
            "AirPlay {} sync: anchor sync sent to {} ({} bytes); continuing at 1 Hz",
            kind,
            receiver_addr,
            first_pkt.len()
        ),
        Err(e) => warn!(
            "AirPlay {} sync: initial anchor send to {} failed: {}",
            kind, receiver_addr, e
        ),
    }

    thread::Builder::new()
        .name(format!("stream-to-speaker-airplay-sync:{}", receiver_name))
        .spawn(move || {
            let _class = super::pacing::timing_thread_class("AirPlay control/timing");
            let mut count: u64 = 1;
            loop {
                // ~1 s cadence, stop-aware.
                if !sleep_unless_stopped(&stop_flag, Duration::from_secs(1)) {
                    break;
                }
                let pkt = build_packet(false);
                if let Err(e) = control_socket.send_to(&pkt, receiver_addr) {
                    warn!("AirPlay {} sync send to {} failed: {}", kind, receiver_addr, e);
                }
                count += 1;
            }
            debug!("AirPlay {} sync sender exiting after {} packets", kind, count);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The responder answers each timing request and counts them: from the
    /// first the receiver has reached us; one that goes on asking keeps
    /// time with this PC.
    #[test]
    fn the_first_timing_request_says_the_receiver_reached_us() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        let (stop, asked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(0)));
        let responder = spawn_timing_responder(socket, stop.clone(), "test".into(), to.ip(), asked.clone()).unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(asked.load(Ordering::Acquire), 0);
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xD2;
        for n in 1..=3 {
            receiver.send_to(&request, to).unwrap();
            let mut reply = [0u8; 64];
            let (len, _) = receiver.recv_from(&mut reply).expect("the request is answered");
            assert_eq!((len, reply[1]), (32, 0xD3));
            // The responder notes it right after it answers.
            let until = Instant::now() + Duration::from_secs(5);
            while asked.load(Ordering::Acquire) < n && Instant::now() < until {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(asked.load(Ordering::Acquire), n);
        }
        stop.store(true, Ordering::Release);
        responder.join().unwrap();
    }

    #[test]
    fn control_traffic_only_from_the_receiver() {
        let rx: IpAddr = "192.168.1.20".parse().unwrap();
        assert!(from_receiver("192.168.1.20".parse().unwrap(), rx));
        assert!(from_receiver("::ffff:192.168.1.20".parse().unwrap(), rx));
        assert!(!from_receiver("192.168.1.21".parse().unwrap(), rx));
    }

    /// Stamps follow the monotonic clock from one wall-clock reading: a
    /// wall clock stepped by 5 s while 1 s passes moves them by 1 s.
    #[test]
    fn ntp_stamps_follow_monotonic_time_not_the_wall_clock() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(250);
        let i0 = Instant::now();
        let clock = NtpClock::starting(t0, i0);
        let first = clock.stamp(i0);
        // The wall clock is never read again: whatever it says now (5 s
        // ahead, after a resync), the next stamp is 1 s on.
        let second = clock.stamp(i0 + Duration::from_secs(1));
        assert_eq!(second - first, 1 << 32);
        // The format: seconds since 1900 high, fraction low.
        assert_eq!(first >> 32, 1_700_000_000 + NTP_EPOCH_OFFSET);
        assert_eq!(first & 0xFFFF_FFFF, (1u64 << 32) / 4);
        // A monotonic reading before the base doesn't go back.
        assert_eq!(NtpClock::starting(t0, i0 + Duration::from_secs(3)).stamp(i0), first);
    }

    #[test]
    fn ntp_now_moves_with_monotonic_time() {
        let a = ntp_now();
        let i = Instant::now();
        while i.elapsed() < Duration::from_millis(20) {}
        let b = ntp_now();
        assert!(b > a);
    }

    /// Every receiver family's sync packet, byte for byte, as each path has
    /// always sent it: AirPlay 1 and AirPlay 2 over NTP (0xD4), the general
    /// AirPlay 2 stream over PTP (0xD7) and the HomePod realtime profile
    /// (0xD7, the timestamps the other way round). A change to a family's
    /// order is a change on the wire, made on purpose.
    #[test]
    fn every_receiver_family_gets_the_sync_bytes_it_always_got() {
        let ntp = SyncClock::Ntp(0xAABB_CCDD_1122_3344);
        let ptp = |clock_id| SyncClock::Ptp { ns: 0x01_2345_6789, clock_id };
        let raop_and_ap2_ntp: [u8; 20] = [
            0x90, 0xD4, 0x00, 0x07, 0x00, 0x01, 0x5B, 0x8F, 0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44, 0x00,
            0x01, 0x86, 0xA0,
        ];
        assert_eq!(build_sync(true, 100_000, 11025, ntp, AIRPLAY1_SYNC_ORDER), raop_and_ap2_ntp);
        assert_eq!(build_sync(true, 100_000, 11025, ntp, AIRPLAY2_SYNC_ORDER), raop_and_ap2_ntp);
        let ap2_ptp: [u8; 28] = [
            0x90, 0xD7, 0x00, 0x06, 0x00, 0x01, 0x5B, 0x8F, 0x00, 0x00, 0x00, 0x01, 0x23, 0x45, 0x67, 0x89, 0x00,
            0x01, 0x86, 0xA0, 0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xF0, 0x0D,
        ];
        assert_eq!(build_sync(true, 100_000, 11025, ptp(0xDEAD_BEEF_CAFE_F00D), AIRPLAY2_SYNC_ORDER), ap2_ptp);
        let homepod: [u8; 28] = [
            0x90, 0xD7, 0x00, 0x06, 0x00, 0x01, 0x86, 0xA0, 0x00, 0x00, 0x00, 0x01, 0x23, 0x45, 0x67, 0x89, 0x00,
            0x01, 0x64, 0x2C, 0x7E, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xF0, 0x0D,
        ];
        assert_eq!(build_sync(true, 100_000, 8820, ptp(0x7EAD_BEEF_CAFE_F00D), HOMEPOD_SYNC_ORDER), homepod);
        // A later sync has no extension bit; a timestamp below the latency
        // wraps rather than underflowing.
        let later: [u8; 20] = [
            0x80, 0xD4, 0x00, 0x07, 0xFF, 0xFF, 0xFF, 0xFB, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00,
            0x00, 0x00, 0x05,
        ];
        assert_eq!(build_sync(false, 5, 10, SyncClock::Ntp(0x0102_0304_0506_0708), AIRPLAY1_SYNC_ORDER), later);
        let later_homepod: [u8; 28] = [
            0x80, 0xD7, 0x00, 0x06, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0xFF,
            0xFF, 0xFF, 0xFB, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
        ];
        assert_eq!(build_sync(false, 5, 10, SyncClock::Ptp { ns: 7, clock_id: 9 }, HOMEPOD_SYNC_ORDER), later_homepod);
    }

    /// What each order means: which timestamp is the next packet's and
    /// which plays.
    #[test]
    fn the_sync_orders_place_the_two_timestamps() {
        let at = |p: &[u8], i: usize| u32::from_be_bytes(p[i..i + 4].try_into().unwrap());
        let clock = SyncClock::Ptp { ns: 1, clock_id: 2 };
        let p = build_sync(false, 100_000, 8820, clock, SyncOrder::PlayingFirst);
        assert_eq!((at(&p, 4), at(&p, 16)), (100_000 - 8820, 100_000));
        let p = build_sync(false, 100_000, 8820, clock, SyncOrder::NextFirst);
        assert_eq!((at(&p, 4), at(&p, 16)), (100_000, 100_000 - 8820));
        assert_eq!(build_sync(false, 0, 0, SyncClock::Ntp(0), AIRPLAY1_SYNC_ORDER).len(), 20);
    }

    /// A sync packet names the next packet's timestamp at that packet's
    /// slot, not at the time the sync goes out: here the slot is 40 ms
    /// ahead. The 1 Hz syncs after it name whatever the audio sender
    /// published last.
    #[test]
    fn a_sync_names_its_packet_at_the_packet_s_slot() {
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let slot = Instant::now() + Duration::from_millis(40);
        let next = NextPacket::new(1_000, slot);
        let stop = Arc::new(AtomicBool::new(false));
        let sender = spawn_sync_sender(
            control,
            receiver.local_addr().unwrap(),
            next.clone(),
            352,
            AIRPLAY1_SYNC_ORDER,
            stop.clone(),
            "test".into(),
        )
        .unwrap();
        let mut buf = [0u8; 64];
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!((n, buf[0], buf[1]), (20, 0x90, 0xD4));
        assert_eq!(u64::from_be_bytes(buf[8..16].try_into().unwrap()), ntp_at(slot), "the first sync names the slot");
        assert_eq!(u32::from_be_bytes(buf[16..20].try_into().unwrap()), 1_000);
        // The audio sender moved on by a packet.
        let later = slot + Duration::from_micros(7_982);
        next.set(1_352, later);
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!((n, buf[0]), (20, 0x80));
        assert_eq!(u64::from_be_bytes(buf[8..16].try_into().unwrap()), ntp_at(later));
        assert_eq!(u32::from_be_bytes(buf[16..20].try_into().unwrap()), 1_352);
        stop.store(true, Ordering::Release);
        sender.join().unwrap();

        // Over PTP the time is nanoseconds on our clock at the slot.
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let timeline = crate::airplay::ap2_ptp::PtpTimeline::new(crate::airplay::ap2_ptp::PtpMasterClock::new(), 0x42);
        let stop = Arc::new(AtomicBool::new(false));
        let sender = spawn_sync_sender_ptp(
            control,
            receiver.local_addr().unwrap(),
            NextPacket::new(5_000, slot),
            352,
            timeline.clone(),
            AIRPLAY2_SYNC_ORDER,
            stop.clone(),
            "test".into(),
        )
        .unwrap();
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!((n, buf[1]), (28, 0xD7));
        assert_eq!(u64::from_be_bytes(buf[8..16].try_into().unwrap()), timeline.our_ns_at(slot));
        assert_eq!(u64::from_be_bytes(buf[20..28].try_into().unwrap()), 0x42);
        stop.store(true, Ordering::Release);
        sender.join().unwrap();
    }

    #[test]
    fn resend_buffer_records_evicts_and_fetches() {
        let rb = ResendBuffer::new(3);
        rb.record(10, &[0xAA]);
        rb.record(11, &[0xBB]);
        rb.record(12, &[0xCC]);
        assert_eq!(rb.get(10).as_deref(), Some(&[0xAA][..]));
        // Fourth push evicts seq 10.
        rb.record(13, &[0xDD]);
        assert_eq!(rb.get(10), None);
        assert_eq!(rb.get(13).as_deref(), Some(&[0xDD][..]));
        assert_eq!(rb.get(999), None);
    }

    /// A history of `n` small packets with sequence numbers 0..n.
    fn history(n: u16) -> Arc<ResendBuffer> {
        let h = ResendBuffer::new(512);
        for seq in 0..n {
            h.record(seq, &[0x80, 0x60, (seq >> 8) as u8, seq as u8]);
        }
        h
    }

    fn request(first: u16, count: u16) -> [u8; 8] {
        let mut r = [0x80, 0xD5, 0, 1, 0, 0, 0, 0];
        r[4..6].copy_from_slice(&first.to_be_bytes());
        r[6..8].copy_from_slice(&count.to_be_bytes());
        r
    }

    #[test]
    fn a_resend_flood_is_held_to_the_rate() {
        let h = history(512);
        let stats = ResendStats::default();
        let t0 = Instant::now();
        let mut limit = ResendLimit::new(t0);
        let mut sent = 0u64;
        // Ten full-size requests at once: the burst (two of them) goes out.
        for _ in 0..10 {
            sent += answer_resend_request(&request(0, 128), &h, &mut limit, t0, &stats, |_| true).sent as u64;
        }
        assert_eq!(sent, 256);
        assert_eq!(stats.queue_drops.load(Ordering::Relaxed), 8 * 128);
        // 100 ms later: 100 packets' worth has come back.
        let out = answer_resend_request(&request(128, 128), &h, &mut limit, t0 + Duration::from_millis(100), &stats, |_| true);
        assert_eq!(out, ResendOutcome { sent: 100, held_back: 28 });
        // A flood kept up for ten seconds gets the rate, nothing more.
        let mut flood_sent = 0u64;
        for ms in 1..=10_000u64 {
            let now = t0 + Duration::from_millis(100 + ms);
            flood_sent += answer_resend_request(&request(0, 128), &h, &mut limit, now, &stats, |_| true).sent as u64;
        }
        assert!((9_999..=10_001).contains(&flood_sent), "{flood_sent}");
        assert_eq!(stats.packets.load(Ordering::Relaxed), 256 + 100 + flood_sent);
        assert_eq!(stats.requests.load(Ordering::Relaxed), 10 + 1 + 10_000);
    }

    /// A badly lossy link — 500 lost packets a second, four times the
    /// stream's packet rate — gets every one of them back.
    #[test]
    fn heavy_genuine_loss_is_fully_served() {
        let h = history(512);
        let stats = ResendStats::default();
        let t0 = Instant::now();
        let mut limit = ResendLimit::new(t0);
        for i in 0..1250u64 {
            let now = t0 + Duration::from_millis(i * 8);
            let first = (i * 4 % 508) as u16;
            let out = answer_resend_request(&request(first, 4), &h, &mut limit, now, &stats, |_| true);
            assert_eq!(out, ResendOutcome { sent: 4, held_back: 0 }, "request {i}");
        }
        assert_eq!(stats.queue_drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn unknown_sequence_numbers_send_nothing_and_cost_nothing() {
        let h = history(64);
        let stats = ResendStats::default();
        let t0 = Instant::now();
        let mut limit = ResendLimit::new(t0);
        for _ in 0..100 {
            let out = answer_resend_request(&request(20_000, 128), &h, &mut limit, t0, &stats, |_| panic!("sent"));
            assert_eq!(out, ResendOutcome::default());
        }
        let out = answer_resend_request(&request(0, 64), &h, &mut limit, t0, &stats, |_| true);
        assert_eq!(out.sent, 64);
        assert_eq!(stats.queue_drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn one_request_resends_at_most_128_packets_in_order() {
        let h = history(512);
        let stats = ResendStats::default();
        let mut limit = ResendLimit::new(Instant::now());
        let mut seqs = Vec::new();
        let out = answer_resend_request(&request(300, 1000), &h, &mut limit, Instant::now(), &stats, |resp| {
            seqs.push(u16::from_be_bytes([resp[2], resp[3]]));
            true
        });
        assert_eq!(out.sent, 128);
        assert_eq!(seqs, (300..428).collect::<Vec<u16>>());
    }

    /// The responder thread applies the limit: a burst of requests from
    /// the receiver's address gets the burst allowance back, plus what the
    /// rate refills while the replies are read, and no more.
    #[test]
    fn responder_thread_holds_a_flood_to_the_rate() {
        let speaker = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control_addr = control.local_addr().unwrap();
        let stats = Arc::new(ResendStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let handle = spawn_resend_responder(
            control,
            speaker.local_addr().unwrap(),
            history(512),
            stats.clone(),
            stop.clone(),
            "test".into(),
        )
        .unwrap();
        for i in 0..20u16 {
            speaker.send_to(&request(i * 16, 128), control_addr).unwrap();
        }
        speaker.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut got = 0u64;
        let mut buf = [0u8; 64];
        while speaker.recv_from(&mut buf).is_ok() {
            got += 1;
        }
        let elapsed = started.elapsed().as_secs_f64();
        stop.store(true, Ordering::Release);
        handle.join().unwrap();
        let ceiling = RESEND_BURST + elapsed * RESEND_RATE_PER_SEC + 1.0;
        assert!(got >= 256 && (got as f64) <= ceiling, "got {got}, ceiling {ceiling}");
        assert_eq!(stats.packets.load(Ordering::Relaxed), got);
        assert_eq!(stats.requests.load(Ordering::Relaxed), 20);
        assert_eq!(stats.packets.load(Ordering::Relaxed) + stats.queue_drops.load(Ordering::Relaxed), 20 * 128);
    }

    #[test]
    fn classic_resend_answers_the_requesting_port() {
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (control, advertised, requests) = (bind(), bind(), bind());
        let port = control.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let resend = ResendBuffer::new(8);
        resend.record(42, b"original RTP bytes");
        let sender = spawn_resend_responder(control, advertised.local_addr().unwrap(), resend,
            Arc::new(ResendStats::default()), stop.clone(), "source port".into()).unwrap();
        requests.send_to(&request(42, 1), port).unwrap();
        requests.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut packet = [0; 64];
        let received = requests.recv(&mut packet);
        stop.store(true, Ordering::Release);
        sender.join().unwrap();
        assert_eq!(&packet[..received.unwrap()], b"\x80\xd6\x00\x2aoriginal RTP bytes");
    }

    #[test]
    fn resend_response_wraps_original_packet() {
        let original = [0x80, 0x60, 0x12, 0x34, 0xDE, 0xAD];
        let resp = build_resend_response(0x1234, &original);
        assert_eq!(resp[0], 0x80);
        assert_eq!(resp[1], 0xD6);
        assert_eq!(&resp[2..4], &[0x12, 0x34]); // echoed seq
        assert_eq!(&resp[4..], &original); // original packet appended verbatim
    }
}

/// Where a sync packet puts the two RTP timestamps it carries: the next
/// packet's (the write head), and the one that plays at the packet's time,
/// the next packet's minus the latency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOrder {
    /// Bytes 4..8 the timestamp that plays (the next packet's minus the
    /// latency), bytes 16..20 the next packet's: the classic RAOP sync, and
    /// OwnTone's 0xD7 one.
    PlayingFirst,
    /// Bytes 4..8 the next packet's timestamp, unshifted, bytes 16..20 that
    /// minus the latency.
    NextFirst,
}

/// The field order AirPlay 1 receivers get.
pub const AIRPLAY1_SYNC_ORDER: SyncOrder = SyncOrder::PlayingFirst;

/// The field order the general AirPlay 2 realtime stream sends, over NTP
/// and PTP alike: third-party AirPlay 2 speakers, Apple TVs, and a HomePod
/// sent that stream.
pub const AIRPLAY2_SYNC_ORDER: SyncOrder = SyncOrder::PlayingFirst;

/// The field order the HomePod realtime profile sends (single HomePods and
/// stereo pairs). It rests on the reading that a HomePod applies the stream
/// SETUP's `latencyMin` itself, so subtracting the latency in bytes 4..8 as
/// well would double the delay; nothing in this repository confirms that
/// reading. With [`SyncOrder::PlayingFirst`] a HomePod gets the order every
/// other receiver gets.
pub const HOMEPOD_SYNC_ORDER: SyncOrder = SyncOrder::NextFirst;

/// The clock a sync packet's time is on, with that time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncClock {
    /// An NTP timestamp (seconds since 1900 in the high 32 bits, the
    /// fraction in the low ones): the 20-byte 0xD4 packet of AirPlay 1 and
    /// of AirPlay 2 over NTP.
    Ntp(u64),
    /// Nanoseconds on the PTP clock `clock_id` names: OwnTone's 28-byte
    /// 0xD7 packet (`sync_packet_ptp_make`), with no NTP epoch and no 32.32
    /// fixed point, ending with that clock's identity so the receiver maps
    /// RTP time onto the right clock.
    Ptp { ns: u64, clock_id: u64 },
}

/// The one sync packet builder: the next packet's timestamp `next_rtp`, at
/// the time in `clock`, for a receiver `latency` samples behind, with the
/// timestamps in `order`. `first`: the stream's first sync (the extension
/// bit set, `0x90`).
pub fn build_sync(first: bool, next_rtp: u32, latency: u32, clock: SyncClock, order: SyncOrder) -> Vec<u8> {
    let playing = next_rtp.wrapping_sub(latency);
    let (head, tail) = match order {
        SyncOrder::PlayingFirst => (playing, next_rtp),
        SyncOrder::NextFirst => (next_rtp, playing),
    };
    let (kind, constant, len, time) = match clock {
        SyncClock::Ntp(t) => (0xD4, 0x0007, 20, t),
        SyncClock::Ptp { ns, .. } => (0xD7, 0x0006, 28, ns),
    };
    let mut pkt = vec![0u8; len];
    pkt[0] = if first { 0x90 } else { 0x80 };
    pkt[1] = kind;
    BigEndian::write_u16(&mut pkt[2..4], constant);
    BigEndian::write_u32(&mut pkt[4..8], head);
    BigEndian::write_u64(&mut pkt[8..16], time);
    BigEndian::write_u32(&mut pkt[16..20], tail);
    if let SyncClock::Ptp { clock_id, .. } = clock {
        BigEndian::write_u64(&mut pkt[20..28], clock_id);
    }
    pkt
}

// ---------------------------------------------------------------------------
// Retransmit / resend (control channel)
// ---------------------------------------------------------------------------

/// Largest run of packets we'll re-send for a single request — a sanity
/// cap so a malformed `count` can't make us flood the receiver.
const MAX_RESEND_RUN: u16 = 128;

/// Packets re-sent per second, on average, at most. About eight times the
/// stream's own packet rate (44100 / 352 ≈ 125 a second), so even a very
/// lossy link gets back every packet it asks for, while a flood of
/// requests — which takes no more than datagrams that carry the
/// receiver's address — can't make us send more than this at the speaker.
const RESEND_RATE_PER_SEC: f64 = 1000.0;
/// Packets that can be re-sent back to back before the rate applies: two
/// full-size requests.
const RESEND_BURST: f64 = 256.0;

/// Ring of recently-sent audio packets keyed by RTP sequence number, so
/// we can answer the receiver's retransmit (resend) requests when Wi-Fi
/// drops a packet. Stores the full on-wire bytes (RTP header + payload),
/// which works for RAOP (plain/AES) and AirPlay 2 (ChaCha-sealed) alike.
pub struct ResendBuffer {
    inner: Mutex<VecDeque<(u16, Vec<u8>)>>,
    cap: usize,
}

impl ResendBuffer {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VecDeque::with_capacity(cap)),
            cap,
        })
    }

    /// Record a just-sent packet. Evicts the oldest once at capacity.
    pub fn record(&self, seq: u16, packet: &[u8]) {
        let mut q = self.inner.lock().unwrap();
        if q.len() >= self.cap {
            q.pop_front();
        }
        q.push_back((seq, packet.to_vec()));
    }

    /// Fetch a previously-sent packet by sequence number, newest first.
    pub fn get(&self, seq: u16) -> Option<Vec<u8>> {
        let q = self.inner.lock().unwrap();
        q.iter().rev().find(|(s, _)| *s == seq).map(|(_, p)| p.clone())
    }
}

/// Wrap an original audio packet in the 4-byte RAOP resend-response
/// header (`0x80 0xD6 <orig-seq BE>`) the receiver expects on the
/// control channel.
fn build_resend_response(seq: u16, original_packet: &[u8]) -> Vec<u8> {
    let mut resp = Vec::with_capacity(4 + original_packet.len());
    resp.push(0x80);
    resp.push(0xD6); // M=1, PT=86 (resend response)
    resp.extend_from_slice(&seq.to_be_bytes());
    resp.extend_from_slice(original_packet);
    resp
}

/// Retransmission counters for one session, shared between the resend
/// responder (writer) and whoever reports them (the Stats card, the log
/// line at exit). Resend requests are the receiver telling us packets
/// went missing: a rising rate at a low AirPlay buffer means the network
/// can't sustain that buffer — the one signal a user needs to decide to
/// raise it.
#[derive(Default, Debug)]
pub struct ResendStats {
    /// Original media packets attempted, excluding every kind of repair.
    pub originals: AtomicU64,
    /// Successfully delivered to the socket with non-silent source audio.
    pub sounding: AtomicU64,
    /// Resend requests received (each names a run of sequence numbers).
    pub requests: AtomicU64,
    /// Packets actually re-sent in response.
    pub packets: AtomicU64,
    /// Packets named by requests (sum of the requested runs).
    pub requested: AtomicU64,
    /// Requested packets no longer (or never) in the history.
    pub missing: AtomicU64,
    /// Requested packets past their playout deadline (not resent).
    pub expired: AtomicU64,
    /// Requested packets not re-sent because a limit was reached: the
    /// pending queue was full (HomePod path) or the rate limit held them
    /// back (the classic responder).
    pub queue_drops: AtomicU64,
    /// Resends that failed on the socket.
    pub send_errors: AtomicU64,
}

impl ResendStats {
    /// `(requests, packets re-sent)`.
    pub fn snapshot(&self) -> (u64, u64) {
        (self.requests.load(Ordering::Relaxed), self.packets.load(Ordering::Relaxed))
    }
}

/// True when a datagram from `peer` came from the receiver's address
/// (IPv4-mapped IPv6 folded). Resend requests from anyone else on the LAN
/// are ignored, so a third party can't make us re-send audio at the
/// receiver. PTP is deliberately not filtered this way: a grouped
/// receiver's clock messages can come from another unit's address.
pub(crate) fn from_receiver(peer: IpAddr, receiver: IpAddr) -> bool {
    crate::stream_gate::canonical_ip(peer) == crate::stream_gate::canonical_ip(receiver)
}

/// Token bucket over re-sent packets: holds up to [`RESEND_BURST`] and
/// refills at [`RESEND_RATE_PER_SEC`].
struct ResendLimit {
    tokens: f64,
    refilled: Instant,
}

impl ResendLimit {
    fn new(now: Instant) -> Self {
        Self { tokens: RESEND_BURST, refilled: now }
    }

    /// Take one packet's worth, if there is one.
    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.tokens = (self.tokens + elapsed * RESEND_RATE_PER_SEC).min(RESEND_BURST);
        self.refilled = self.refilled.max(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What one resend request came to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ResendOutcome {
    /// Packets re-sent.
    sent: u16,
    /// Packets still in the history that the rate limit held back.
    held_back: u16,
}

/// Answer one resend request (`0x80 0xD5`, seq, first seq, count): re-send
/// each requested packet still in `history`, at most [`MAX_RESEND_RUN`] of
/// them and only as far as `limit` allows, through `send` (true = sent).
/// Unknown sequence numbers cost nothing. Packets held back by the limit
/// are counted in `stats.queue_drops`.
fn answer_resend_request(
    request: &[u8],
    history: &ResendBuffer,
    limit: &mut ResendLimit,
    now: Instant,
    stats: &ResendStats,
    mut send: impl FnMut(&[u8]) -> bool,
) -> ResendOutcome {
    stats.requests.fetch_add(1, Ordering::Relaxed);
    let first = BigEndian::read_u16(&request[4..6]);
    let requested = BigEndian::read_u16(&request[6..8]);
    stats.requested.fetch_add(u64::from(requested), Ordering::Relaxed);
    let count = requested.min(MAX_RESEND_RUN);
    let mut out = ResendOutcome::default();
    for i in 0..count {
        let seq = first.wrapping_add(i);
        let Some(pkt) = history.get(seq) else {
            stats.missing.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if !limit.take(now) {
            out.held_back += 1;
            continue;
        }
        if send(&build_resend_response(seq, &pkt)) {
            out.sent += 1;
        }
    }
    stats.packets.fetch_add(out.sent as u64, Ordering::Relaxed);
    stats.queue_drops.fetch_add(out.held_back as u64, Ordering::Relaxed);
    out
}

/// pyatv and saundo answer a classic resend on the port that requested
/// it. False restores the control port declared in SETUP.
const RESEND_TO_REQUEST_SOURCE: bool = true;

/// Spawn the retransmit responder. Listens on the control socket for
/// resend *requests* (`0x80 0xD5`: first-missing-seq + run length) from
/// the receiver's address and re-sends matching buffered packets to the
/// request's source port, within [`RESEND_RATE_PER_SEC`].
///
/// The control socket is shared with the sync sender via `try_clone`
/// (the sync sender only writes; this thread reads + writes).
pub fn spawn_resend_responder(
    control_socket: UdpSocket,
    receiver_control_addr: SocketAddr,
    resend: Arc<ResendBuffer>,
    stats: Arc<ResendStats>,
    stop_flag: Arc<AtomicBool>,
    receiver_name: String,
) -> std::io::Result<thread::JoinHandle<()>> {
    control_socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    thread::Builder::new()
        .name(format!("stream-to-speaker-airplay-resend:{}", receiver_name))
        .spawn(move || {
            let _class = super::pacing::timing_thread_class("AirPlay control/timing");
            let mut buf = [0u8; 64];
            let mut requests: u64 = 0;
            let mut limit = ResendLimit::new(Instant::now());
            let mut limit_logged = false;
            while !stop_flag.load(Ordering::Acquire) {
                match control_socket.recv_from(&mut buf) {
                    // Resend request: 0x80 0xD5, seq(2), first(2), count(2).
                    Ok((n, peer))
                        if n >= 8
                            && buf[1] == 0xD5
                            && from_receiver(peer.ip(), receiver_control_addr.ip()) =>
                    {
                        requests += 1;
                        if requests == 1 {
                            info!("AirPlay resend: first request from {}", peer);
                        }
                        let target = if RESEND_TO_REQUEST_SOURCE { peer } else { receiver_control_addr };
                        let out = answer_resend_request(&buf[..n], &resend, &mut limit, Instant::now(), &stats, |resp| {
                            control_socket.send_to(resp, target).is_ok()
                        });
                        if out.held_back > 0 && !limit_logged {
                            limit_logged = true;
                            warn!(
                                "AirPlay resend: requests from {} ask for more than {} packets a second; \
                                 holding back the rest",
                                peer, RESEND_RATE_PER_SEC
                            );
                        }
                        debug!(
                            "AirPlay resend: req first={} count={} → re-sent {}, held back {}",
                            BigEndian::read_u16(&buf[4..6]),
                            BigEndian::read_u16(&buf[6..8]),
                            out.sent,
                            out.held_back
                        );
                    }
                    // Anything else on the control socket (e.g. the
                    // receiver echoing sync) we ignore.
                    Ok(_) => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(e) => {
                        warn!("AirPlay resend recv error: {}", e);
                    }
                }
            }
            let (req, pk) = stats.snapshot();
            info!(
                "AirPlay resend responder: exiting after {} resend request(s), {} packet(s) re-sent, \
                 {} held back by the rate limit",
                req,
                pk,
                stats.queue_drops.load(Ordering::Relaxed)
            );
        })
}
