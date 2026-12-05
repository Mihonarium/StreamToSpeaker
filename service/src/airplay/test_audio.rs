//! Test-only audio for the sender tests: a signal whose every frame says
//! where it is, fed to a sender at the pace the driver delivers audio, and
//! the receiver's side of reading it back out of the packets, so a test can
//! tell which audio each packet carried.

use std::sync::Arc;
use std::time::Duration;

use crate::airplay::rtp::FRAMES_PER_PACKET;
use crate::http_server::PcmFrame;

/// Frame `i` of a signal whose every frame says where it is: the left
/// sample counts frames, the right one is its complement.
pub fn marked_frame(i: usize) -> (i16, i16) {
    let left = i as u16 as i16;
    (left, !left)
}

/// Feed `frames` frames of the marked signal in 10 ms frames, at the
/// pace the driver delivers them. Ends early once the sender is gone.
pub fn feed_marked(samples: crossbeam_channel::Sender<PcmFrame>, frames: usize) {
    for first in (0..frames).step_by(441) {
        let bytes: Vec<u8> = (first..first + 441)
            .flat_map(|i| {
                let (l, r) = marked_frame(i);
                [l.to_le_bytes(), r.to_le_bytes()].concat()
            })
            .collect();
        if samples.send(PcmFrame(Arc::new(bytes))).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Read the realtime receiver's audio for a second after a refused 15% limit.
pub(super) fn check_refused_limit(
    media: &std::net::UdpSocket,
    input: &crossbeam_channel::Sender<PcmFrame>,
    audio: impl Fn(&[u8]) -> Vec<u8>,
) {
    use std::io::ErrorKind;
    use std::time::Instant;
    let frame = PcmFrame(Arc::new(30_000i16.to_le_bytes().repeat(441 * 2)));
    let db = super::session::volume_pct_to_raop_db(15);
    let ceiling = (30_000.0 * 10.0f32.powf(db / 20.0)).ceil() as u16;
    let mut decoder = alac::Decoder::new(
        alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap(),
    );
    media.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    let mut packet = [0; 2048];
    while Instant::now() < until {
        let _ = input.send(frame.clone());
        match media.recv(&mut packet) {
            Ok(n) if packet[1] & 0x7f == 96 => {
                let mut out = [0i16; FRAMES_PER_PACKET * 2];
                let decoded = decoder.decode_packet(&audio(&packet[..n]), &mut out).unwrap();
                let peak = decoded.iter().map(|s| s.unsigned_abs()).max().unwrap();
                assert!(peak <= ceiling, "received peak {peak} after the speaker refused the 15% limit");
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
            Err(e) => panic!("receiving audio: {e}"),
        }
    }
}

/// Where one packet's audio (its interleaved samples, as the receiver
/// decoded them) starts in the marked signal: the number of its first
/// frame, counted modulo 2^16 as the signal counts, or None for a packet
/// of silence. Panics unless the packet is silence or one run of
/// consecutive frames of the signal.
pub fn marked_start(samples: &[i16]) -> Option<u16> {
    assert_eq!(samples.len(), FRAMES_PER_PACKET * 2, "a packet carries 352 frames");
    if samples.iter().all(|&s| s == 0) {
        return None;
    }
    let first = samples[0] as u16;
    for (j, frame) in samples.chunks_exact(2).enumerate() {
        assert_eq!((frame[0], frame[1]), marked_frame(first as usize + j), "frame {j} of a packet");
    }
    Some(first)
}

/// Open a realtime AirPlay 2 packet as a receiver does: the nonce from its
/// last 8 bytes, the header's bytes 4..12 as the associated data.
pub fn open_audio(key: &[u8; 32], packet: &[u8]) -> Vec<u8> {
    use chacha20poly1305::aead::{Aead, Payload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
    let (header, sealed) = packet.split_at(12);
    let (body, suffix) = sealed.split_at(sealed.len() - 8);
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(suffix);
    ChaCha20Poly1305::new(key.into())
        .decrypt((&nonce).into(), Payload { msg: body, aad: &header[4..12] })
        .expect("the packet opens with the session's audio key")
}

/// One packet as the receiver read it: its sequence number, and where its
/// audio starts in the marked signal ([`marked_start`]).
pub type Heard = (u16, Option<u16>);

/// Check what a receiver heard, in the order it arrived, from a sender fed
/// the marked signal and held up once, at the packet with sequence number
/// `stalled`, for less than the sender's limit, so that the `late` packets
/// after it were due before it went out:
///
/// - every frame of the audio arrived in order, none dropped around the
///   stall: each packet with audio carries the frames right after those of
///   the packet with audio before it;
/// - the late packets carried that audio rather than silence: at least
///   half of them (the feeder runs a little slower than real time, so the
///   last ones may find nothing more queued); a sender that drops what
///   queued during the stall sends two at most.
pub fn assert_late_slots_carried_their_audio(heard: &[Heard], stalled: u16, late: u16) {
    // A packet's place relative to the stalled one.
    let place = |seq: u16| seq.wrapping_sub(stalled) as i16;
    let audio: Vec<(u16, u16)> = heard.iter().filter_map(|&(seq, start)| Some((seq, start?))).collect();
    assert!(audio.first().is_some_and(|&(seq, _)| place(seq) < 0), "no audio before the stall: {heard:?}");
    assert!(audio.last().is_some_and(|&(seq, _)| place(seq) > late as i16), "no audio after the late packets: {heard:?}");
    for pair in audio.windows(2) {
        let ((seq_a, a), (seq_b, b)) = (pair[0], pair[1]);
        assert_eq!(
            b,
            a.wrapping_add(FRAMES_PER_PACKET as u16),
            "packet {seq_b} carries the frames from {b}, packet {seq_a} those from {a}: audio between them was dropped"
        );
    }
    let carried = heard.iter().filter(|&&(seq, start)| (1..=late as i16).contains(&place(seq)) && start.is_some()).count();
    assert!(2 * carried >= late as usize, "{carried} of the {late} late packets carried audio: {heard:?}");
}
