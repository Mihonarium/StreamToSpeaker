//! Bidirectional volume sync between the Windows endpoint slider and the
//! speaker, with echo suppression so a change made on one side doesn't
//! bounce back from the other.
//!
//! Both sides speak the same linear `0..=100` scale:
//!
//!  * Windows: our driver exposes a hardware volume node advertising a
//!    −96..0 dB range (`KSPROPERTY_AUDIO_VOLUMELEVEL`). For a hardware
//!    volume node Windows maps the slider **linearly across that dB
//!    range** — slider 50 % lands on −48 dB, the midpoint, *not* on the
//!    perceptual ("audio-tapered") curve that `IAudioEndpointVolume`'s
//!    scalar methods use. So we receive the dB over the IOCTL and convert
//!    it back to a percent **linearly**; that recovers the slider
//!    position 1:1.
//!  * Speaker (Sonos/UPnP): the `RenderingControl` `Volume` is already a
//!    `0..=100` value matching the speaker's own UI slider.
//!
//! Earlier this used a logarithmic `100 * 10^(mb/5000)` conversion, on
//! the assumption that Windows applied a perceptual taper to the dB. It
//! doesn't (for a hardware node), so that double-counted the curve and
//! made e.g. a 50 % slider show as ~11 % on the speaker. The mapping is
//! plain linear.

use log::debug;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The part of the level that still has to be enforced in the PCM sent to a receiver.
#[derive(Debug, Default)]
pub struct ReceiverAudio {
    delivered: AtomicBool,
    settings: Mutex<SampleSettings>,
    airplay: bool,
}

#[derive(Debug, Default)]
struct SampleSettings {
    limit: Option<u32>,
    reported: Option<u32>,
    refused: Option<u32>,
    muted: bool,
    awaiting_mute: bool,
    /// The receiver took a mute itself, and the unmute asked of it since has
    /// no answer yet: until it takes that too, it is still muted.
    awaiting_unmute: bool,
}

impl ReceiverAudio {
    pub(crate) fn new(limit: Option<u32>, airplay: bool) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { delivered: AtomicBool::new(false), settings: Mutex::new(SampleSettings { limit, ..Default::default() }), airplay })
    }

    pub(crate) fn delivered(&self) { self.delivered.store(true, Ordering::Release); }
    pub(crate) fn has_delivered(&self) -> bool { self.delivered.load(Ordering::Acquire) }

    pub(crate) fn ceiling(&self) -> u32 { self.settings.lock().unwrap().limit.unwrap_or(100) }

    pub(crate) fn limit(&self, limit: Option<u32>) { self.settings.lock().unwrap().limit = limit; }
    pub(crate) fn mute(&self, muted: bool) {
        let mut s = self.settings.lock().unwrap();
        if s.muted != muted {
            // A mute the receiver never took was only kept here, and ends
            // here. One it took ends when it takes the unmute.
            s.awaiting_unmute = !muted && !s.awaiting_mute;
            s.muted = muted;
            s.awaiting_mute = muted;
        }
    }

    pub(crate) fn mute_accepted(&self) {
        let mut s = self.settings.lock().unwrap();
        s.awaiting_mute = false;
        // It took the mute after the unmute was asked for here.
        if !s.muted { s.awaiting_unmute = true; }
    }

    /// The receiver answered an unmute. One that took the mute itself and
    /// refuses the unmute is still muted: the mute stands again, as on the
    /// receiver's own report. Nothing is silenced here for it: the receiver
    /// is silent itself. Whether the mute stands again.
    pub(crate) fn unmute_answered(&self, accepted: bool) -> bool {
        let mut s = self.settings.lock().unwrap();
        let still_muted = std::mem::take(&mut s.awaiting_unmute) && !accepted && !s.muted;
        if still_muted { s.muted = true; }
        still_muted
    }

    pub(crate) fn require_local_mute(&self) {
        let mut s = self.settings.lock().unwrap();
        s.awaiting_mute = s.muted;
    }

    pub(crate) fn muted(&self) -> bool { self.settings.lock().unwrap().muted }
    pub(crate) fn local_mute(&self) -> bool { self.settings.lock().unwrap().awaiting_mute }

    pub(crate) fn reported_mute(&self, muted: bool) -> bool {
        let mut s = self.settings.lock().unwrap();
        // Its own word is newer than any answer still on its way.
        s.awaiting_unmute = false;
        if muted { s.awaiting_mute = false; }
        if !s.awaiting_mute { s.muted = muted; }
        s.muted
    }

    pub(crate) fn reported(&self, level: u32) {
        let mut s = self.settings.lock().unwrap();
        s.reported = Some(level);
        if s.refused.is_some_and(|wanted| level <= wanted) { s.refused = None; }
    }

    pub(crate) fn awaiting_level_report(&self) {
        let mut s = self.settings.lock().unwrap();
        s.reported = None;
        s.refused = None;
    }

    pub(crate) fn write_result(&self, level: u32, accepted: bool) {
        let mut s = self.settings.lock().unwrap();
        s.refused = (!accepted).then_some(level);
        s.reported = accepted.then_some(level);
    }

    fn gain(&self) -> f32 {
        let s = self.settings.lock().unwrap();
        if s.awaiting_mute { return 0.0; }
        let cap = s.limit.filter(|l| s.reported.unwrap_or(100) > *l).unwrap_or(100);
        let level = cap.min(s.refused.unwrap_or(100));
        match level {
            0 => 0.0,
            100.. => 1.0,
            n if self.airplay => 10f32.powf(crate::airplay::session::volume_pct_to_raop_db(n) / 20.0),
            n => (n as f32 / 100.0).powi(3),
        }
    }

    pub(crate) fn apply(&self, samples: &mut [i16]) {
        let gain = self.gain();
        if gain < 1.0 {
            for sample in samples { *sample = (f32::from(*sample) * gain).round() as i16; }
        }
    }

    pub(crate) fn apply_le(&self, pcm: &mut [u8]) {
        let gain = self.gain();
        if gain < 1.0 {
            for pair in pcm.chunks_exact_mut(2) {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                pair.copy_from_slice(&((f32::from(sample) * gain).round() as i16).to_le_bytes());
            }
        }
    }
}

/// How long the speaker's reports of levels we sent are taken for echoes,
/// counted from the last level queued or the last send to the speaker
/// starting or finishing. UPnP RenderingControl events are moderated (the
/// service sends one LastChange per 0.2 s at most), so a report can
/// trail the change by that much plus delivery, and during a drag it
/// names a level from earlier in the drag rather than the latest.
const SPEAKER_ECHO_WINDOW: Duration = Duration::from_secs(1);

/// Same for levels we set on the Windows slider, which the driver
/// reports back at once.
const WINDOWS_ECHO_WINDOW: Duration = Duration::from_millis(250);

/// Bottom of the dB range our driver's volume node advertises, in
/// millibels. MUST match `STREAM_TO_SPEAKER_VOLUME_MIN_MILLIBELS` in
/// `driver/driver.h` (−9600 = −96 dB) — Windows maps the slider linearly
/// across `[VOLUME_MIN_MILLIBELS, 0]`, so this is the 0 % anchor.
const VOLUME_MIN_MILLIBELS: i32 = -9600;

pub struct VolumeSync {
    inner: Mutex<Inner>,
    /// Last known mute state of the shared endpoint, from either side.
    muted: AtomicBool,
}

#[derive(Debug, Default)]
struct Inner {
    /// The levels being sent to the speaker, so its reports of them are
    /// not taken for changes made on the speaker.
    to_speaker: SpeakerRun,
    /// Levels recently pushed to the Windows slider, so the driver-event
    /// echoes of every one of them are dropped, not only the latest.
    sent_to_windows: SentLevels,
    /// Most recent committed level, for dedup and for the GUI slider.
    last_level: Option<u32>,
    /// A level was queued for the speaker since it was bound.
    level_set_since_bound: bool,
}

/// Levels pushed to the Windows slider in the current run of pushes,
/// oldest first, each once (so never more than 101). A run lasts while
/// pushes keep coming within the echo window of each other.
#[derive(Debug, Default)]
struct SentLevels {
    levels: Vec<u32>,
    last_push: Option<Instant>,
}

impl SentLevels {
    fn live(&self, window: Duration, now: Instant) -> bool {
        self.last_push.is_some_and(|t| now.saturating_duration_since(t) < window)
    }

    /// `level` was pushed. Starts a new run if the last one is over.
    fn remember(&mut self, level: u32, window: Duration, now: Instant) {
        if !self.live(window, now) {
            self.levels.clear();
        }
        self.levels.retain(|&l| l != level);
        self.levels.push(level);
        self.last_push = Some(now);
    }

    /// Was `level` pushed in a run that is still going?
    fn sent_within(&self, level: u32, window: Duration, now: Instant) -> bool {
        self.live(window, now) && self.levels.contains(&level)
    }
}

/// The current run of volume sends to the speaker. A run lasts while a
/// send is under way, and for [`SPEAKER_ECHO_WINDOW`] after a level was
/// last queued or a send last started or finished — behind a slow
/// speaker that is well after the drag that queued them. While it lasts,
/// a report naming a level that was sent in it is the speaker catching
/// up, not a change made on the speaker. The latest such report is kept:
/// when the run ends it tells where the speaker ended up, which is not
/// always the newest level (a speaker that caps its volume, or a change
/// on the speaker that happens to land on a level of the drag).
#[derive(Debug, Default)]
struct SpeakerRun {
    /// Levels whose send started in this run, each once. Levels that
    /// were queued but replaced by a newer one before going out are not
    /// here: the speaker never heard of them.
    sent: Vec<u32>,
    in_flight: bool,
    last_activity: Option<Instant>,
    /// The speaker's latest report that named a level of this run.
    last_echo: Option<u32>,
}

impl SpeakerRun {
    fn live(&self, now: Instant) -> bool {
        self.in_flight || self.last_activity.is_some_and(|t| now.saturating_duration_since(t) < SPEAKER_ECHO_WINDOW)
    }

    /// How long until the run ends, if it is still going.
    fn ends_in(&self, now: Instant) -> Option<Duration> {
        if self.in_flight {
            return Some(SPEAKER_ECHO_WINDOW);
        }
        let since = now.saturating_duration_since(self.last_activity?);
        SPEAKER_ECHO_WINDOW.checked_sub(since).filter(|left| !left.is_zero())
    }

    /// A level was queued: keep the run going, or start a new one.
    fn touch(&mut self, now: Instant) {
        if !self.live(now) {
            *self = SpeakerRun::default();
        }
        self.last_activity = Some(now);
    }

    fn start(&mut self, level: u32, now: Instant) {
        self.touch(now);
        if !self.sent.contains(&level) {
            self.sent.push(level);
        }
        self.in_flight = true;
    }

    /// The send under way finished. Ignored when the run was cleared
    /// meanwhile: that send went to a speaker that is no longer bound.
    fn done(&mut self, now: Instant) {
        if self.in_flight {
            self.in_flight = false;
            self.last_activity = Some(now);
        }
    }
}

impl VolumeSync {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            muted: AtomicBool::new(false),
        }
    }

    /// The Windows slider moved (reported via the driver event). `level`
    /// is `0..=100`. Returns the level to queue for the speaker, or
    /// `None` if it's an echo / no change.
    pub fn driver_changed(&self, level: u32) -> Option<u32> {
        self.driver_changed_at(level, Instant::now())
    }

    fn driver_changed_at(&self, level: u32, now: Instant) -> Option<u32> {
        let level = level.min(100);
        {
            let mut inner = self.inner.lock().unwrap();
            // If we *just* set this on the Windows slider (from a speaker
            // change), this is the echo — drop it.
            if inner.sent_to_windows.sent_within(level, WINDOWS_ECHO_WINDOW, now) {
                debug!("ignoring windows echo: level={}", level);
                return None;
            }
            if Some(level) == inner.last_level {
                return None;
            }
            inner.to_speaker.touch(now);
            inner.level_set_since_bound = true;
            inner.last_level = Some(level);
        }
        Some(level)
    }

    /// The speaker reported a new volume (`0..=100`, via GENA NOTIFY).
    /// Returns the level to set on the Windows slider, or `None` if it's
    /// an echo / no change.
    pub fn sonos_changed(&self, level: u32) -> Option<u32> {
        self.sonos_changed_at(level, Instant::now())
    }

    fn sonos_changed_at(&self, level: u32, now: Instant) -> Option<u32> {
        let level = level.min(100);
        {
            let mut inner = self.inner.lock().unwrap();
            let run = &mut inner.to_speaker;
            if run.live(now) {
                // A level sent in this run, even one we have since moved
                // past: most likely the speaker catching up. Where it ends
                // up is settled when the run ends.
                if run.sent.contains(&level) {
                    debug!("ignoring speaker echo: level={}", level);
                    run.last_echo = Some(level);
                    return None;
                }
                // A level we never sent: the speaker's own doing.
                run.last_echo = None;
            } else {
                // Newer than anything the run kept.
                *run = SpeakerRun::default();
            }
            if Some(level) == inner.last_level {
                return None;
            }
            inner.sent_to_windows.remember(level, WINDOWS_ECHO_WINDOW, now);
            inner.last_level = Some(level);
        }
        Some(level)
    }

    /// The window's own volume slider set `level` (`0..=100`), which is
    /// queued for the speaker. Returns whether the level changed, in which
    /// case the caller sets the Windows slider to it too. Its echoes from
    /// both sides are dropped like those of the other paths.
    pub fn window_changed(&self, level: u32) -> bool {
        self.window_changed_at(level, Instant::now())
    }

    fn window_changed_at(&self, level: u32, now: Instant) -> bool {
        let level = level.min(100);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.to_speaker.touch(now);
            inner.level_set_since_bound = true;
            if Some(level) == inner.last_level {
                return false;
            }
            inner.sent_to_windows.remember(level, WINDOWS_ECHO_WINDOW, now);
            inner.last_level = Some(level);
        }
        true
    }

    /// The volume thread is sending `level` to the speaker; reports of it
    /// can come from now on.
    pub fn speaker_send_start(&self, level: u32) {
        self.speaker_send_start_at(level, Instant::now());
    }

    fn speaker_send_start_at(&self, level: u32, now: Instant) {
        self.inner.lock().unwrap().to_speaker.start(level.min(100), now);
    }

    /// The send started last finished, successfully or not. The speaker's
    /// report of it comes around then, which behind a slow speaker is well
    /// after it was queued.
    pub fn speaker_send_done(&self) {
        self.speaker_send_done_at(Instant::now());
    }

    fn speaker_send_done_at(&self, now: Instant) {
        self.inner.lock().unwrap().to_speaker.done(now);
    }

    /// How long until the current run of sends to the speaker ends;
    /// `None` once it has, when [`Self::speaker_settle`] is due.
    pub fn speaker_run_ends_in(&self) -> Option<Duration> {
        self.inner.lock().unwrap().to_speaker.ends_in(Instant::now())
    }

    /// The run of sends to the speaker is over: if the speaker's last
    /// report (a UPnP event; no other protocol's reports reach this)
    /// named a level other than ours, that is where it ended up.
    /// Returns that level, now the current one, to set on the Windows
    /// slider; `None` when the speaker agrees or nothing is known.
    pub fn speaker_settle(&self) -> Option<u32> {
        self.speaker_settle_at(Instant::now())
    }

    fn speaker_settle_at(&self, now: Instant) -> Option<u32> {
        let level = {
            let mut inner = self.inner.lock().unwrap();
            if inner.to_speaker.live(now) {
                return None;
            }
            let reported = std::mem::take(&mut inner.to_speaker).last_echo?;
            if Some(reported) == inner.last_level {
                return None;
            }
            inner.sent_to_windows.remember(reported, WINDOWS_ECHO_WINDOW, now);
            inner.last_level = Some(reported);
            reported
        };
        debug!("speaker ended its run of changes at {}", level);
        Some(level)
    }

    /// Another speaker was bound: nothing sent to the old one is an echo
    /// from this one.
    pub fn speaker_bound(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.to_speaker = SpeakerRun::default();
        inner.level_set_since_bound = false;
    }

    /// The level a newly bound speaker is at, read or set as its session
    /// started. It becomes the current level unless a level was already
    /// queued for this speaker since it was bound, which then wins.
    /// Returns the level to set on the Windows slider, like
    /// [`Self::sonos_changed`].
    pub fn speaker_connected(&self, level: u32) -> Option<u32> {
        if self.inner.lock().unwrap().level_set_since_bound {
            return None;
        }
        self.sonos_changed(level)
    }
}

impl VolumeSync {
    /// Last-known volume level (`0..=100`), from whichever side set it
    /// last. The GUI reads this to render the volume slider.
    pub fn current_level(&self) -> Option<u32> {
        self.inner.lock().unwrap().last_level
    }

    /// Record a mute change seen on either side (Windows or speaker).
    pub fn note_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Apply a speaker event (GENA) to our state and work out what to
    /// hand the driver. The driver's PUSH_VOLUME sets level *and* mute
    /// together, so every push carries both: a mute event keeps the
    /// current level and a volume event keeps the current mute state.
    /// `volume` is the speaker's raw `0..=100`. Returns `(millibels,
    /// muted)`, or `None` when nothing needs pushing (echo, no change,
    /// or a mute change while no level is known yet).
    pub fn speaker_event(&self, volume: Option<u32>, mute: Option<bool>) -> Option<(i32, bool)> {
        let new_level = volume.and_then(|v| self.sonos_changed(v));
        let mute_changed = match mute {
            Some(m) => self.muted.swap(m, Ordering::AcqRel) != m,
            None => false,
        };
        if new_level.is_none() && !mute_changed {
            return None;
        }
        let level = new_level.or_else(|| self.current_level())?;
        Some((sonos_to_millibels(level), self.is_muted()))
    }
}

impl Default for VolumeSync {
    fn default() -> Self {
        Self::new()
    }
}

/// A change for the bound speaker's volume control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeakerCommand {
    Volume(u32),
    Mute(bool),
}

/// Where the app's audio comes from, as it was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFrom {
    /// The driver if it opens, else captured from one of Windows' outputs.
    DriverElseCapture,
    /// The driver.
    Driver,
    /// Captured from one of Windows' outputs.
    Capture,
    /// The test tone.
    Tone,
}

/// What the driver tells of the app's output in Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverNews {
    /// Its level changed (the volume keys, Windows' slider).
    Volume,
    /// Its mute changed.
    Mute,
    /// Windows started or stopped playing into it.
    Stream,
    /// The format Windows plays into it in changed.
    Format,
}

impl AudioFrom {
    pub const ALL: [AudioFrom; 4] = [AudioFrom::DriverElseCapture, AudioFrom::Driver, AudioFrom::Capture, AudioFrom::Tone];

    /// Whether the app acts on what the driver tells. The level and the
    /// mute of the app's output in Windows are the speaker's whichever
    /// source the audio comes from: the volume keys reach the speaker also
    /// when the audio is captured from an output or is the test tone.
    /// Whether Windows plays into the app's output says whether sound is
    /// coming only when the audio comes from there.
    pub fn follows(self, news: DriverNews) -> bool {
        match news {
            DriverNews::Volume | DriverNews::Mute | DriverNews::Format => true,
            DriverNews::Stream => matches!(self, AudioFrom::DriverElseCapture | AudioFrom::Driver),
        }
    }
}

/// Most changes kept waiting; past this the oldest go. With runs of one
/// kind collapsed, only alternating volume and mute changes can fill it,
/// and the newest of each kind are always kept.
const MAX_PENDING_COMMANDS: usize = 16;

/// Changes waiting to be sent to the speaker, oldest first, each with
/// the speaker session it was meant for. A change replaces a waiting
/// change of the same kind at the back, so while one send is in flight a
/// slider drag collapses into its newest level — the speaker gets that
/// next instead of working through every level in between — and a mute
/// stays ordered against the levels around it (RAOP mutes by volume, so
/// the order decides what the speaker ends on).
#[derive(Debug, Default)]
pub struct PendingCommands {
    queue: VecDeque<(u64, SpeakerCommand)>,
}

impl PendingCommands {
    /// Queue `cmd` for the speaker session numbered `session`.
    pub fn push(&mut self, session: u64, cmd: SpeakerCommand) {
        match (self.queue.back_mut(), cmd) {
            (Some((s, SpeakerCommand::Volume(v))), SpeakerCommand::Volume(n)) => (*s, *v) = (session, n),
            (Some((s, SpeakerCommand::Mute(m))), SpeakerCommand::Mute(n)) => (*s, *m) = (session, n),
            _ => {
                if self.queue.len() >= MAX_PENDING_COMMANDS {
                    self.queue.pop_front();
                }
                self.queue.push_back((session, cmd));
            }
        }
    }

    pub fn pop(&mut self) -> Option<(u64, SpeakerCommand)> {
        self.queue.pop_front()
    }
}

/// Convert a Windows millibel value from our volume node to a `0..=100`
/// level. Linear across `[VOLUME_MIN_MILLIBELS, 0]` — see the module
/// docs for why this isn't logarithmic.
pub fn millibels_to_sonos(mb: i32) -> u32 {
    if mb >= 0 {
        return 100;
    }
    if mb <= VOLUME_MIN_MILLIBELS {
        return 0;
    }
    let frac = (mb - VOLUME_MIN_MILLIBELS) as f64 / (-VOLUME_MIN_MILLIBELS) as f64;
    (frac * 100.0).round().clamp(0.0, 100.0) as u32
}

/// Inverse of `millibels_to_sonos`: a `0..=100` level to the millibel
/// value to set on our node so the Windows slider shows that percent.
pub fn sonos_to_millibels(level: u32) -> i32 {
    let level = level.min(100);
    if level == 0 {
        return VOLUME_MIN_MILLIBELS;
    }
    if level >= 100 {
        return 0;
    }
    let mb = VOLUME_MIN_MILLIBELS as f64 * (1.0 - level as f64 / 100.0);
    mb.round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule: the volume keys reach the speaker whichever source the
    /// audio comes from.
    #[test]
    fn the_level_and_mute_of_the_apps_output_are_followed_whichever_source_the_audio_comes_from() {
        for from in AudioFrom::ALL {
            assert!(from.follows(DriverNews::Volume), "the level, audio from {from:?}");
            assert!(from.follows(DriverNews::Mute), "the mute, audio from {from:?}");
        }
        // Whether Windows plays into the app's output says nothing of
        // audio that comes from somewhere else: the captured output and the
        // test tone go on as they did.
        assert!(!AudioFrom::Capture.follows(DriverNews::Stream));
        assert!(!AudioFrom::Tone.follows(DriverNews::Stream));
        // The driver's own audio is told by it as before.
        assert!(AudioFrom::Driver.follows(DriverNews::Stream));
        assert!(AudioFrom::DriverElseCapture.follows(DriverNews::Stream));
    }

    #[test]
    fn outgoing_samples_keep_the_limit_and_mute_until_the_receiver_confirms() {
        for airplay in [true, false] {
            let audio = ReceiverAudio::new(Some(15), airplay);
            for accepted in [true, false] {
                audio.write_result(15, accepted);
                for reported in [None, Some(100), Some(15)] {
                    if let Some(level) = reported { audio.reported(level); }
                    for muted in [true, false] {
                        audio.mute(muted);
                        let mut samples = [30_000i16, -30_000];
                        let mut bytes = samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>();
                        audio.apply(&mut samples);
                        audio.apply_le(&mut bytes);
                        assert_eq!(samples[0], i16::from_le_bytes([bytes[0], bytes[1]]));
                        assert_eq!(samples[1], -samples[0]);
                        if muted { assert_eq!(samples[0], 0); }
                        else if reported == Some(15) || (reported.is_none() && accepted) { assert_eq!(samples[0], 30_000); }
                        else { assert!((1..4500).contains(&samples[0])); }
                    }
                }
            }
            for requested_here in [false, true] {
                audio.mute(requested_here);
                assert!(audio.reported_mute(true));
                let mut confirmed = [30_000, -30_000];
                audio.apply(&mut confirmed);
                assert_eq!(confirmed, [30_000, -30_000]);
                assert!(!audio.reported_mute(false));
            }
        }
    }

    /// That a receiver is not muted any more is its own to say, as that it
    /// is muted: an unmute it refuses leaves the mute standing where the
    /// receiver took that mute itself, and only there.
    #[test]
    fn a_refused_unmute_leaves_the_mute_standing_where_the_receiver_took_it() {
        #[derive(Clone, Copy, Debug)]
        enum Step { Mute, Unmute, Took, Reported(bool) }
        use Step::*;
        for (name, before, unmute_accepted, stands) in [
            ("it took the mute and refuses the unmute", &[Mute, Took, Unmute][..], false, true),
            ("it took the mute and takes the unmute", &[Mute, Took, Unmute][..], true, false),
            ("it never took the mute, which was kept here", &[Mute, Unmute][..], false, false),
            ("it took the mute after the unmute was asked for", &[Mute, Unmute, Took][..], false, true),
            ("it muted itself and refuses the unmute", &[Reported(true), Unmute][..], false, true),
            ("it said it is not muted before its refusal arrived", &[Mute, Took, Unmute, Reported(false)][..], false, false),
            ("a second unmute it refuses", &[Mute, Took, Unmute, Mute, Took, Unmute][..], false, true),
        ] {
            let audio = ReceiverAudio::new(None, false);
            for step in before {
                match *step {
                    Mute => audio.mute(true),
                    Unmute => audio.mute(false),
                    Took => audio.mute_accepted(),
                    Reported(muted) => { audio.reported_mute(muted); }
                }
            }
            assert_eq!(audio.unmute_answered(unmute_accepted), stands, "{name}");
            assert_eq!(audio.muted(), stands, "{name}");
            // The receiver is silent itself: what goes to it is left alone,
            // so the unmute it takes later is heard at once.
            let mut samples = [30_000i16, -30_000];
            audio.apply(&mut samples);
            assert_eq!(samples, [30_000, -30_000], "{name}");
            // The answer is used once: a later refusal with no unmute asked changes nothing.
            assert!(!audio.unmute_answered(false), "{name}");
            if stands {
                // The mute that stands again is the receiver's: the next unmute it refuses leaves it standing too.
                audio.mute(false);
                assert!(audio.unmute_answered(false), "{name}, again");
            }
        }
    }

    #[test]
    fn millibels_roundtrip() {
        for level in [0, 1, 10, 25, 50, 75, 100] {
            let mb = sonos_to_millibels(level);
            let back = millibels_to_sonos(mb);
            assert!(
                (back as i32 - level as i32).abs() <= 1,
                "level {} -> {} -> {}",
                level,
                mb,
                back
            );
        }
        assert_eq!(millibels_to_sonos(0), 100);
        assert_eq!(millibels_to_sonos(VOLUME_MIN_MILLIBELS), 0);
        assert_eq!(millibels_to_sonos(-10000), 0); // clamps below the range
    }

    #[test]
    fn conversion_is_linear() {
        // The whole point of the fix: slider % maps 1:1 through the dB.
        // These are the midpoints Windows produces for our −9600..0 node.
        assert_eq!(millibels_to_sonos(-4800), 50);
        assert_eq!(millibels_to_sonos(-2400), 75);
        assert_eq!(millibels_to_sonos(-7680), 20);
        assert_eq!(sonos_to_millibels(50), -4800);
        assert_eq!(sonos_to_millibels(25), -7200);
    }

    #[test]
    fn speaker_echo_is_ignored() {
        let s = VolumeSync::new();
        // Speaker tells us volume=50; we forward it to the Windows slider.
        assert_eq!(s.sonos_changed(50), Some(50));
        // The driver immediately echoes the new level back. Dropped.
        assert_eq!(s.driver_changed(50), None);
    }

    #[test]
    fn windows_echo_is_ignored() {
        let s = VolumeSync::new();
        // Windows slider moves to 30; we forward it to the speaker.
        assert_eq!(s.driver_changed(30), Some(30));
        // The speaker's GENA NOTIFY echoes 30 back. Dropped.
        assert_eq!(s.sonos_changed(30), None);
    }

    #[test]
    fn distinct_changes_pass_through() {
        let s = VolumeSync::new();
        assert_eq!(s.driver_changed(40), Some(40));
        // A genuine, different speaker-side change is forwarded.
        assert_eq!(s.sonos_changed(70), Some(70));
        // Re-sending the same level is a no-op.
        assert_eq!(s.sonos_changed(70), None);
    }

    #[test]
    fn speaker_mute_keeps_the_level() {
        let v = VolumeSync::new();
        assert_eq!(v.speaker_connected(40), Some(40));
        // Mute alone: same level, muted — never 0 dB (= 100 %).
        assert_eq!(v.speaker_event(None, Some(true)), Some((sonos_to_millibels(40), true)));
        // Repeated mute state: nothing to push.
        assert_eq!(v.speaker_event(None, Some(true)), None);
        // A volume change while muted stays muted.
        assert_eq!(v.speaker_event(Some(55), None), Some((sonos_to_millibels(55), true)));
        assert_eq!(v.speaker_event(Some(55), Some(false)), Some((sonos_to_millibels(55), false)));
    }

    #[test]
    fn speaker_mute_without_known_level_is_not_pushed() {
        let v = VolumeSync::new();
        assert_eq!(v.speaker_event(None, Some(true)), None);
        assert!(v.is_muted());
        assert_eq!(v.speaker_event(Some(30), None), Some((sonos_to_millibels(30), true)));
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A Windows drag through `levels`, one every 10 ms from `t0`, each
    /// sent to a speaker that takes 5 ms per send. Returns when the last
    /// send finished.
    fn drag(s: &VolumeSync, levels: impl IntoIterator<Item = u32>, t0: Instant) -> Instant {
        let mut t = t0;
        let mut done = t0;
        for level in levels {
            assert_eq!(s.driver_changed_at(level, t), Some(level));
            s.speaker_send_start_at(level, t);
            done = t + ms(5);
            s.speaker_send_done_at(done);
            t += ms(10);
        }
        done
    }

    #[test]
    fn late_speaker_reports_during_a_drag_are_echoes() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        let done = drag(&s, 30..=50, t0);
        // The speaker's moderated events name levels from earlier in the
        // drag; none of them is a change made on the speaker.
        assert_eq!(s.sonos_changed_at(38, t0 + ms(210)), None);
        assert_eq!(s.sonos_changed_at(46, t0 + ms(400)), None);
        // The final level's report lands well after it was sent.
        assert_eq!(s.sonos_changed_at(50, t0 + ms(600)), None);
        assert_eq!(s.current_level(), Some(50));
        // The speaker ended where we did: nothing to correct.
        assert_eq!(s.speaker_settle_at(done + SPEAKER_ECHO_WINDOW), None);
        assert_eq!(s.current_level(), Some(50));
    }

    #[test]
    fn levels_never_sent_are_the_speakers_own() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        for (i, level) in (30..=50u32).enumerate() {
            s.driver_changed_at(level, t0 + ms(10 * i as u64));
        }
        // Behind a slower speaker the drag went out as 30, 41 and 50.
        for (i, level) in [30, 41, 50].into_iter().enumerate() {
            s.speaker_send_start_at(level, t0 + ms(100 * i as u64));
            s.speaker_send_done_at(t0 + ms(100 * i as u64 + 100));
        }
        // 45 was passed over in the drag but never sent: the speaker
        // capped its volume there.
        assert_eq!(s.sonos_changed_at(45, t0 + ms(350)), Some(45));
        assert_eq!(s.current_level(), Some(45));
        // A drag level reported long after the drag: a real change too.
        assert_eq!(s.sonos_changed_at(41, t0 + ms(2_000)), Some(41));
        assert_eq!(s.current_level(), Some(41));
    }

    #[test]
    fn a_speaker_stopping_short_of_the_drag_is_believed_once_the_run_ends() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        // The speaker caps at 40, a level the drag did send.
        let done = drag(&s, 30..=60, t0);
        assert_eq!(s.sonos_changed_at(35, t0 + ms(200)), None);
        assert_eq!(s.sonos_changed_at(40, t0 + ms(400)), None);
        // While the run lasts a later report could still name 60.
        assert_eq!(s.speaker_settle_at(done + ms(500)), None);
        assert_eq!(s.current_level(), Some(60));
        assert_eq!(s.speaker_settle_at(done + SPEAKER_ECHO_WINDOW), Some(40));
        assert_eq!(s.current_level(), Some(40));
        // Windows reports the level pushed to its slider straight back.
        assert_eq!(s.driver_changed_at(40, done + SPEAKER_ECHO_WINDOW + ms(10)), None);
        // Settled once.
        assert_eq!(s.speaker_settle_at(done + ms(3_000)), None);
    }

    #[test]
    fn a_change_on_the_speaker_landing_on_a_drag_level_is_kept() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        let done = drag(&s, [52, 50, 48], t0);
        assert_eq!(s.sonos_changed_at(48, t0 + ms(300)), None);
        // + pressed on the speaker, landing on a level sent moments ago.
        assert_eq!(s.sonos_changed_at(50, t0 + ms(600)), None);
        assert_eq!(s.speaker_settle_at(done + SPEAKER_ECHO_WINDOW), Some(50));
        assert_eq!(s.current_level(), Some(50));
    }

    #[test]
    fn a_level_sent_twice_in_a_drag_does_not_bounce() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        // 40 → 50 → 40, behind a speaker taking 300 ms per send.
        assert_eq!(s.driver_changed_at(40, t0), Some(40));
        s.speaker_send_start_at(40, t0);
        assert_eq!(s.driver_changed_at(50, t0 + ms(100)), Some(50));
        assert_eq!(s.driver_changed_at(40, t0 + ms(200)), Some(40));
        s.speaker_send_done_at(t0 + ms(300));
        s.speaker_send_start_at(50, t0 + ms(300));
        s.speaker_send_done_at(t0 + ms(600));
        s.speaker_send_start_at(40, t0 + ms(600));
        s.speaker_send_done_at(t0 + ms(900));
        // Its reports trail the sends: the first 40, then 50, then 40.
        assert_eq!(s.sonos_changed_at(40, t0 + ms(950)), None);
        assert_eq!(s.sonos_changed_at(50, t0 + ms(1_150)), None);
        assert_eq!(s.current_level(), Some(40));
        assert_eq!(s.sonos_changed_at(40, t0 + ms(1_350)), None);
        assert_eq!(s.speaker_settle_at(t0 + ms(2_000)), None);
        assert_eq!(s.current_level(), Some(40));
    }

    #[test]
    fn a_slow_speaker_reports_echoes_after_the_send_not_the_drag() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        // Windows slider dragged 30 → 50; the speaker takes 800 ms per
        // SetVolume, so 50 goes out only once 30 is done.
        for (i, level) in (30..=50u32).enumerate() {
            s.driver_changed_at(level, t0 + ms(10 * i as u64));
        }
        s.speaker_send_start_at(30, t0);
        s.speaker_send_done_at(t0 + ms(800));
        s.speaker_send_start_at(50, t0 + ms(800));
        assert_eq!(s.sonos_changed_at(30, t0 + ms(1_100)), None);
        s.speaker_send_done_at(t0 + ms(1_600));
        assert_eq!(s.sonos_changed_at(50, t0 + ms(1_900)), None);
        assert_eq!(s.current_level(), Some(50));
        assert_eq!(s.speaker_settle_at(t0 + ms(2_600)), None);
        // After the run a drag level is a change on the speaker.
        assert_eq!(s.sonos_changed_at(30, t0 + ms(2_700)), Some(30));
    }

    #[test]
    fn a_send_that_hangs_keeps_the_run_until_it_ends() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        drag(&s, 40..=60, t0);
        // The next level's send waits out a connect timeout.
        assert_eq!(s.driver_changed_at(61, t0 + ms(300)), Some(61));
        s.speaker_send_start_at(61, t0 + ms(300));
        assert_eq!(s.speaker_settle_at(t0 + ms(4_000)), None);
        s.speaker_send_done_at(t0 + ms(5_300));
        // A drag level reported meanwhile could be the speaker catching
        // up; once the run is over it is where the speaker is.
        assert_eq!(s.sonos_changed_at(45, t0 + ms(5_500)), None);
        assert_eq!(s.speaker_settle_at(t0 + ms(6_400)), Some(45));
    }

    #[test]
    fn a_new_speaker_owes_nothing_to_the_old_ones_run() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        drag(&s, 40..=50, t0);
        assert_eq!(s.driver_changed_at(70, t0 + ms(200)), Some(70));
        s.speaker_send_start_at(70, t0 + ms(200));
        s.speaker_bound();
        // The old speaker's send ending after the switch revives nothing.
        s.speaker_send_done_at(t0 + ms(400));
        assert!(!s.inner.lock().unwrap().to_speaker.live(t0 + ms(410)));
        // The new speaker's first report names a level the old one was
        // sent: it is the new speaker's level.
        assert_eq!(s.sonos_changed_at(45, t0 + ms(420)), Some(45));
    }

    #[test]
    fn the_level_read_on_connect_yields_to_one_set_since() {
        let s = VolumeSync::new();
        assert_eq!(s.driver_changed(50), Some(50));
        s.speaker_bound();
        // Nothing set since the speaker was bound: its level wins.
        assert_eq!(s.speaker_connected(20), Some(20));
        s.speaker_bound();
        assert_eq!(s.driver_changed(55), Some(55));
        // Read before the newer level went out.
        assert_eq!(s.speaker_connected(20), None);
        assert_eq!(s.current_level(), Some(55));
    }

    #[test]
    fn window_slider_levels_are_echoed_like_the_others() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        assert!(s.window_changed_at(30, t0));
        s.speaker_send_start_at(30, t0);
        s.speaker_send_done_at(t0 + ms(20));
        assert!(s.window_changed_at(60, t0 + ms(100)));
        s.speaker_send_start_at(60, t0 + ms(100));
        s.speaker_send_done_at(t0 + ms(120));
        assert_eq!(s.current_level(), Some(60));
        // Windows reports the level pushed to its slider straight back.
        assert_eq!(s.driver_changed_at(60, t0 + ms(110)), None);
        // The speaker's late report of the first click is an echo.
        assert_eq!(s.sonos_changed_at(30, t0 + ms(400)), None);
        assert_eq!(s.sonos_changed_at(60, t0 + ms(600)), None);
        assert_eq!(s.current_level(), Some(60));
        // The same level again: still sent, nothing to push to Windows.
        assert!(!s.window_changed_at(60, t0 + ms(700)));
        s.speaker_send_start_at(60, t0 + ms(700));
        s.speaker_send_done_at(t0 + ms(720));
        assert_eq!(s.sonos_changed_at(60, t0 + ms(900)), None);
        assert_eq!(s.speaker_settle_at(t0 + ms(1_800)), None);
    }

    #[test]
    fn driver_echoes_of_a_speaker_drag_are_dropped() {
        let s = VolumeSync::new();
        let t0 = Instant::now();
        for (i, level) in (60..=70u32).enumerate() {
            assert_eq!(s.sonos_changed_at(level, t0 + ms(20 * i as u64)), Some(level));
        }
        // Windows reports an earlier level of that drag after the last one.
        assert_eq!(s.driver_changed_at(64, t0 + ms(210)), None);
        assert_eq!(s.current_level(), Some(70));
        // Past the window the same level is the user moving the slider.
        assert_eq!(s.driver_changed_at(64, t0 + ms(800)), Some(64));
    }

    fn drain(p: &mut PendingCommands) -> Vec<SpeakerCommand> {
        std::iter::from_fn(|| p.pop().map(|(_, cmd)| cmd)).collect()
    }

    #[test]
    fn a_drag_collapses_into_its_newest_level() {
        use SpeakerCommand::*;
        let mut p = PendingCommands::default();
        for level in 30..=50 {
            p.push(1, Volume(level));
        }
        assert_eq!(drain(&mut p), vec![Volume(50)]);
        assert_eq!(p.pop(), None);
    }

    #[test]
    fn a_collapsed_change_is_for_the_newer_session() {
        use SpeakerCommand::*;
        let mut p = PendingCommands::default();
        p.push(1, Volume(30));
        p.push(2, Volume(40));
        assert_eq!(p.pop(), Some((2, Volume(40))));
    }

    #[test]
    fn mute_keeps_its_place_among_levels() {
        use SpeakerCommand::*;
        let mut p = PendingCommands::default();
        p.push(1, Volume(30));
        p.push(1, Volume(35));
        p.push(1, Mute(true));
        p.push(1, Volume(40));
        p.push(1, Volume(45));
        assert_eq!(drain(&mut p), vec![Volume(35), Mute(true), Volume(45)]);
        p.push(1, Mute(true));
        p.push(1, Mute(false));
        assert_eq!(drain(&mut p), vec![Mute(false)]);
    }

    #[test]
    fn pending_commands_stay_bounded_and_keep_the_newest() {
        use SpeakerCommand::*;
        let mut p = PendingCommands::default();
        for i in 0..100u32 {
            p.push(1, Volume(i));
            p.push(1, Mute(i % 2 == 0));
        }
        let got = drain(&mut p);
        assert_eq!(got.len(), MAX_PENDING_COMMANDS);
        assert_eq!(&got[got.len() - 2..], &[Volume(99), Mute(false)]);
    }

    #[test]
    fn level_is_clamped() {
        let s = VolumeSync::new();
        assert_eq!(s.driver_changed(150), Some(100));
    }
}
