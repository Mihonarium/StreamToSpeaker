//! Audio loop: takes packets from the [`AudioSource`], processes them and
//! publishes them to the stream hub.
//!
//! Two threads. The reader owns the source and does nothing but wait in
//! `recv_packet`, handing each packet over a channel. That wait lasts as
//! long as Windows plays nothing: the driver holds a read until a stream
//! runs, and WASAPI loopback delivers nothing in silence. The loop thread
//! processes what arrives and, once the source has been quiet for
//! [`QUIET_BEFORE_SILENCE`] (or at once when the driver says its stream
//! stopped), publishes paced silence in its place, so a speaker pulling the
//! HTTP stream keeps getting data: the server ends a stream after 30 s
//! without any. The next packet from the source ends the silence at once.
//!
//! When the source fails (the sound device was disabled, removed or
//! updated under the app), the reader opens it again after a growing
//! delay; the silence goes on meanwhile and the window says what happened.

use anyhow::{Context, Result};
use crossbeam_channel::{bounded, RecvTimeoutError, Sender};
use log::{debug, info, warn};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::App;
use crate::audio_source::{AudioPacket, AudioSource, LocalPlayback, PACKET_FLAG_HINT_SILENT, PACKET_FLAG_STREAM_RESTART};
use crate::equalizer::Equalizer;
use crate::http_server::{samples_to_wav_le_bytes, PcmFrame};
use crate::pro_audio::ProAudio;
use crate::silence::SilenceDetector;
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};

/// Opens the source again after it failed.
pub type Reopen = Box<dyn FnMut() -> Result<Box<dyn AudioSource>> + Send>;

/// Delays before each attempt to open a failed source again; the last
/// repeats. A device that is gone is tried a few times a minute, and one
/// that comes back (a driver update, Device Manager) is found within
/// seconds.
const REOPEN_DELAYS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// Packets the reader may queue ahead of the loop: none, it hands each one
/// over. When the loop falls behind, the sound waits in the driver's ring
/// (which drops its oldest) rather than in a queue that would deliver it
/// late, as when reading and processing were one thread.
const READER_QUEUE: usize = 0;

/// How long a reopened source must stay open without failing before the
/// window says the sound is back (when no sound has come yet).
const BACK_AFTER: Duration = Duration::from_secs(3);

/// The loop's timings, shorter in tests.
struct Timing {
    reopen_delays: &'static [Duration],
    back_after: Duration,
}

const TIMING: Timing = Timing { reopen_delays: REOPEN_DELAYS, back_after: BACK_AFTER };

/// 10 ms of silence per packet, the length the driver's stop marker has.
const SILENCE_FRAMES: usize = WIRE_SAMPLE_RATE as usize / 100;

enum PacketOrigin {
    Source(LocalPlayback, Instant),
    Idle(Instant),
}

/// What the reader hands the loop.
enum FromReader {
    Packet(AudioPacket, LocalPlayback, Instant),
    /// The source failed (why); the reader is opening it again.
    Lost(String),
    /// A reopened source is being read.
    Reopened,
}

/// Run the audio loop until shutdown. `source` is read on a thread of its
/// own and dropped there (releasing its handles); `reopen` replaces it when
/// it fails.
pub fn run(app: Arc<App>, source: Box<dyn AudioSource>, reopen: Reopen) -> Result<()> {
    run_with(app, source, reopen, &TIMING)
}

fn run_with(app: Arc<App>, source: Box<dyn AudioSource>, reopen: Reopen, timing: &'static Timing) -> Result<()> {
    info!("audio loop: source = {}", source.name());
    let (tx, rx) = bounded::<FromReader>(READER_QUEUE);
    let reader_app = app.clone();
    std::thread::Builder::new()
        .name("stream-to-speaker-audio-read".to_string())
        .spawn(move || read_source(&reader_app, source, reopen, timing.reopen_delays, &tx))
        .context("spawning the audio reader thread")?;

    // The loop thread's scheduling class while it runs: the "Pro Audio"
    // class the driver read has too (the source sets that on the reader), so
    // the processing doesn't fall behind under load as it would at normal
    // priority.
    let _priority = ProAudio::for_this_thread("audio loop");
    let mut rx = rx;
    let mut out = Output::new(&app);
    let mut feed = Feed::new(Instant::now());
    let mut back = BackCheck::new(timing.back_after);
    while !app.is_shutting_down() {
        // A listening check is real audio even when capture is idle. Deliver
        // its frames at the wire rate instead of the optional keep-alive rate.
        let pace = if app.ticks_playing() { duration_of(SILENCE_FRAMES) }
            else { Duration::from_millis(app.silence_pace_ms.load(Ordering::Relaxed).max(1)) };
        let wake = match back.wake_at() {
            Some(at) => at.min(feed.wake_at()),
            None => feed.wake_at(),
        };
        let got = rx.recv_deadline(wake);
        match got {
            Ok(FromReader::Packet(pkt, playback, received)) => {
                if is_stream_stop(&pkt) {
                    // The driver completes the read it holds with nothing
                    // when Windows stops the stream.
                    debug!("audio: stream stopped; sending silence until it starts again");
                    let _ = feed.source_stopped(Instant::now(), pace);
                } else {
                    out.publish_from_source(&app, &mut feed, pkt, playback, received, Instant::now(), pace);
                    back.sound();
                }
            }
            Ok(FromReader::Lost(why)) => {
                back.lost();
                app.note_sound_input_lost(&why);
            }
            Ok(FromReader::Reopened) => back.reopened(Instant::now()),
            Err(RecvTimeoutError::Timeout) => {
                if let Some(at) = feed.silence_due(Instant::now(), pace) {
                    out.publish(&app, AudioPacket::silence(SILENCE_FRAMES), PacketOrigin::Idle(at));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                if app.is_shutting_down() {
                    break;
                }
                // The reader only ends at shutdown; keep the silence going.
                back.lost();
                app.note_sound_input_lost("the audio reader stopped");
                rx = crossbeam_channel::never();
            }
        }
        if back.is_back(Instant::now()) {
            back.told();
            app.note_sound_input_back();
        }
    }
    info!("audio loop: exiting");
    Ok(())
}

/// The driver's "stream stopped": a read completed with no audio, which
/// the source turns into a packet of zeros marked silent.
fn is_stream_stop(pkt: &AudioPacket) -> bool {
    !pkt.samples.is_empty()
        && pkt.flags & PACKET_FLAG_HINT_SILENT != 0
        && pkt.samples.iter().all(|&s| s == 0)
}

/// The reader thread: hand every packet over; when the source fails, drop
/// it, then open it again until that works or the app shuts down. The
/// delays grow across failures until a source delivers audio, so one that
/// opens but fails at once isn't reopened every second.
fn read_source(
    app: &App,
    mut source: Box<dyn AudioSource>,
    mut reopen: Reopen,
    delays: &[Duration],
    tx: &Sender<FromReader>,
) {
    let mut attempts = 0;
    loop {
        let playback = source.local_playback();
        let failure = loop {
            if source.needs_reopen() { break None; }
            match source.recv_packet() {
                Ok(_) if source.needs_reopen() => break None,
                Ok(pkt) => {
                    let received = Instant::now();
                    let packet_time = if pkt.timestamp_qpc == 0 {
                        received.checked_sub(duration_of(pkt.frame_count())).unwrap_or(received)
                    } else {
                        let age = crate::qpc::query_performance_counter().saturating_sub(pkt.timestamp_qpc);
                        received.checked_sub(crate::qpc::qpc_delta_to_duration(age)).unwrap_or(received)
                    };
                    attempts = 0;
                    if tx.send(FromReader::Packet(pkt, playback.clone(), packet_time)).is_err() {
                        return;
                    }
                }
                Err(e) => break Some(e),
            }
        };
        if app.is_shutting_down() {
            return;
        }
        drop(source);
        let failure = match failure {
            Some(e) => e,
            None => match reopen() {
                Ok(new_source) => {
                    source = new_source;
                    continue;
                }
                Err(e) => e,
            },
        };
        if tx.send(FromReader::Lost(format!("{failure:#}"))).is_err() {
            return;
        }
        source = match open_again_after(app, delays, &mut attempts, "the audio source", &mut reopen) {
            Some(s) => s,
            None => return,
        };
        info!("audio loop: source opened again ({})", source.name());
        if tx.send(FromReader::Reopened).is_err() {
            return;
        }
    }
}

/// Open `what` (something of the sound device's that failed) again with
/// `open`, after a growing delay, until that works: what it opened, or None
/// if the app shuts down first. `attempts` counts on across failures; reset
/// it once what was opened works, so one that opens but fails at once
/// waits longer each time.
pub fn open_again<T>(
    app: &App,
    attempts: &mut usize,
    what: &str,
    open: impl FnMut() -> Result<T>,
) -> Option<T> {
    open_again_after(app, REOPEN_DELAYS, attempts, what, open)
}

/// [`open_again`] after each of `delays` in turn, the last repeating,
/// counting on from `attempts` made before (and counting these).
fn open_again_after<T>(
    app: &App,
    delays: &[Duration],
    attempts: &mut usize,
    what: &str,
    mut open: impl FnMut() -> Result<T>,
) -> Option<T> {
    loop {
        let delay = delays[(*attempts).min(delays.len() - 1)];
        if !app.sleep_unless_shutdown(delay) {
            return None;
        }
        *attempts += 1;
        match open() {
            Ok(opened) => return Some(opened),
            Err(e) => debug!("{}: still can't open it (attempt {}): {:#}", what, attempts, e),
        }
    }
}

/// Everything between a packet and the hub: equalizer, silence handling
/// and the clock-skew trim. (A speaker's delay changes are applied to the
/// stream of the speaker they belong to: see `delay::catch_up`.)
struct Output {
    silence: SilenceDetector,
    eq: Equalizer,
    /// Rate-fudge accumulator for clock-skew compensation.
    fudge_accum: f64,
    last_packet_log: Instant,
    packet_count_since_log: u64,
}

impl Output {
    fn new(app: &App) -> Self {
        Self {
            silence: SilenceDetector::new(
                app.config.silence_packets_threshold,
                !app.config.no_silence_injection,
            ),
            // A no-op until a curve is enabled; new curves arrive from
            // `app.eq` and are crossfaded in.
            eq: Equalizer::new(WIRE_SAMPLE_RATE, WIRE_CHANNELS),
            fudge_accum: 0.0,
            last_packet_log: Instant::now(),
            packet_count_since_log: 0,
        }
    }

    /// A packet from the source, taken at `now`, goes out: after silence,
    /// behind the silence that fills the time up to its sound, and whole
    /// unless the stream would run more than this packet ahead of the clock
    /// (see [`Feed::source_packet`]).
    #[allow(clippy::too_many_arguments)]
    fn publish_from_source(
        &mut self,
        app: &App,
        feed: &mut Feed,
        pkt: AudioPacket,
        playback: LocalPlayback,
        received: Instant,
        now: Instant,
        pace: Duration,
    ) {
        let Handover { fill, over } = feed.source_packet(now, pkt.frame_count(), pace);
        if fill > 0 {
            let at = received.checked_sub(duration_of(fill)).unwrap_or(received);
            self.publish(app, AudioPacket::silence(fill), PacketOrigin::Idle(at));
        }
        let mut pkt = pkt;
        leave_out_quietest(&mut pkt.samples, pkt.channels as usize, over);
        if !pkt.samples.is_empty() {
            self.publish(app, pkt, PacketOrigin::Source(playback, received));
        }
    }

    /// Process the packet and publish it to the stream.
    fn publish(&mut self, app: &App, mut pkt: AudioPacket, origin: PacketOrigin) {
        if pkt.flags & PACKET_FLAG_STREAM_RESTART != 0 {
            info!("stream restart from source (new session)");
        }

        if pkt.sample_rate != WIRE_SAMPLE_RATE || pkt.channels != WIRE_CHANNELS {
            warn!(
                "unexpected source format: rate={} ch={}; expected {}/{}",
                pkt.sample_rate, pkt.channels, WIRE_SAMPLE_RATE, WIRE_CHANNELS,
            );
            return;
        }
        match &origin {
            PacketOrigin::Source(playback, _) => {
                if let Some(tap) = app.capture_tap.get() { tap.block_from(&pkt.samples, playback); }
            }
            PacketOrigin::Idle(_) => {}
        }

        // EQ before the silence detector, so the keep-alive noise floor
        // it injects is never boosted.
        if let Some(design) = app.eq.take_ready() {
            self.eq.set_design(design);
        }
        let excluded = matches!(origin, PacketOrigin::Source(LocalPlayback::WindowsDefault, _)) && app.user_config.lock().unwrap().only_some_apps;
        if excluded {
            pkt.samples.fill(0);
        }
        // The tap for local playback above still gets the PC. Only replace the
        // samples headed to the speaker, before EQ, keep-alive and rate trim.
        let ingress = match &origin { PacketOrigin::Source(_, at) | PacketOrigin::Idle(at) => *at };
        let checking = app.replace_with_ticks(&mut pkt.samples, ingress);
        if checking.is_some() || !excluded {
            self.eq.process(&mut pkt.samples);
        }

        self.silence.process(&mut pkt);
        if matches!(origin, PacketOrigin::Source(_, _)) {
            app.note_source_packet(checking.unwrap_or_else(|| self.silence.heard_sound()));
        }

        // Rate-fudge: every whole frame the correction owes this packet is
        // inserted or dropped now; only the fraction is carried on.
        let fudge_ppm = app.rate_fudge_ppm.load(Ordering::Relaxed);
        let ch = pkt.channels as usize;
        if fudge_ppm != 0 && ch != 0 && pkt.samples.len() >= ch {
            let frames_in_pkt = pkt.samples.len() / ch;
            self.fudge_accum += (frames_in_pkt as f64) * (fudge_ppm as f64) * 1e-6;
            // A packet keeps at least one of its frames.
            let whole = (self.fudge_accum.trunc() as isize).max(1 - frames_in_pkt as isize);
            self.fudge_accum -= whole as f64;
            trim_rate(&mut pkt.samples, ch, whole);
        }

        if checking.is_none() { app.mix_test_sound(&mut pkt.samples, pkt.channels); }
        let bytes = samples_to_wav_le_bytes(&pkt.samples);
        // A packet counts as sent when a consumer of the stream took it: with
        // nobody reading the stream, nothing left this loop.
        if app.hub.publish(PcmFrame(Arc::new(bytes))) > 0 {
            app.packets_published_total.fetch_add(1, Ordering::Relaxed);
            if matches!(origin, PacketOrigin::Idle(_)) {
                app.idle_silence_packets.fetch_add(1, Ordering::Relaxed);
            }
        }

        self.packet_count_since_log += 1;
        if self.last_packet_log.elapsed() >= Duration::from_secs(10) {
            debug!(
                "{} packets streamed in last 10s, {} subscriber(s)",
                self.packet_count_since_log,
                app.hub.subscriber_count(),
            );
            self.packet_count_since_log = 0;
            self.last_packet_log = Instant::now();
        }
    }
}

/// Adds (`frames` above zero) or drops (below zero) whole frames of a
/// packet, spread evenly over it with the last of them at its end: a single
/// frame is the packet's last one, repeated or dropped.
fn trim_rate(samples: &mut Vec<i16>, ch: usize, frames: isize) {
    let have = samples.len() / ch;
    let n = frames.unsigned_abs();
    if n == 0 || have == 0 {
        return;
    }
    // How many of the `n` are due by the end of frame `k`.
    let due = |k: usize| k * n / have;
    let mut out = Vec::with_capacity(samples.len() + if frames > 0 { n * ch } else { 0 });
    for f in 0..have {
        let here = due(f + 1) - due(f);
        let copies = if frames > 0 { 1 + here } else { 1usize.saturating_sub(here) };
        for _ in 0..copies {
            out.extend_from_slice(&samples[f * ch..(f + 1) * ch]);
        }
    }
    *samples = out;
}

/// Leaves `frames` frames out of a packet where it is quietest (a stretch
/// is as loud as its loudest sample; of equally quiet stretches, the last),
/// so the first frames of a sound are the last to go.
fn leave_out_quietest(samples: &mut Vec<i16>, ch: usize, frames: usize) {
    let have = if ch == 0 { 0 } else { samples.len() / ch };
    let n = frames.min(have);
    if n == 0 {
        return;
    }
    let levels: Vec<u16> = samples.chunks_exact(ch).map(|f| f.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)).collect();
    let at = (0..=have - n).rev().min_by_key(|&at| levels[at..at + n].iter().max().copied().unwrap_or(0)).unwrap_or(0);
    samples.drain(at * ch..(at + n) * ch);
}

/// How long the source may be quiet before silence is published in its
/// place. While Windows plays, the driver hands over audio every couple of
/// milliseconds, and when this side falls behind it holds the audio back
/// in its 32 KiB ring (186 ms of sound), no longer. A quiet spell this long
/// therefore means the stream stopped: the silence never stands in for
/// audio still to come, which would arrive on top of it and add its length
/// to a pulling speaker's delay.
const QUIET_BEFORE_SILENCE: Duration = Duration::from_millis(200);

/// A silence schedule this far behind the clock (the PC slept, the thread
/// was starved) starts again from now instead of catching up in a burst:
/// a stall that long may have run a pulling speaker dry, and silence made
/// up after that only adds to its delay.
const SILENCE_MAX_BEHIND: Duration = QUIET_BEFORE_SILENCE;

/// When the window may say this PC's sound is back after the source
/// failed: once sound comes from it, or once the reopened source has stayed
/// open for `after` without failing. Not as soon as it opens: a device that
/// opens and fails at its first read would make the window flicker; and
/// not only on sound: the driver delivers nothing while Windows plays
/// nothing, and the window would go on saying it is reconnecting.
#[derive(Clone, Copy, Debug)]
struct BackCheck {
    after: Duration,
    state: BackState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackState {
    /// Nothing to report: the source works.
    Fine,
    /// Failed, not open again yet.
    Lost,
    /// Open again since then.
    Reopened(Instant),
    /// Back: sound came, or it stayed open long enough.
    Back,
}

impl BackCheck {
    fn new(after: Duration) -> Self {
        Self { after, state: BackState::Fine }
    }

    fn lost(&mut self) {
        self.state = BackState::Lost;
    }

    fn reopened(&mut self, now: Instant) {
        if self.state == BackState::Lost {
            self.state = BackState::Reopened(now);
        }
    }

    fn sound(&mut self) {
        if matches!(self.state, BackState::Lost | BackState::Reopened(_)) {
            self.state = BackState::Back;
        }
    }

    /// Whether the sound counts as back at `now` (and the window should hear
    /// so); `Fine` once it has been told.
    fn is_back(&self, now: Instant) -> bool {
        match self.state {
            BackState::Back => true,
            BackState::Reopened(at) => now >= at + self.after,
            BackState::Fine | BackState::Lost => false,
        }
    }

    /// The window was told.
    fn told(&mut self) {
        self.state = BackState::Fine;
    }

    /// When `is_back` turns true if nothing else happens first.
    fn wake_at(&self) -> Option<Instant> {
        match self.state {
            BackState::Reopened(at) => Some(at + self.after),
            _ => None,
        }
    }
}

/// What goes out with a packet from the source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Handover {
    /// Frames of silence to send first.
    fill: usize,
    /// Frames to leave out of the packet: what would put the stream more
    /// than this packet ahead of the clock.
    over: usize,
}

/// Whose packet goes out next: the source's, or silence on a schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feed {
    /// Waiting on the source, which last delivered at `last`. The stream is
    /// `early` ahead of the clock: the part of the first packet after a
    /// pause whose time had gone out already. The silence after a stop
    /// starts that much later.
    Source { last: Instant, early: Duration },
    /// The source is quiet. The next silence packet covers the `pace`
    /// before `next` and goes out at `next`, once that time has passed, so
    /// the silence sent never runs ahead of the clock. `sent` is the time
    /// the stream has gone out up to.
    Silence { next: Instant, sent: Instant },
}

/// Frames of sound in `d` at the wire rate.
fn frames_in(d: Duration) -> usize {
    (d.as_nanos() * WIRE_SAMPLE_RATE as u128 / 1_000_000_000) as usize
}

/// How long `frames` of sound last at the wire rate.
pub(crate) fn duration_of(frames: usize) -> Duration {
    Duration::from_nanos((frames as u128 * 1_000_000_000 / WIRE_SAMPLE_RATE as u128) as u64)
}

impl Feed {
    /// At start, as if the source had just delivered: silence follows if
    /// it stays quiet.
    fn new(now: Instant) -> Self {
        Feed::Source { last: now, early: Duration::ZERO }
    }

    /// When something is due if no packet arrives first.
    fn wake_at(&self) -> Instant {
        match *self {
            Feed::Source { last, .. } => last + QUIET_BEFORE_SILENCE,
            Feed::Silence { next, .. } => next,
        }
    }

    /// A packet of `frames` came from the source: it goes out, and silence
    /// waits. After a pause, silence first fills the stretch between the
    /// end of the silence sent and the start of this packet's sound (its
    /// arrival less its length). If the stream has gone out past that start
    /// already, nothing is cut from the packet's start (its first frames
    /// are the start of a sound): the stream runs ahead of the clock by
    /// that part until the silence after the next stop, which starts that
    /// much later. It never runs more than this packet ahead: what a sound
    /// that restarts faster than its packets are long would add to that is
    /// left out of the packet ([`Handover::over`]). So the stream keeps to
    /// the clock from one pause to the next and nothing adds up.
    fn source_packet(&mut self, now: Instant, frames: usize, pace: Duration) -> Handover {
        let (handover, early) = match *self {
            Feed::Source { early, .. } => (Handover::default(), early),
            Feed::Silence { next, sent } => {
                let whole = duration_of(frames);
                let sound_starts = now.checked_sub(whole).unwrap_or(now);
                // At the rate silence goes out (one packet per pace).
                let gap = sound_starts.saturating_duration_since(next - pace);
                let fill = gap.as_nanos() * SILENCE_FRAMES as u128 / pace.as_nanos().max(1);
                let ahead = sent.saturating_duration_since(sound_starts);
                let over = frames_in(ahead.saturating_sub(whole)).min(frames);
                (Handover { fill: fill as usize, over }, ahead.saturating_sub(duration_of(over)))
            }
        };
        *self = Feed::Source { last: now, early };
        handover
    }

    /// The source says its stream stopped: silence takes over from now on,
    /// its first packet going out once its time has passed. Returns how many
    /// frames of silence go out at once (none).
    fn source_stopped(&mut self, now: Instant, pace: Duration) -> usize {
        if let Feed::Source { early, .. } = *self {
            *self = Feed::Silence { next: now + early + pace, sent: now + early };
        }
        0
    }

    /// The first frame time of the silence packet due at `now`, counting it as sent.
    fn silence_due(&mut self, now: Instant, pace: Duration) -> Option<Instant> {
        if let Feed::Source { last, early } = *self {
            if now < last + QUIET_BEFORE_SILENCE {
                return None;
            }
            // The quiet stretch is not made up: the stream is behind the
            // clock from here, whatever it was ahead.
            *self = Feed::Silence { next: last + QUIET_BEFORE_SILENCE + pace, sent: last + early };
        }
        let Feed::Silence { next, sent } = self else { return None };
        if now < *next {
            return None;
        }
        // On the schedule, not from now: a late wake-up is made up by the
        // next packets going out at once, so the silence keeps pace with
        // the clock.
        let end = if now.saturating_duration_since(*next + pace) > SILENCE_MAX_BEHIND { now } else { *next };
        *next = end + pace;
        *sent = end;
        Some(end - pace)
    }
}

#[cfg(test)]
mod feed_tests {
    use super::*;

    const PACE: Duration = Duration::from_millis(10);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// How many silence packets go out at `now` (more than one when the
    /// loop is behind its schedule).
    fn due_at(feed: &mut Feed, now: Instant) -> usize {
        let mut n = 0;
        while feed.silence_due(now, PACE).is_some() {
            n += 1;
            assert!(n < 1000, "silence without end at one instant");
        }
        n
    }

    #[test]
    fn no_silence_between_packets_of_a_running_stream() {
        // Gaps a running stream has: the driver's 2 ms, a late timer, the
        // most its ring can hold back.
        let t0 = Instant::now();
        let mut feed = Feed::new(t0);
        let mut t = t0;
        for gap in [2, 16, 50, 120, 186, 2, 190] {
            assert_eq!(due_at(&mut feed, t + ms(gap)), 0, "silence after a {gap} ms gap");
            t += ms(gap);
            feed.source_packet(t, 88, PACE);
        }
    }

    #[test]
    fn a_quiet_source_gets_silence_at_real_time() {
        let t0 = Instant::now();
        let mut feed = Feed::new(t0);
        feed.source_packet(t0, 88, PACE);
        assert_eq!(due_at(&mut feed, t0 + ms(190)), 0);
        // Ten seconds of waking up 7 ms late every time (a coarse system
        // timer): the silence still adds up to the time that passed.
        let mut published = 0;
        let mut now = t0 + ms(190);
        while now < t0 + Duration::from_secs(10) {
            now = feed.wake_at().max(now) + ms(7);
            published += due_at(&mut feed, now);
        }
        let quiet = now - t0 - QUIET_BEFORE_SILENCE;
        let expected = (quiet.as_millis() / 10) as usize;
        assert!(
            published.abs_diff(expected) <= 1,
            "{published} silence packets for {quiet:?} of quiet (expected {expected})"
        );
    }

    #[test]
    fn a_packet_ends_the_silence_at_once() {
        let t0 = Instant::now();
        let mut feed = Feed::new(t0);
        assert!(due_at(&mut feed, t0 + Duration::from_secs(1)) > 0);
        let t1 = t0 + Duration::from_secs(1) + ms(3);
        feed.source_packet(t1, 88, PACE);
        // A silence packet that was due a moment ago no longer goes out.
        assert_eq!(due_at(&mut feed, t1 + ms(5)), 0);
        assert_eq!(feed.wake_at(), t1 + QUIET_BEFORE_SILENCE);
    }

    #[test]
    fn the_first_frame_of_resumed_sound_survives_the_silence_handover() {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let mut out = Output::new(&app);
        let stop = Instant::now();
        let mut feed = Feed::new(stop);
        feed.source_stopped(stop, PACE);
        assert_eq!(due_at(&mut feed, stop + PACE), 1);
        // The only attack is at frame zero of the next 10 ms of real audio.
        let attack = [24_000i16, -12_000];
        let mut pkt = AudioPacket { flags: 0, ..AudioPacket::silence(441) };
        pkt.samples[..2].copy_from_slice(&attack);
        let at = stop + PACE + ms(1);
        out.publish_from_source(&app, &mut feed, pkt, LocalPlayback::Any, at, at, PACE);
        let sent: Vec<i16> = hub.try_iter().flat_map(|f| f.0.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect::<Vec<_>>()).collect();
        assert_eq!(sent.len() / 2, 441, "handover discards {} real frames from the attack", 441usize.saturating_sub(sent.len() / 2));
        assert_eq!(sent[..2], attack);
    }

    #[test]
    fn a_stop_from_the_source_starts_the_silence_straight_away() {
        let t0 = Instant::now();
        let mut feed = Feed::new(t0);
        feed.source_packet(t0, 88, PACE);
        let _ = feed.source_stopped(t0 + ms(1), PACE);
        // The first 10 ms of silence goes out once those 10 ms have passed.
        assert_eq!(due_at(&mut feed, t0 + ms(10)), 0);
        assert_eq!(due_at(&mut feed, t0 + ms(11)), 1);
        // A second stop while silence runs adds nothing to the schedule.
        assert_eq!(feed.source_stopped(t0 + ms(12), PACE), 0);
        assert_eq!(due_at(&mut feed, t0 + ms(21)), 1);
    }

    /// A stream as the loop feeds it: the frames that went out since the
    /// driver's stop at `t0`, silence and audio together.
    struct Sent {
        feed: Feed,
        t0: Instant,
        now: Instant,
        out: usize,
    }

    impl Sent {
        fn stopped_at(t0: Instant) -> Self {
            let mut feed = Feed::new(t0 - ms(500));
            let _ = feed.source_packet(t0 - ms(2), 88, PACE);
            let out = feed.source_stopped(t0, PACE);
            Sent { feed, t0, now: t0, out }
        }

        /// Silence goes out up to `until`, the loop waking `late` after
        /// each due time.
        fn quiet_until(&mut self, until: Instant, late: Duration) {
            loop {
                let wake = self.feed.wake_at().max(self.now) + late;
                if wake > until {
                    break;
                }
                self.now = wake;
                while self.feed.silence_due(self.now, PACE).is_some() {
                    self.out += SILENCE_FRAMES;
                }
            }
            self.now = until;
        }

        /// A packet of `frames` comes from the source at `at` and goes out
        /// behind the silence that fills the time up to it, whole unless
        /// the stream would run more than the packet ahead.
        fn packet(&mut self, at: Instant, frames: usize) {
            self.now = at;
            let Handover { fill, over } = self.feed.source_packet(at, frames, PACE);
            self.out += fill + frames - over;
        }

        /// The sound plays on, each packet of `frames` coming as its time
        /// has passed, and then the driver stops.
        fn plays_on_and_stops(&mut self, packets: usize, frames: usize) {
            for _ in 0..packets {
                self.packet(self.now + duration_of(frames), frames);
            }
            let _ = self.feed.source_stopped(self.now, PACE);
        }

        /// The frames of time since the stop at `t0`.
        fn passed(&self) -> usize {
            frames_in(self.now - self.t0)
        }
    }

    #[test]
    fn over_a_stop_and_restart_the_stream_keeps_to_the_clock() {
        for frames in [44, 88, 441, 2048] {
            for late in [0, 3, 7] {
                // The first real packet anywhere from at once to 120 ms after
                // the stop, before and after each silence packet's time.
                for step in 0..=480u64 {
                    let after = Duration::from_micros(step * 250);
                    let mut sent = Sent::stopped_at(Instant::now() + Duration::from_secs(1));
                    let t1 = sent.t0 + after;
                    sent.quiet_until(t1, ms(late));
                    sent.packet(t1, frames);
                    let (out, passed) = (sent.out, sent.passed());
                    let case = format!("{after:?}, {frames}-frame packet, {late} ms late");
                    // The first packet goes out whole (its first frames are
                    // the start of the sound): ahead by its length at most.
                    assert!(out <= passed + frames + 1, "{out} frames went out for {passed} frames of time ({case})");
                    assert!(out + frames_in(ms(1)) >= passed, "{out} frames went out for {passed} frames of time ({case})");
                    // With the next silence the stream is back on the clock.
                    sent.plays_on_and_stops(5, frames);
                    sent.quiet_until(sent.now + ms(100), ms(late));
                    let (out, passed) = (sent.out, sent.passed());
                    assert!(out <= passed + 1, "after the next silence {out} frames went out for {passed} frames of time ({case})");
                    assert!(
                        out + SILENCE_FRAMES + frames_in(ms(late + 1)) >= passed,
                        "after the next silence {out} frames went out for {passed} frames of time ({case})"
                    );
                }
            }
        }
    }

    /// Pause after pause, each sound's first packet going out whole: the
    /// stream is never ahead of the clock by more than that packet, and
    /// what it is ahead does not add up from one pause to the next.
    #[test]
    fn many_restarts_in_a_row_never_put_the_stream_further_ahead() {
        for frames in [44, 88, 441, 2048] {
            for late in [0, 3, 7] {
                let mut sent = Sent::stopped_at(Instant::now() + Duration::from_secs(1));
                // Pauses from none at all up to 120 ms: also shorter than the
                // first packet is long.
                for step in 0..=480u64 {
                    let restart = sent.now + Duration::from_micros(step * 250);
                    sent.quiet_until(restart, ms(late));
                    sent.packet(restart, frames);
                    let (out, passed) = (sent.out, sent.passed());
                    // Two frames for the rounding of the times.
                    assert!(
                        out <= passed + frames + 2,
                        "restart {step}: {out} frames went out for {passed} frames of time ({frames}-frame packets, {late} ms late)"
                    );
                    sent.plays_on_and_stops(3, frames);
                }
                let end = sent.now + QUIET_BEFORE_SILENCE;
                sent.quiet_until(end, ms(late));
                let (out, passed) = (sent.out, sent.passed());
                assert!(out <= passed + 2, "after 481 restarts {out} frames went out for {passed} frames of time ({frames}-frame packets, {late} ms late)");
            }
        }
    }

    /// A sound that restarts faster than its packets are long (a stop, a
    /// 10 ms packet a millisecond later, a stop, and so on) never puts the
    /// stream more than one packet ahead of the clock.
    #[test]
    fn restarts_faster_than_a_packet_is_long_stay_within_one_packet_ahead() {
        let mut sent = Sent::stopped_at(Instant::now() + Duration::from_secs(1));
        for restart in 1..=50 {
            sent.packet(sent.now + ms(1), 441);
            let (out, passed) = (sent.out, sent.passed());
            assert!(out <= passed + 441 + 2, "restart {restart}: {out} frames went out for {passed} frames of time");
            // The stop comes with the packet: no time passes unsent.
            let _ = sent.feed.source_stopped(sent.now, PACE);
        }
        // With the silence after the last stop the stream is on the clock.
        sent.quiet_until(sent.now + ms(100), ms(0));
        let (out, passed) = (sent.out, sent.passed());
        assert!(out <= passed + 2, "{out} frames went out for {passed} frames of time");
        assert!(out + SILENCE_FRAMES + frames_in(ms(1)) >= passed, "{out} frames went out for {passed} frames of time");
    }

    /// Sounds a little more than the quiet mark apart, with no stop between
    /// them and no silence sent yet: nothing went out in that time, so the
    /// stream is not ahead and each packet goes out whole.
    #[test]
    fn a_sound_right_after_the_quiet_mark_goes_out_whole_and_puts_nothing_ahead() {
        let t0 = Instant::now() + Duration::from_secs(1);
        let mut feed = Feed::new(t0);
        let mut at = t0;
        for _ in 0..20 {
            at += QUIET_BEFORE_SILENCE + ms(5);
            // The loop woke at the mark: no silence packet is due yet.
            assert_eq!(due_at(&mut feed, at - ms(5)), 0);
            assert_eq!(feed.source_packet(at, 441, PACE), Handover::default());
            assert_eq!(feed, Feed::Source { last: at, early: Duration::ZERO });
        }
    }

    #[test]
    fn frames_left_out_of_a_packet_are_its_quietest_not_the_start_of_its_sound() {
        // An attack in the first two frames, a quiet stretch, a loud end.
        let packet = vec![24_000i16, -12_000, 20_000, 20_000, 3, 3, 0, 0, 0, 0, 9_000, 9_000];
        let mut samples = packet.clone();
        leave_out_quietest(&mut samples, 2, 2);
        assert_eq!(samples, [24_000, -12_000, 20_000, 20_000, 3, 3, 9_000, 9_000]);
        let mut samples = packet.clone();
        leave_out_quietest(&mut samples, 2, 0);
        assert_eq!(samples, packet);
        let mut samples = packet.clone();
        leave_out_quietest(&mut samples, 2, 10);
        assert!(samples.is_empty());
    }

    #[test]
    fn after_a_quiet_spell_the_stream_never_runs_ahead_of_the_clock() {
        for step in 0..=200u64 {
            let t0 = Instant::now() + Duration::from_secs(1);
            let mut feed = Feed::new(t0);
            let _ = feed.source_packet(t0, 88, PACE);
            let t1 = t0 + QUIET_BEFORE_SILENCE + Duration::from_micros(step * 500);
            let mut out = 0;
            let mut now = t0;
            while feed.wake_at() <= t1 {
                now = feed.wake_at().max(now);
                while feed.silence_due(now, PACE).is_some() {
                    out += SILENCE_FRAMES;
                }
            }
            // The packet goes out whole.
            let handover = feed.source_packet(t1, 88, PACE);
            assert_eq!(handover.over, 0);
            let out = out + handover.fill + 88;
            let passed = frames_in(t1 - t0);
            // Short by the quiet spell before silence started, no more.
            assert!(out <= passed + 1, "{out} > {passed}");
            assert!(out + frames_in(QUIET_BEFORE_SILENCE + ms(1)) >= passed, "{out} for {passed}");
        }
    }

    #[test]
    fn a_long_stall_restarts_the_schedule_instead_of_bursting() {
        let t0 = Instant::now();
        let mut feed = Feed::new(t0);
        assert!(due_at(&mut feed, t0 + ms(250)) > 0);
        // A 30 ms hiccup is made up.
        let n = due_at(&mut feed, t0 + ms(300));
        assert!((4..=6).contains(&n), "{n} packets to make up 30 ms");
        // A stall past the quiet threshold isn't: catching that up would
        // add it to a pulling speaker's delay once its buffer ran dry.
        let n = due_at(&mut feed, t0 + ms(700));
        assert!(n <= 21, "{n} packets after a 400 ms stall");
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(due_at(&mut feed, t1), 1);
        assert_eq!(due_at(&mut feed, t1 + ms(9)), 0);
        assert_eq!(due_at(&mut feed, t1 + ms(10)), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_server::PcmFrame;
    use anyhow::anyhow;
    use crossbeam_channel::{unbounded, Receiver};
    use std::sync::atomic::AtomicBool;

    /// A source the test feeds: each read returns the test's next item and
    /// waits for it meanwhile (Windows is playing nothing); once the test
    /// drops its end, reads fail. Every read is announced on `reading`, and
    /// `open` is cleared when the source is dropped (its handles closed).
    struct Fed {
        items: Receiver<Result<AudioPacket>>,
        reading: Sender<()>,
        open: Arc<AtomicBool>,
    }

    impl AudioSource for Fed {
        fn recv_packet(&mut self) -> Result<AudioPacket> {
            let _ = self.reading.send(());
            self.items.recv().unwrap_or_else(|_| Err(anyhow!("the test closed the source")))
        }
    }

    impl Drop for Fed {
        fn drop(&mut self) {
            self.open.store(false, Ordering::SeqCst);
        }
    }

    /// The test's ends of a [`Fed`] source.
    struct Feeder {
        items: Sender<Result<AudioPacket>>,
        reads: Receiver<()>,
        open: Arc<AtomicBool>,
    }

    fn fed() -> (Feeder, Box<dyn AudioSource>) {
        let (items_tx, items) = unbounded();
        let (reading, reads) = unbounded();
        let open = Arc::new(AtomicBool::new(true));
        (
            Feeder { items: items_tx, reads, open: open.clone() },
            Box::new(Fed { items, reading, open }),
        )
    }

    /// 10 ms of sound at a level silence handling never touches.
    fn sound() -> AudioPacket {
        AudioPacket {
            samples: vec![1000; 441 * 2],
            sample_rate: WIRE_SAMPLE_RATE,
            channels: WIRE_CHANNELS,
            timestamp_qpc: 0,
            stream_position: 0,
            flags: 0,
        }
    }

    fn first_sample(frame: &PcmFrame) -> i16 {
        i16::from_le_bytes([frame.0[0], frame.0[1]])
    }

    #[test]
    fn publishing_with_no_audio_consumers_reports_no_packets_sent() {
        let app = App::for_tests();
        let mut out = Output::new(&app);
        assert_eq!(app.hub.subscriber_count(), 0);
        out.publish(&app, sound(), PacketOrigin::Source(LocalPlayback::Any, Instant::now()));
        let report = app.diagnostics_report(true, false);
        assert!(!report.lines().any(|line| line == "Packets sent: 1"),
            "the report says Packets sent: 1 with zero audio consumers");
    }

    /// *Packets sent* counts a packet only when a consumer of the stream took
    /// it, and the silence made while Windows plays nothing likewise.
    #[test]
    fn a_packet_counts_as_sent_only_when_a_consumer_takes_it() {
        let app = App::for_tests();
        let mut out = Output::new(&app);
        let counts = |app: &App| (app.packets_published(), app.idle_silence_packets.load(Ordering::Relaxed));
        let mut both = |app: &App| {
            out.publish(app, sound(), PacketOrigin::Source(LocalPlayback::Any, Instant::now()));
            out.publish(app, sound(), PacketOrigin::Idle(Instant::now()));
        };
        both(&app);
        assert_eq!(counts(&app), (0, 0), "nobody reads the stream");
        let reader = app.hub.subscribe();
        both(&app);
        assert_eq!(counts(&app), (2, 1), "one reader took the sound and the silence");
        assert_eq!(reader.try_iter().count(), 2);
        drop(reader);
        both(&app);
        assert_eq!(counts(&app), (2, 1), "the reader left");
        assert!(app.diagnostics_report(true, false).lines().any(|line| line == "Packets sent: 2"));
    }

    #[test]
    fn clock_drift_applies_all_due_frames_before_a_lower_setting_takes_effect() {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let mut out = Output::new(&app);
        let mut one_second = |ppm| {
            app.set_rate_fudge_ppm(ppm);
            let mut frames = 0usize;
            for _ in 0..100 {
                out.publish(&app, sound(), PacketOrigin::Source(LocalPlayback::Any, Instant::now()));
                frames += hub.try_recv().unwrap().0.len() / 4;
            }
            frames
        };
        let high = one_second(10_000);
        let low = one_second(20);
        // Allow one fractional frame at either boundary.
        assert!(high.abs_diff(44_541) <= 1 && (44_100..=44_101).contains(&low),
            "one second at +10000 ppm delivered {high} frames, the next at +20 ppm delivered {low}");
    }

    /// Every whole frame the correction owes a packet goes into that
    /// packet, whichever way the correction runs and however the packets
    /// are cut: less than one frame is ever left to carry on.
    #[test]
    fn a_clock_drift_correction_is_never_a_whole_frame_behind() {
        for ppm in [10_000, 2_500, 20, -20, -2_500, -10_000] {
            for frames in [88usize, 441, 2048] {
                let app = App::for_tests();
                let hub = app.hub.subscribe();
                let mut out = Output::new(&app);
                app.set_rate_fudge_ppm(ppm);
                let (mut taken, mut sent) = (0usize, 0usize);
                for _ in 0..200 {
                    let pkt = AudioPacket { samples: vec![1000; frames * 2], ..sound() };
                    out.publish(&app, pkt, PacketOrigin::Source(LocalPlayback::Any, Instant::now()));
                    taken += frames;
                    sent += hub.try_recv().unwrap().0.len() / 4;
                    let owed = taken as f64 * f64::from(ppm) * 1e-6;
                    let applied = sent as f64 - taken as f64;
                    assert!(
                        (owed - applied).abs() < 1.0 + 1e-6,
                        "{ppm} ppm in {frames}-frame packets: {applied} frames applied of {owed:.2} owed after {taken} frames"
                    );
                }
            }
        }
    }

    const PATIENCE: Duration = Duration::from_secs(5);

    fn next_frame(hub: &Receiver<PcmFrame>, what: &str) -> PcmFrame {
        hub.recv_timeout(PATIENCE).unwrap_or_else(|_| panic!("no frame within {PATIENCE:?}: {what}"))
    }

    /// Frames until one carries the test's sound.
    fn wait_for_sound(hub: &Receiver<PcmFrame>) {
        let end = Instant::now() + PATIENCE;
        while Instant::now() < end {
            if first_sample(&next_frame(hub, "sound")) == 1000 {
                return;
            }
        }
        panic!("no sound within {PATIENCE:?}");
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let end = Instant::now() + PATIENCE;
        while !cond() {
            assert!(Instant::now() < end, "not within {PATIENCE:?}: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Reopening never works: the device stays gone.
    fn gone() -> Reopen {
        Box::new(|| Err(anyhow!("no such device")))
    }

    const A_MILLISECOND_APART: &[Duration] = &[Duration::from_millis(1)];
    const FAST: Timing = Timing { reopen_delays: A_MILLISECOND_APART, back_after: Duration::from_millis(30) };

    /// Run the loop on a thread, with reopen attempts a millisecond apart;
    /// the receiver hears when it returns.
    fn start(app: &Arc<App>, source: Box<dyn AudioSource>, reopen: Reopen) -> Receiver<()> {
        let (done_tx, done) = unbounded();
        let app = app.clone();
        std::thread::spawn(move || {
            let _ = run_with(app, source, reopen, &FAST);
            let _ = done_tx.send(());
        });
        done
    }

    /// The source delivers sound, then nothing: Windows stopped playing
    /// without the driver's stop reaching the loop, or (WASAPI) nothing
    /// plays. `late_stop`: the driver's StreamStop event arrives once the
    /// loop is already waiting.
    fn quiet_source_gets_silence(late_stop: bool) {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let (feeder, source) = fed();
        let _done = start(&app, source, gone());
        for _ in 0..3 {
            feeder.items.send(Ok(sound())).unwrap();
            assert_eq!(first_sample(&next_frame(&hub, "sound")), 1000);
        }
        if late_stop {
            app.stream_active.store(false, Ordering::Release);
        }
        for _ in 0..20 {
            let f = next_frame(&hub, "silence while the source is quiet");
            assert!(first_sample(&f).abs() <= 4, "expected silence, got {}", first_sample(&f));
        }
        // And the next sound ends it.
        feeder.items.send(Ok(sound())).unwrap();
        wait_for_sound(&hub);
        app.request_shutdown();
    }

    #[test]
    fn silence_goes_out_while_windows_plays_nothing() {
        quiet_source_gets_silence(false);
    }

    /// A speaker that connects before anything has played on the PC gets a
    /// stream from the start (silence, at the pace of the clock), so it
    /// keeps its fetch open and a delay change applies to it at once.
    #[test]
    fn a_speaker_connected_before_anything_plays_gets_silence() {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let (feeder, source) = fed();
        let _done = start(&app, source, gone());
        for _ in 0..20 {
            let f = next_frame(&hub, "silence before the first play");
            assert_eq!(f.0.len(), SILENCE_FRAMES * 4);
            assert!(first_sample(&f).abs() <= 4, "expected silence, got {}", first_sample(&f));
        }
        // The first sound takes over.
        feeder.items.send(Ok(sound())).unwrap();
        wait_for_sound(&hub);
        app.request_shutdown();
    }

    #[test]
    fn silence_goes_out_after_a_stop_the_loop_learns_late() {
        quiet_source_gets_silence(true);
    }

    #[test]
    fn the_loop_ends_at_shutdown_while_the_source_waits() {
        let app = App::for_tests();
        let (feeder, source) = fed();
        let done = start(&app, source, gone());
        feeder.reads.recv_timeout(PATIENCE).expect("the loop never read");
        app.request_shutdown();
        assert!(done.recv_timeout(PATIENCE).is_ok(), "still running {PATIENCE:?} after shutdown");
    }

    #[test]
    fn a_failing_source_leaves_the_speaker_with_silence_not_nothing() {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let (feeder, source) = fed();
        let _done = start(&app, source, gone());
        feeder.items.send(Ok(sound())).unwrap();
        next_frame(&hub, "sound");
        feeder.items.send(Err(anyhow!("WinError 995"))).unwrap();
        for _ in 0..20 {
            next_frame(&hub, "silence after the source failed");
        }
        assert!(app.sound_input_lost(), "the window isn't told");
        app.request_shutdown();
    }

    #[test]
    fn the_selected_sine_source_reaches_the_stream_in_both_modes() {
        for some in [false, true] {
            let app = App::for_tests();
            app.user_config.lock().unwrap().only_some_apps = some;
            let hub = app.hub.subscribe();
            let audio = app.clone();
            let open = || -> Result<Box<dyn AudioSource>> { Ok(Box::new(crate::sine_source::SineSource::new())) };
            let worker = std::thread::spawn(move || run(audio, open().unwrap(), Box::new(open)).unwrap());
            let until = Instant::now() + PATIENCE;
            let mut heard = false;
            while let Ok(frame) = hub.recv_deadline(until) {
                let left: Vec<_> = frame.0.chunks_exact(4).map(|lr| i16::from_le_bytes([lr[0], lr[1]])).collect();
                let rising = left.windows(2).filter(|s| s[0] <= 0 && s[1] > 0).count();
                if left.len() == 441 && (4..=5).contains(&rising) && left.iter().any(|s| *s > 8_000) {
                    heard = true;
                    break;
                }
            }
            app.request_shutdown();
            worker.join().unwrap();
            assert!(heard, "expected the 440 Hz source, chosen apps: {some}");
        }
    }

    struct Following(Box<dyn AudioSource>, crate::audio_source::LoopbackEndpoint);

    impl AudioSource for Following {
        fn recv_packet(&mut self) -> Result<AudioPacket> { self.0.recv_packet() }
        fn needs_reopen(&self) -> bool { self.1.changed() }
        fn local_playback(&self) -> LocalPlayback { self.1.local_playback() }
    }

    #[test]
    fn only_chosen_apps_silence_default_loopback_but_keep_named_capture() {
        use crate::audio_source::LoopbackEndpoint;
        use crate::platform::fake::FakePlatform;
        let windows = FakePlatform::new();
        let ours = LoopbackEndpoint::new(windows.clone()).local_playback();
        windows.set_our_output_present(false);
        let default = LoopbackEndpoint::new(windows.clone()).local_playback();
        let named = LocalPlayback::for_named_output(&*windows, "Speakers (Realtek Audio)");
        let unlisted = LocalPlayback::for_named_output(&*windows, "Another endpoint");
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let mut out = Output::new(&app);
        for some in [false, true, false] {
            app.user_config.lock().unwrap().only_some_apps = some;
            for (source, muted) in [(&default, some), (&ours, false), (&named, false), (&unlisted, false)] {
                out.publish(&app, sound(), PacketOrigin::Source(source.clone(), Instant::now()));
                let frame = next_frame(&hub, "captured packet");
                assert_eq!(frame.0.len(), 441 * 4);
                for sample in frame.0.chunks_exact(2) {
                    let value = i16::from_le_bytes([sample[0], sample[1]]);
                    if muted { assert!(value.abs() <= 4, "default loopback published {value}"); }
                    else { assert_eq!(value, 1000); }
                }
            }
        }
    }

    #[test]
    fn fallback_packets_cannot_play_back_on_the_captured_speakers() {
        use crate::platform::fake::{FakePlatform, Passed};
        use crate::platform::Outputs;
        // The pass-through is still open when the reader falls back to the PC.
        let windows = FakePlatform::new();
        let capture = FakePlatform::new();
        let app = App::for_tests();
        let _engine = crate::engine::Engine::start(app.clone(), windows.platform()).unwrap();
        let hub = app.hub.subscribe();
        wait_until("pass-through open", || windows.passing_to().is_some());
        let (opened, next) = unbounded::<Box<dyn AudioSource>>();
        let make_source = || {
            let (input, source) = fed();
            let endpoint = crate::audio_source::LoopbackEndpoint::new(capture.clone());
            (input, Box::new(Following(source, endpoint)) as Box<dyn AudioSource>)
        };
        let (mut input, source) = make_source();
        let done = start(&app, source, Box::new(move || Ok(next.recv()?)));
        for some in [false, true] {
            app.user_config.lock().unwrap().only_some_apps = some;
            for ours in [true, false] {
                if capture.our_output().is_some() != ours {
                    capture.set_our_output_present(ours);
                    let (new_input, source) = make_source();
                    opened.send(source).unwrap();
                    input.items.send(Ok(sound())).unwrap();
                    input = new_input;
                }
                input.reads.recv_timeout(PATIENCE).unwrap();
                let writes = || windows.passed().iter().filter(|p| matches!(p, Passed::Wrote { .. })).count();
                let before = writes();
                input.items.send(Ok(sound())).unwrap();
                if some && !ours {
                    let frame = next_frame(&hub, "silence from default loopback");
                    assert!(frame.0.chunks_exact(2).all(|s| i16::from_le_bytes([s[0], s[1]]).abs() <= 4));
                } else {
                    wait_for_sound(&hub);
                }
                assert_eq!(writes() - before, usize::from(ours), "some apps: {some}, app output: {ours}");
                input.reads.recv_timeout(PATIENCE).unwrap();
            }
        }
        app.request_shutdown();
        drop(input);
        done.recv_timeout(PATIENCE).unwrap();
    }

    #[test]
    fn capture_follows_a_new_default_even_while_the_old_device_keeps_delivering() {
        use crate::platform::fake::{FakePlatform, HEADPHONES, SPEAKERS};
        let windows = FakePlatform::new();
        windows.set_our_output_present(false);
        windows.choose_in_windows(HEADPHONES);
        let (old, source) = fed();
        let (new, next) = fed();
        let source = Box::new(Following(source, crate::audio_source::LoopbackEndpoint::new(windows.clone())));
        let mut next = Some(next);
        let app = App::for_tests();
        let reader_app = app.clone();
        let (tx, rx) = bounded(READER_QUEUE);
        let reader = std::thread::spawn(move || {
            read_source(&reader_app, source, Box::new(move || Ok(next.take().unwrap())), A_MILLISECOND_APART, &tx)
        });
        old.reads.recv_timeout(PATIENCE).unwrap();
        windows.choose_in_windows(SPEAKERS);
        old.items.send(Ok(sound())).unwrap();
        new.reads.recv_timeout(PATIENCE).unwrap();
        assert!(rx.is_empty());
        new.items.send(Ok(sound())).unwrap();
        assert!(matches!(rx.recv_timeout(PATIENCE), Ok(FromReader::Packet(_, _, _))));
        app.request_shutdown();
        drop(new);
        reader.join().unwrap();
    }

    #[test]
    fn a_source_that_fails_as_soon_as_it_opens_waits_longer_each_time() {
        let app = App::for_tests();
        let (first, source) = fed();
        first.items.send(Err(anyhow!("WinError 995"))).unwrap();
        // Every reopened source fails at its first read, before any audio.
        let reopen: Reopen = Box::new(|| {
            let (feeder, source) = fed();
            feeder.items.send(Err(anyhow!("WinError 995"))).unwrap();
            Ok(source)
        });
        const SCHEDULE: &[Duration] =
            &[Duration::from_millis(1), Duration::from_millis(60), Duration::from_millis(120)];
        let (tx, rx) = bounded(READER_QUEUE);
        let reader = {
            let app = app.clone();
            std::thread::spawn(move || read_source(&app, source, reopen, SCHEDULE, &tx))
        };
        let mut lost_at = Vec::new();
        while lost_at.len() < 4 {
            if let FromReader::Lost(_) = rx.recv_timeout(PATIENCE).expect("the reader went quiet") {
                lost_at.push(Instant::now());
            }
        }
        app.request_shutdown();
        drop(rx);
        reader.join().unwrap();
        // Between losses the reader waited the schedule's next delay, not
        // its first one again.
        let gaps: Vec<Duration> = lost_at.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[1] >= SCHEDULE[1], "second wait {:?}", gaps[1]);
        assert!(gaps[2] >= SCHEDULE[2], "third wait {:?}", gaps[2]);
    }

    #[test]
    fn a_stalled_loop_leaves_the_sound_with_the_driver() {
        // Ten packets ready, and nobody taking them: the reader may hold one,
        // as the single thread did, and the rest stays where the driver keeps
        // it (dropping its oldest), not in a queue that would deliver it late.
        let app = App::for_tests();
        let (feeder, source) = fed();
        for _ in 0..10 {
            feeder.items.send(Ok(sound())).unwrap();
        }
        let (tx, rx) = bounded(READER_QUEUE);
        let reader = {
            let app = app.clone();
            std::thread::spawn(move || read_source(&app, source, gone(), A_MILLISECOND_APART, &tx))
        };
        feeder.reads.recv_timeout(PATIENCE).expect("never read");
        std::thread::sleep(Duration::from_millis(100));
        assert!(feeder.reads.try_recv().is_err(), "read ahead of a loop that took nothing");
        // Taking one lets exactly one more read happen.
        assert!(matches!(rx.recv_timeout(PATIENCE), Ok(FromReader::Packet(_, _, _))));
        feeder.reads.recv_timeout(PATIENCE).expect("no read after the hand-over");
        app.request_shutdown();
        drop(rx);
        drop(feeder);
        reader.join().unwrap();
    }

    #[test]
    fn the_window_hears_the_sound_is_back_once_it_is() {
        let t0 = Instant::now();
        let after = Duration::from_millis(100);
        let mut back = BackCheck::new(after);
        back.lost();
        back.reopened(t0);
        // Opened, but neither sound nor time yet.
        assert!(!back.is_back(t0 + after / 2));
        // Sound: back at once.
        let mut sounding = back;
        sounding.sound();
        assert!(sounding.is_back(t0));
        // Open and failing at once, again and again: never back.
        let mut failing = back;
        failing.lost();
        failing.reopened(t0 + after / 2);
        failing.lost();
        assert!(!failing.is_back(t0 + after * 10));
        // Open and simply quiet (Windows plays nothing): back after a while.
        assert!(back.is_back(t0 + after));
        assert_eq!(back.wake_at(), Some(t0 + after));
    }

    #[test]
    fn a_device_that_stays_gone_is_tried_a_few_times_a_minute() {
        let mut elapsed = Duration::ZERO;
        let mut attempts = 0;
        for i in 0.. {
            elapsed += REOPEN_DELAYS[i.min(REOPEN_DELAYS.len() - 1)];
            if elapsed > Duration::from_secs(60) {
                break;
            }
            attempts += 1;
        }
        assert!(REOPEN_DELAYS[0] <= Duration::from_secs(2), "the first retry waits too long");
        assert!((4..=10).contains(&attempts), "{attempts} attempts in the first minute");
        assert!(*REOPEN_DELAYS.last().unwrap() <= Duration::from_secs(30), "a returning device is found late");
    }

    #[test]
    fn a_removal_notice_releases_every_driver_file_and_capture_resumes() {
        use crate::driver_removal::{DeviceFiles, Notice, Phase};
        use std::sync::Mutex;

        for resume in [Notice::Arrived, Notice::QueryFailed, Notice::Removed] {
            let app = App::for_tests();
            let hub = app.hub.subscribe();
            let (first, source) = fed();
            let (second, next) = fed();
            let (new_events, event_messages) = unbounded();
            let (new_volume, volume_messages) = unbounded();
            let (opened, reopened) = unbounded();
            let mut next = Some((next, second.items, new_events, new_volume));
            let mut files = DeviceFiles::new();
            let audio = files.insert(first.items).unwrap();
            let (events, event_reader) = unbounded();
            files.insert(events).unwrap();
            let (volume, volume_reader) = unbounded();
            files.insert(volume).unwrap();
            let files = Arc::new(Mutex::new(files));
            let retry = files.clone();
            let done = start(&app, source, Box::new(move || {
                if retry.lock().unwrap().phase != Phase::Reopen {
                    return Err(anyhow!("device removal is pending"));
                }
                let (source, sound, events, volume) = next.take().expect("one new connection");
                let mut new_files = DeviceFiles::new();
                let ids = [sound, events, volume].map(|file| new_files.insert(file).unwrap());
                opened.send((new_files, ids)).unwrap();
                Ok(source)
            }));
            files.lock().unwrap().get(audio).unwrap().send(Ok(sound())).unwrap();
            wait_for_sound(&hub);

            assert_eq!(files.lock().unwrap().open_files(), 3);
            files.lock().unwrap().notice(Notice::QueryRemove);
            assert_eq!(files.lock().unwrap().open_files(), 0, "every file is let go of at once");
            assert!(event_reader.recv_timeout(PATIENCE).unwrap_err().is_disconnected());
            assert!(volume_reader.recv_timeout(PATIENCE).unwrap_err().is_disconnected());
            assert!(files.lock().unwrap().get(audio).is_err());
            wait_until("the pending read ended", || app.sound_input_lost());
            files.lock().unwrap().notice(resume);
            let (mut new_files, [audio, events, volume]) = reopened.recv_timeout(PATIENCE).expect("the new device was opened");
            new_files.get(audio).unwrap().send(Ok(sound())).unwrap();
            wait_for_sound(&hub);
            wait_until("sound is back", || !app.sound_input_lost());
            new_files.get(events).unwrap().send(Ok(sound())).unwrap();
            assert!(event_messages.recv_timeout(PATIENCE).unwrap().is_ok());
            new_files.get(volume).unwrap().send(Ok(sound())).unwrap();
            assert!(volume_messages.recv_timeout(PATIENCE).unwrap().is_ok());
            app.request_shutdown();
            new_files.close(audio);
            done.recv_timeout(PATIENCE).expect("capture stopped");
        }
    }

    #[test]
    fn a_failed_source_is_opened_again_once_the_old_one_is_closed() {
        let app = App::for_tests();
        let hub = app.hub.subscribe();
        let (first, source) = fed();
        let (second, second_source) = fed();
        let first_open = first.open.clone();
        let (attempts_tx, attempts) = unbounded();
        let (back_tx, back) = unbounded::<()>();
        let mut second_source = Some(second_source);
        let mut failures_left = 2;
        // Fails twice, then opens once the test lets the device come back.
        let reopen: Reopen = Box::new(move || {
            let _ = attempts_tx.send(first_open.load(Ordering::SeqCst));
            if failures_left > 0 {
                failures_left -= 1;
                return Err(anyhow!("not back yet"));
            }
            let _ = back.recv();
            Ok(second_source.take().expect("opened once"))
        });
        let _done = start(&app, source, reopen);
        first.items.send(Ok(sound())).unwrap();
        wait_for_sound(&hub);

        first.items.send(Err(anyhow!("WinError 995"))).unwrap();
        for attempt in 1..=3 {
            let first_still_open = attempts.recv_timeout(PATIENCE).expect("no attempt to open it again");
            assert!(!first_still_open, "attempt {attempt} while the failed source was still open");
        }
        wait_until("the window hears the sound is lost", || app.sound_input_lost());
        next_frame(&hub, "silence while the device is away");
        back_tx.send(()).unwrap();
        second.reads.recv_timeout(PATIENCE).expect("the reopened source is never read");
        wait_until("the window hears the sound is back", || !app.sound_input_lost());
        second.items.send(Ok(sound())).unwrap();
        wait_for_sound(&hub);
        app.request_shutdown();
    }
}
