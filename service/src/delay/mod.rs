//! A speaker's delay: how late it plays this PC's sound, and what the
//! person removed from it or added to it.
//!
//! What was removed or added belongs to the speaker, more exactly to the
//! way it is reached (a Sonos played over AirPlay has an id, and so a
//! change, of its own). It is kept with the speaker's other settings and
//! applied every time it plays. How a change reaches the speaker depends
//! on how it is reached:
//!
//! - Sonos and other UPnP speakers fetch the stream this PC serves. The
//!   stream drops single frames or repeats them, a few at a time, until
//!   the speaker's own buffer holds that much less or more: it applies
//!   while it plays, without a gap (see [`catch_up`]).
//! - AirPlay speakers and HomePods play each packet when this PC tells
//!   them to. The delay is what this PC asks for when it connects, so a
//!   change applies by connecting again (see [`reconnect`]).
//! - The AirPlay 2 buffered stream keeps a fixed delay of its own: nothing
//!   can change it yet.
//! - Sendspin speakers: the lead this PC gives the speaker, applied by
//!   connecting again.
//! - Music Assistant sets its own speakers' delay.
//!
//! An AirPlay speaker or HomePod whose delay nobody changed here plays
//! what earlier versions' settings give it (see [`upgrade`]), or while
//! those are as they come, its receiver family's default (see
//! [`default_choice`]).
//!
//! The delay shown for a speaker ([`Figure`]) is what it plays at as far
//! as the app knows: what is asked, never less than the floor its receiver
//! imposes, plus what its receiver adds ([`RECEIVER_ADDS_FRAMES`]); it says
//! whether it rests on what was asked or on what the receiver reported.
//!
//! This module holds the rules (kinds, limits, what a press does); the
//! running parts are in [`engine`].

use serde::{Deserialize, Serialize};

pub mod catch_up;
pub mod engine;
pub mod check;
mod network;
pub mod reconnect;
pub mod upgrade;

pub use engine::{ChangeOutcome, DelayEngine, DelayOffer, DelayStatus, Notice, Offered, Progress, OFFER_ADD_MS};

/// Short delay or Steady: the coarse choice of an AirPlay speaker or a
/// single HomePod. What is removed or added is kept for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelayChoice {
    /// About 0.3 s (0.2 s on a HomePod): better for video.
    Short,
    /// About 2 s: rides out Wi-Fi hiccups.
    Steady,
}

/// What kind of speaker it is, as far as its delay goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Sonos and other UPnP speakers, and Sonos groups.
    Upnp,
    /// An AirPlay speaker that isn't a HomePod. `buffered_on_steady`: on
    /// Steady it is reached over the AirPlay 2 buffered stream, as far as
    /// what it announces tells before it has played. `family`: who makes
    /// it and what it announces, which gives it its default choice (see
    /// [`default_choice`]).
    AirPlay { buffered_on_steady: bool, family: Family },
    /// A single HomePod (the same `buffered_on_steady`). `floor_ms`: the
    /// least its short profile asks for (see [`homepod_floor_ms`]).
    HomePod { buffered_on_steady: bool, floor_ms: u32 },
    /// Two HomePods playing as a stereo pair: always the short profile,
    /// never asked for less than `floor_ms`, the larger of its HomePods'
    /// floors.
    HomePodPair { floor_ms: u32 },
    /// A Sendspin speaker.
    Sendspin,
    /// Music Assistant, which sets its own speakers' delay.
    MusicAssistant,
}

/// Who makes an AirPlay speaker that isn't a HomePod, and what it
/// announces: what its default delay choice follows (see
/// [`default_choice`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Family {
    /// An Apple TV.
    AppleTv,
    /// A receiver identified as Sonos.
    Sonos,
    /// Another receiver of Apple's: an AirPort Express, a Mac.
    OtherApple,
    /// Another maker's receiver whose announcements say nothing of AirPlay
    /// 2, announced over AirPlay 1: it is played over AirPlay 1.
    AirPlay1Only,
    /// shairport-sync advertises either the RAOP service alone or AirPlay 2.
    Shairport { airplay2: bool },
    /// Another maker's AirPlay 2 receiver.
    AirPlay2,
    /// Nothing announced to go by: a speaker added by its address, or one
    /// the search doesn't list now.
    #[default]
    Unknown,
}

/// The delay choice of a single HomePod that has none of its own, while
/// the earlier app-wide HomePod settings are as they come (see
/// [`upgrade::from_earlier`]): Short delay, its realtime profile, as
/// before. A choice stored for a speaker, and earlier settings that were
/// changed, give what they gave before, for every family below too.
pub const HOMEPOD_DEFAULT: DelayChoice = DelayChoice::Short;
/// Sonos starts with the steady buffer. Short opts into the unmeasured short path.
pub const SONOS_DEFAULT: DelayChoice = DelayChoice::Steady;
/// The same for an Apple TV: Steady, as before.
pub const APPLE_TV_DEFAULT: DelayChoice = DelayChoice::Steady;
/// airplay-cli's Apple TV accepted buffered SETUP but refused the anchor.
/// A fresh Steady choice therefore sends type 96 at its steady lead. False
/// restores the previously advertised stream on AP2-only Apple TVs.
pub const APPLE_TV_DEFAULT_REALTIME: bool = true;

/// The same for an AirPort Express or another receiver of Apple's:
/// Steady, as before.
pub const OTHER_APPLE_DEFAULT: DelayChoice = DelayChoice::Steady;
/// Keep the released two-second RAOP depth. Short opts into 300 ms.
pub const AIRPLAY1_ONLY_DEFAULT: DelayChoice = DelayChoice::Steady;
/// shairport-sync keeps the previous RAOP-only short default.
pub const SHAIRPORT_RAOP_DEFAULT: DelayChoice = DelayChoice::Short;
/// The same for another maker's receiver that announces AirPlay 2, a
/// Sonos among them: Steady, as before.
pub const AIRPLAY2_DEFAULT: DelayChoice = DelayChoice::Steady;
/// The same for a speaker nothing is announced for: Steady, as before.
pub const UNKNOWN_DEFAULT: DelayChoice = DelayChoice::Steady;

/// The delay choice a speaker of `kind` has while it has none of its own
/// and the earlier app-wide settings for it are as they come (see the
/// constants above); `None` for a kind without a choice.
pub fn default_choice(kind: Kind) -> Option<DelayChoice> {
    match kind {
        Kind::HomePod { .. } => Some(HOMEPOD_DEFAULT),
        Kind::AirPlay { family, .. } => Some(match family {
            Family::Sonos => SONOS_DEFAULT,
            Family::AppleTv => APPLE_TV_DEFAULT,
            Family::OtherApple => OTHER_APPLE_DEFAULT,
            Family::AirPlay1Only => AIRPLAY1_ONLY_DEFAULT,
            Family::Shairport { airplay2: false } => SHAIRPORT_RAOP_DEFAULT,
            Family::Shairport { airplay2: true } | Family::AirPlay2 => AIRPLAY2_DEFAULT,
            Family::Unknown => UNKNOWN_DEFAULT,
        }),
        _ => None,
    }
}

/// Whether a HomePod is never asked for less than its floor (see
/// [`homepod_floor_ms`]): what it reported it needs between a packet's
/// arrival and its playing (`arrivalToRenderLatencyMs` in its stream SETUP
/// reply) plus [`HOMEPOD_NEED_MARGIN_MS`] for the network, and until it has
/// reported, [`HOMEPOD_MINI_FLOOR_MS`] for a HomePod mini and
/// [`HOMEPOD_OTHER_FLOOR_MS`] for other HomePods. Its delay can't be lowered
/// past the floor, and a delay stored below it stays in the settings and is
/// raised to it when used. The default, [`HOMEPOD_BASE_MS`], is above it.
/// Going back (false): every HomePod's floor is [`HOMEPOD_MIN_MS`] again.
pub const HOMEPOD_FLOOR_FOLLOWS_RECEIVER: bool = true;
/// What a HomePod's floor adds to the need it reported: margin for the
/// network.
pub const HOMEPOD_NEED_MARGIN_MS: u32 = 50;
/// The floor of a HomePod mini that hasn't reported its need: what minis
/// report (69 ms) plus the margin, rounded up.
pub const HOMEPOD_MINI_FLOOR_MS: u32 = 120;
/// The floor of another HomePod that hasn't reported its need: what a
/// HomePod (2nd generation) reports (85 ms) plus the margin; also a stereo
/// pair's whose HomePods aren't known to be minis.
pub const HOMEPOD_OTHER_FLOOR_MS: u32 = 135;

/// The floor of a HomePod (see [`HOMEPOD_FLOOR_FOLLOWS_RECEIVER`]): `mini`
/// whether it is a HomePod mini, `need_ms` what it reported it needs, if
/// it did. Never outside [`HOMEPOD_MIN_MS`]..=[`HOMEPOD_MAX_MS`].
pub fn homepod_floor_ms(mini: bool, need_ms: Option<u32>) -> u32 {
    if !HOMEPOD_FLOOR_FOLLOWS_RECEIVER {
        return HOMEPOD_MIN_MS;
    }
    let floor = match need_ms {
        Some(need) => need.saturating_add(HOMEPOD_NEED_MARGIN_MS),
        None if mini => HOMEPOD_MINI_FLOOR_MS,
        None => HOMEPOD_OTHER_FLOOR_MS,
    };
    floor.clamp(HOMEPOD_MIN_MS, HOMEPOD_MAX_MS)
}

/// Receiver offset in general sync packets, unless RAOP reports its own
/// or the family has a known exception. Zero assumes no receiver addition.
pub const RECEIVER_ADDS_FRAMES: u32 = 11025;
/// [`RECEIVER_ADDS_FRAMES`] in ms.
pub const RECEIVER_ADDS_MS: u32 = (RECEIVER_ADDS_FRAMES as u64 * 1000 / crate::WIRE_SAMPLE_RATE as u64) as u32;

/// Compensate the sync depth for the receiver's addition. False restores
/// the uncompensated depth and shows its extra delay for every choice.
pub const COMPENSATE_SYNC_DEPTH: bool = true;
/// iTunes's Sonos capture has the full depth on the wire. Use 11025 here
/// to try the general receiver convention on Sonos.
pub const SONOS_OFFSET_FRAMES: u32 = 0;
/// A Sonos that omits Audio-Latency has no sync offset in the iTunes
/// capture. Allow the unknown render budget plus margin (TuneBlade reports
/// at least 192 ms on Sonos). Zero removes this provisional floor.
pub const SONOS_RAOP_FLOOR_MS: u32 = UNKNOWN_RENDER_MS + HOMEPOD_NEED_MARGIN_MS;

pub fn raop_fallback_floor_ms(family: Family, advertised: bool) -> u32 {
    if family == Family::Sonos && !advertised { SONOS_RAOP_FLOOR_MS } else { 0 }
}

/// Use an explicit RAOP Audio-Latency in place of the family offset.
/// False keeps only its role as a floor and subtracts the family offset.
pub const USE_RAOP_AUDIO_LATENCY: bool = true;
/// Type-96 render estimates until SETUP reports the receiver's own need.
/// Lowering one gives its network more time for repairs but risks late rendering.
pub const APPLE_TV_RENDER_MS: u32 = 108;
pub const UNKNOWN_RENDER_MS: u32 = 150;
pub const MINI_RENDER_MS: u32 = 69;
pub const HOMEPOD_RENDER_MS: u32 = 85;

pub fn model_render_ms(r: &crate::airplay::discovery::AirPlayRenderer) -> u32 {
    if r.is_homepod_mini() { MINI_RENDER_MS } else if r.is_homepod() { HOMEPOD_RENDER_MS }
    else if r.is_apple_tv() { APPLE_TV_RENDER_MS } else { UNKNOWN_RENDER_MS }
}

pub fn receiver_offset_frames(family: Family) -> u32 {
    match family {
        Family::AppleTv | Family::OtherApple | Family::Shairport { .. } => RECEIVER_ADDS_FRAMES,
        Family::Sonos => SONOS_OFFSET_FRAMES,
        Family::AirPlay1Only | Family::AirPlay2 | Family::Unknown => 0,
    }
}

pub(crate) fn legacy_sync_depth(kind: Kind, stored: &crate::user_config::SpeakerSettings, earlier: &Earlier) -> bool {
    !stored.airplay_heard_delay && (stored.delay_choice.is_some()
        || stored.airplay_latency_ms.is_some() || earlier.buffer_ms != STEADY_BASE_MS || (earlier.homepod_buffered && matches!(kind, Kind::HomePod { .. })))
}

/// Return the heard lead and the depth to encode in a general realtime sync.
/// A stored sync depth used to play after both that depth and the receiver offset.
pub fn general_lead(target: u32, reported: u32, floor: u32, offset: u32, legacy: bool) -> (u32, u32) {
    let wanted = if legacy || !COMPENSATE_SYNC_DEPTH { target.max(reported).saturating_add(offset) } else { target };
    let heard = wanted.max(floor).max(reported).max(offset);
    (heard, heard - offset)
}

/// What earlier versions kept for every AirPlay speaker at once, which
/// still gives an AirPlay speaker or HomePod its delay until it has one of
/// its own: the AirPlay buffer (`airplay_latency_ms`), the HomePod delay
/// (`airplay_homepod_latency_ms`), both clamped as earlier versions read
/// them, and whether single HomePods play the buffered stream
/// (`airplay_homepod_buffered`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Earlier {
    pub buffer_ms: u32,
    pub homepod_ms: u32,
    pub homepod_buffered: bool,
}

impl Default for Earlier {
    fn default() -> Self {
        Self { buffer_ms: STEADY_BASE_MS, homepod_ms: HOMEPOD_BASE_MS, homepod_buffered: false }
    }
}

/// What AirPlay asks for on Steady, and what a Steady change starts from.
pub const STEADY_BASE_MS: u32 = crate::user_config::AIRPLAY_LATENCY_MS_DEFAULT;
/// What AirPlay asks for on Short delay.
pub const SHORT_BASE_MS: u32 = 300;
/// What a HomePod (single on Short delay, or a pair) is asked for.
pub const HOMEPOD_BASE_MS: u32 = crate::user_config::HOMEPOD_LATENCY_MS_DEFAULT;
/// The least AirPlay delay on Steady: below it an AirPlay 2 speaker is
/// driven over its realtime stream, which is what Short delay is.
pub const STEADY_MIN_MS: u32 = 1000;
/// The most on Steady.
pub const STEADY_MAX_MS: u32 = crate::user_config::AIRPLAY_LATENCY_MS_MAX;
/// The most on Short delay: one millisecond below Steady's least.
pub const SHORT_MAX_MS: u32 = STEADY_MIN_MS - 1;
/// The least delay any AirPlay speaker is asked for (the sender's own
/// pacing needs that much margin).
pub const AIRPLAY_MIN_MS: u32 = crate::user_config::AIRPLAY_LATENCY_MS_MIN;
/// The least and most a HomePod is asked for.
pub const HOMEPOD_MIN_MS: u32 = crate::user_config::HOMEPOD_LATENCY_MS_MIN;
pub const HOMEPOD_MAX_MS: u32 = crate::user_config::HOMEPOD_LATENCY_MS_MAX;
/// A Sonos's own delay, about: its prebuffer holds about 150-200 ms.
pub const UPNP_OWN_MS: u32 = 200;
/// The most that can be removed on a UPnP speaker: about its prebuffer.
pub const UPNP_REMOVE_MAX_MS: u32 = 200;
/// The most that can be added on a UPnP speaker (its listener's queue
/// holds three times that, so the stream never drops it).
pub const UPNP_ADD_MAX_MS: u32 = 1000;
/// A Sendspin speaker's delay before it has said what it needs: the
/// minimum buffer the stream assumes until the player reports its own.
pub const SENDSPIN_OWN_UNKNOWN_MS: u32 = 500;
/// The most that can be added on a Sendspin speaker, whatever its buffer.
pub const SENDSPIN_ADD_MAX_MS: u32 = 2000;
/// What the AirPlay 2 buffered stream holds, whatever is asked.
pub const BUFFERED_MS: u32 = 2000;

/// What a session tells about the speaker while it plays, beyond what its
/// settings and announcements say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// AirPlay: the least delay the receiver says it needs, ms: its
    /// `Audio-Latency` over AirPlay 1; over AirPlay 2, a `latencyMin` it
    /// reported above what the session asked for.
    pub receiver_min_ms: Option<u32>,
    /// Effective offset for this path (RAOP can state it at RECORD).
    pub offset_ms: Option<u32>,
    /// Arrival-to-render plus the network margin on a general AP2 stream.
    pub render_floor_ms: Option<u32>,
    pub render_reported: bool,
    /// The bound HomePod uses the pinned profile, including a Steady fallback.
    pub pinned: bool,
    /// AirPlay: whether the session runs the AirPlay 2 buffered stream.
    pub buffered: Option<bool>,
    /// Sendspin: the speaker's own delay (its minimum buffer and output
    /// delay), ms.
    pub sendspin_own_ms: Option<u32>,
    /// Sendspin: the most its buffer lets this PC add, ms.
    pub sendspin_add_max_ms: Option<u32>,
    /// Sendspin: the delay the stream runs at, ms, what was added
    /// included. More than the speaker's own delay with what was added
    /// after the speaker asked for less during playback: the stream stays
    /// where it is until the speaker connects again.
    pub sendspin_running_ms: Option<u32>,
}

/// How far a speaker's delay can be changed from its own: up to
/// `remove_ms` removed, up to `add_ms` added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub remove_ms: u32,
    pub add_ms: u32,
}

impl Limits {
    /// `change_ms` brought within the limits.
    pub fn clamp(&self, change_ms: i64) -> i32 {
        change_ms.clamp(-(self.remove_ms as i64), self.add_ms as i64) as i32
    }
}

/// How a change reaches the speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applies {
    /// While it plays, without a gap.
    Live,
    /// By connecting again: a few seconds of silence.
    Reconnect,
}

/// Why a speaker's delay can't be changed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unchangeable {
    /// Sound plays on this PC: there is no speaker.
    NoSpeaker,
    /// Music Assistant sets its own speakers' delay.
    MusicAssistant,
    /// On Steady over AirPlay 2 the speaker keeps its delay itself; Short
    /// delay is the way to less.
    KeptBySpeakerOnSteady,
}

/// A speaker's delay as its settings (and its session, while it plays)
/// make it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    /// Short delay or Steady, for an AirPlay speaker or a single HomePod.
    pub choice: Option<DelayChoice>,
    /// The speaker's own delay, with nothing removed or added, ms.
    pub own_ms: u32,
    /// What was removed (negative) or added (positive), ms, within the
    /// limits.
    pub change_ms: i32,
    /// How far it can go; `None` where nothing can change.
    pub limits: Option<Limits>,
    pub applies: Result<Applies, Unchangeable>,
    /// The least delay the session can get, whatever is asked, ms: the
    /// receiver's own minimum (see [`Live::receiver_min_ms`]), and a
    /// HomePod's floor (see [`homepod_floor_ms`]).
    pub floor_ms: u32,
    /// Offset added to a pre-compensation stored sync depth to express it
    /// as heard delay. Zero for a choice already expressed as heard lead.
    pub adds_ms: u32,
    /// Whether the delay rests on what this PC asks for or on what the
    /// speaker reported about itself.
    pub from: FigureFrom,
}

/// What a delay figure rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FigureFrom {
    /// What this PC asks the speaker for, with what its receiver is known
    /// to add.
    Asked,
    /// What the speaker said of itself: an AirPlay receiver's own latency
    /// at or above what this PC asks for (its `Audio-Latency`, or the
    /// `latencyMin` a HomePod reported), or a Sendspin speaker's own
    /// buffer.
    Reported,
}

/// A speaker's delay as it is shown: what it plays at, as far as the app
/// knows, with nothing removed or added (`own_ms`), and the least it plays
/// at whatever is removed (`floor_ms`, 0 for none), both in ms. What is
/// removed or added comes on top, as [`Figure::with_change`] counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Figure {
    pub own_ms: u32,
    pub floor_ms: u32,
    pub from: FigureFrom,
}

impl Figure {
    /// The figure with `change_ms` removed (negative) or added.
    pub fn with_change(&self, change_ms: i32) -> u32 {
        Self::adjusted(self.own_ms, self.floor_ms, change_ms)
    }

    pub(crate) fn adjusted(own_ms: u32, floor_ms: u32, change_ms: i32) -> u32 {
        own_ms.saturating_add_signed(change_ms).max(floor_ms)
    }

    /// The figure of a speaker whose stream runs at `runs_ms`, what was
    /// removed or added (`change_ms`) included: where that is more than
    /// its own delay with the change, what it plays at is what runs. Its
    /// own delay stays what a change is counted from and where its range
    /// starts: only the number shown follows the stream.
    pub fn while_running_at(mut self, runs_ms: u32, change_ms: i32) -> Self {
        if runs_ms > self.with_change(change_ms) {
            self.floor_ms = runs_ms;
        }
        self
    }
}

impl Setting {
    /// The delay the session runs at, ms, change included: never less than
    /// the floor. The speaker plays [`Self::adds_ms`] later (see
    /// [`Self::figure`]).
    pub fn delay_ms(&self) -> u32 {
        ((self.own_ms as i64 + self.change_ms as i64).max(0) as u32).max(self.floor_ms)
    }

    /// The delay as it is shown: what the speaker plays at with nothing
    /// removed or added, and at the least, its receiver's own addition
    /// included.
    pub fn figure(&self) -> Figure {
        let floor_ms = self.floor_ms.saturating_add(self.adds_ms);
        Figure { own_ms: self.own_ms.saturating_add(self.adds_ms), floor_ms, from: self.from }
    }

    /// What `request` makes of it: the change it ends at (stopped at a
    /// limit) and whether a limit stopped it. `None` where nothing can
    /// change.
    pub fn after(&self, request: Request) -> Option<(i32, bool)> {
        let limits = self.limits?;
        let current = i64::from(self.delay_ms()) - i64::from(self.own_ms);
        let wanted = match request {
            Request::Remove(ms) => current - ms as i64,
            Request::Add(ms) => current + ms as i64,
            Request::Set(ms) => ms as i64,
        };
        let to = limits.clamp(wanted.max(i64::from(self.floor_ms) - i64::from(self.own_ms)));
        Some((to, to as i64 != wanted))
    }

    /// The buffer an AirPlay session asks for, ms: its own delay with the
    /// change, before any floor (a HomePod's profile asks for
    /// [`Self::delay_ms`], which keeps its floor).
    pub fn buffer_ms(&self) -> u32 {
        (self.own_ms as i64 + self.change_ms as i64).max(0) as u32
    }
}

/// A change someone asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Remove this many ms of delay.
    Remove(u32),
    /// Add this many.
    Add(u32),
    /// Make the change exactly this (negative: removed), for scripts.
    Set(i32),
}

/// Whether a speaker of `kind` has a delay choice.
pub fn has_choice(kind: Kind) -> bool {
    matches!(kind, Kind::AirPlay { .. } | Kind::HomePod { .. })
}

/// Whether a speaker of `kind` is played over AirPlay (and so may have no
/// delay of its own yet, see [`upgrade`]).
fn is_airplay(kind: Kind) -> bool {
    matches!(kind, Kind::AirPlay { .. } | Kind::HomePod { .. } | Kind::HomePodPair { .. })
}

/// The delay choice and what was removed or added for a speaker of
/// `kind`: its own, or for an AirPlay speaker without one, what the
/// earlier settings give it.
pub fn choice_and_change(
    kind: Kind,
    stored: &crate::user_config::SpeakerSettings,
    earlier: &Earlier,
) -> (Option<DelayChoice>, i32) {
    if is_airplay(kind) && stored.delay_choice.is_none() {
        return upgrade::from_earlier(kind, stored.airplay_latency_ms, earlier);
    }
    let choice = stored.delay_choice.filter(|_| has_choice(kind));
    (choice, stored_change(stored, choice))
}

/// Store `change_ms` as what is removed from or added to a speaker of
/// `kind` on `choice`. An AirPlay speaker's delay is its own from then on:
/// its choice is kept (also for a HomePod pair, which has none, to say
/// so) and the earlier own-buffer setting is dropped, after what the
/// earlier settings gave it is kept for its current choice.
pub fn store(
    stored: &mut crate::user_config::SpeakerSettings,
    kind: Kind,
    earlier: &Earlier,
    choice: Option<DelayChoice>,
    change_ms: i32,
) {
    if is_airplay(kind) && !legacy_sync_depth(kind, stored, earlier) {
        stored.airplay_heard_delay = true;
    }
    if is_airplay(kind) && stored.delay_choice.is_none() {
        let (was, was_change) = choice_and_change(kind, stored, earlier);
        store_change(stored, was, was_change);
        stored.delay_choice = Some(was.unwrap_or(DelayChoice::Short));
        stored.airplay_latency_ms = None;
    }
    if let Some(c) = choice.filter(|_| has_choice(kind)) {
        stored.delay_choice = Some(c);
    }
    store_change(stored, choice, change_ms);
}

/// The delay of a speaker of `kind` with `stored` settings: its choice,
/// its own delay, what was removed or added (see [`choice_and_change`]),
/// its limits, how a change reaches it, and what its figure counts (see
/// [`Setting::figure`]).
pub fn setting(kind: Kind, stored: &crate::user_config::SpeakerSettings, earlier: &Earlier, live: &Live) -> Setting {
    let (choice, mut raw) = choice_and_change(kind, stored, earlier);
    if live.pinned && choice == Some(DelayChoice::Steady) {
        raw = stored_change(stored, Some(DelayChoice::Short));
    }
    let receiver_min = live.receiver_min_ms.unwrap_or(0);
    let make = |own_ms: u32, limits: Limits, applies: Applies, floor_ms: u32, adds_ms: u32| Setting {
        choice,
        own_ms,
        change_ms: limits.clamp(raw as i64),
        limits: Some(limits),
        applies: Ok(applies),
        floor_ms,
        adds_ms,
        from: FigureFrom::Asked,
    };
    let fixed = |own_ms: u32, why: Unchangeable| Setting {
        choice,
        own_ms,
        change_ms: 0,
        limits: None,
        applies: Err(why),
        floor_ms: 0,
        adds_ms: 0,
        from: FigureFrom::Asked,
    };
    // A range of delays around `base` as the change's limits.
    let around = |base: u32, least: u32, most: u32| Limits {
        remove_ms: base.saturating_sub(least),
        add_ms: most.saturating_sub(base),
    };
    // The delay rests on what the receiver said once that is at least
    // what is asked, `kept` (a floor this PC keeps) included.
    let said = |mut s: Setting, kept: u32| {
        if receiver_min > 0 && receiver_min >= s.buffer_ms().max(kept) {
            s.from = FigureFrom::Reported;
        }
        s
    };
    let general = |base: u32, least: u32, most: u32| {
        let family = match kind { Kind::AirPlay { family, .. } => family, _ => Family::OtherApple };
        let offset = live.offset_ms.unwrap_or_else(|| frames_to_ms(i64::from(receiver_offset_frames(family))) as u32);
        let legacy = !COMPENSATE_SYNC_DEPTH || legacy_sync_depth(kind, stored, earlier);
        let adds = if legacy { offset } else { 0 };
        let stated_floor = if live.render_floor_ms.is_some() { receiver_min.saturating_sub(adds) } else { receiver_min };
        let render_floor = live.render_floor_ms.unwrap_or_else(|| raop_fallback_floor_ms(family, receiver_min > 0));
        let floor = stated_floor.max(offset.saturating_sub(adds)).max(render_floor.saturating_sub(adds));
        let limits = around(base, least.max(floor).min(base), most);
        let mut s = make(base, limits, Applies::Reconnect, floor, adds);
        if stated_floor != 0 && stated_floor >= s.buffer_ms() ||
            live.render_reported && live.render_floor_ms.is_some_and(|f| f >= s.buffer_ms().saturating_add(adds)) {
            s.from = FigureFrom::Reported;
        }
        s
    };
    match kind {
        Kind::Upnp => make(
            UPNP_OWN_MS,
            Limits { remove_ms: UPNP_REMOVE_MAX_MS, add_ms: UPNP_ADD_MAX_MS },
            Applies::Live,
            0,
            0,
        ),
        Kind::AirPlay { buffered_on_steady, .. } | Kind::HomePod { buffered_on_steady, .. }
            if choice == Some(DelayChoice::Steady) && !live.pinned =>
        {
            if live.buffered.unwrap_or(buffered_on_steady) {
                return fixed(BUFFERED_MS, Unchangeable::KeptBySpeakerOnSteady);
            }
            general(STEADY_BASE_MS, STEADY_MIN_MS, STEADY_MAX_MS)
        }
        Kind::HomePod { .. } if live.offset_ms.is_some() || live.render_floor_ms.is_some() => {
            general(HOMEPOD_BASE_MS, AIRPLAY_MIN_MS, HOMEPOD_MAX_MS)
        }
        Kind::AirPlay { .. } => {
            general(SHORT_BASE_MS, AIRPLAY_MIN_MS, SHORT_MAX_MS)
        }
        Kind::HomePod { floor_ms, .. } | Kind::HomePodPair { floor_ms } => {
            // The profile never asks for less than the floor: a change
            // stored below it applies as the floor and stays as stored.
            let floor = if HOMEPOD_FLOOR_FOLLOWS_RECEIVER {
                floor_ms.clamp(HOMEPOD_MIN_MS, HOMEPOD_MAX_MS)
            } else {
                HOMEPOD_MIN_MS
            };
            let limits = around(HOMEPOD_BASE_MS, floor, HOMEPOD_MAX_MS);
            let mut s = said(make(HOMEPOD_BASE_MS, limits, Applies::Reconnect, floor.max(receiver_min), 0), floor);
            if live.render_reported && floor >= s.buffer_ms() { s.from = FigureFrom::Reported; }
            s
        }
        Kind::Sendspin => {
            let own = live.sendspin_own_ms.unwrap_or(SENDSPIN_OWN_UNKNOWN_MS);
            let add = live.sendspin_add_max_ms.unwrap_or(SENDSPIN_ADD_MAX_MS).min(SENDSPIN_ADD_MAX_MS);
            let mut s = make(own, Limits { remove_ms: 0, add_ms: add }, Applies::Reconnect, 0, 0);
            if live.sendspin_own_ms.is_some() {
                s.from = FigureFrom::Reported;
            }
            s
        }
        Kind::MusicAssistant => fixed(0, Unchangeable::MusicAssistant),
    }
}

/// What is stored as removed or added for `choice` (Steady keeps its own).
pub fn stored_change(stored: &crate::user_config::SpeakerSettings, choice: Option<DelayChoice>) -> i32 {
    match choice {
        Some(DelayChoice::Steady) => stored.steady_delay_change_ms,
        _ => stored.delay_change_ms,
    }
}

/// Store `change_ms` as what is removed or added for `choice`.
pub fn store_change(stored: &mut crate::user_config::SpeakerSettings, choice: Option<DelayChoice>, change_ms: i32) {
    match choice {
        Some(DelayChoice::Steady) => stored.steady_delay_change_ms = change_ms,
        _ => stored.delay_change_ms = change_ms,
    }
}

/// Milliseconds as frames at the wire rate.
pub fn ms_to_frames(ms: i64) -> i64 {
    ms * crate::WIRE_SAMPLE_RATE as i64 / 1000
}

/// Frames as whole milliseconds at the wire rate, rounded to the nearest.
pub fn frames_to_ms(frames: i64) -> i64 {
    let rate = crate::WIRE_SAMPLE_RATE as i64;
    (frames * 1000 + frames.signum() * rate / 2) / rate
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_config::SpeakerSettings;

    /// A speaker's own delay: `change` on Short delay (or with no choice),
    /// `steady` on Steady, and its choice (Short for a speaker without
    /// one, which says the delay is its own).
    fn with(change: i32, steady: i32, choice: Option<DelayChoice>) -> SpeakerSettings {
        SpeakerSettings {
            delay_change_ms: change,
            steady_delay_change_ms: steady,
            delay_choice: Some(choice.unwrap_or(DelayChoice::Short)),
            ..Default::default()
        }
    }

    /// An AirPlay speaker nothing is announced for, a HomePod that isn't a
    /// mini, a HomePod mini and a stereo pair, none of which has reported
    /// what it needs.
    const PLAIN: Kind = Kind::AirPlay { buffered_on_steady: false, family: Family::Unknown };
    const HOMEPOD: Kind = Kind::HomePod { buffered_on_steady: false, floor_ms: HOMEPOD_OTHER_FLOOR_MS };
    const MINI: Kind = Kind::HomePod { buffered_on_steady: false, floor_ms: HOMEPOD_MINI_FLOOR_MS };
    const PAIR: Kind = Kind::HomePodPair { floor_ms: HOMEPOD_OTHER_FLOOR_MS };

    /// An AirPlay speaker of `family`, reached over realtime on Steady.
    fn of(family: Family) -> Kind {
        Kind::AirPlay { buffered_on_steady: false, family }
    }

    #[test]
    fn a_stored_300_ms_keeps_its_heard_550_while_a_new_300_sends_50() {
        let legacy: SpeakerSettings = serde_json::from_str(r#"{"airplay_latency_ms":300}"#).unwrap();
        let kind = of(Family::OtherApple);
        let earlier = Earlier::default();
        let mut fresh = SpeakerSettings::default();
        store(&mut fresh, kind, &earlier, Some(DelayChoice::Short), 0);
        for (stored, heard, wire) in [(&legacy, 550, 13230), (&fresh, 300, 2205)] {
            let s = setting(kind, stored, &earlier, &Live::default());
            let (lead, sync) = general_lead(ms_to_frames(s.buffer_ms().into()) as u32, 0, 0, 11025,
                legacy_sync_depth(kind, stored, &earlier));
            assert_eq!(sync, wire);
            assert_eq!(frames_to_ms(lead.into()), heard);
            assert_eq!(s.figure().with_change(s.change_ms), heard as u32);
        }
        assert_eq!(legacy.airplay_latency_ms, Some(300));
    }

    /// The ranges of each kind of speaker: (kind, choice, own delay,
    /// removed at most, added at most, how a change applies). A HomePod's
    /// short delay can't be lowered past its floor (it went down to 20 ms
    /// before).
    #[test]
    fn each_kind_of_speaker_has_its_range() {
        use DelayChoice::*;
        let b = Earlier::default();
        let none = Live::default();
        let table: &[(Kind, Option<DelayChoice>, u32, u32, u32, Applies)] = &[
            (Kind::Upnp, None, 200, 200, 1000, Applies::Live),
            (PLAIN, Some(Steady), 2000, 1000, 1000, Applies::Reconnect),
            (PLAIN, Some(Short), 300, 280, 699, Applies::Reconnect),
            (HOMEPOD, Some(Short), 200, 65, 1800, Applies::Reconnect),
            (MINI, Some(Short), 200, 80, 1800, Applies::Reconnect),
            (HOMEPOD, Some(Steady), 2000, 1000, 1000, Applies::Reconnect),
            (PAIR, None, 200, 65, 1800, Applies::Reconnect),
            (Kind::Sendspin, None, 500, 0, 2000, Applies::Reconnect),
        ];
        for &(kind, choice, own, remove, add, applies) in table {
            let s = setting(kind, &with(0, 0, choice), &b, &none);
            assert_eq!(s.choice, choice, "{kind:?}");
            assert_eq!(s.own_ms, own, "{kind:?} {choice:?}");
            assert_eq!(s.limits, Some(Limits { remove_ms: remove, add_ms: add }), "{kind:?} {choice:?}");
            assert_eq!(s.applies, Ok(applies), "{kind:?} {choice:?}");
        }
    }

    /// A speaker with nothing of its own, while the earlier app-wide
    /// settings are as they come, gets its family's default: Short delay
    /// for a single HomePod and RAOP-only shairport-sync,
    /// Steady for the rest, as before.
    #[test]
    fn defaults_follow_the_receiver_family() {
        let b = Earlier::default();
        let none = Live::default();
        let d = SpeakerSettings::default();
        assert_eq!(setting(PLAIN, &d, &b, &none).choice, Some(DelayChoice::Steady));
        assert_eq!(setting(HOMEPOD, &d, &b, &none).choice, Some(DelayChoice::Short));
        assert_eq!(setting(PAIR, &d, &b, &none).choice, None);
        assert_eq!(setting(Kind::Upnp, &d, &b, &none).choice, None);
        for (family, choice) in [
            (Family::AirPlay1Only, DelayChoice::Steady),
            (Family::Shairport { airplay2: false }, DelayChoice::Short),
            (Family::AirPlay2, DelayChoice::Steady),
            (Family::AppleTv, DelayChoice::Steady),
            (Family::OtherApple, DelayChoice::Steady),
            (Family::Unknown, DelayChoice::Steady),
        ] {
            let s = setting(of(family), &d, &b, &none);
            assert_eq!((s.choice, s.change_ms), (Some(choice), 0), "{family:?}");
            assert_eq!(default_choice(of(family)), Some(choice), "{family:?}");
        }
        // A third-party RAOP receiver keeps the two-second wire depth.
        assert_eq!(setting(of(Family::AirPlay1Only), &d, &b, &none).buffer_ms(), STEADY_BASE_MS);
        // The earlier "buffered stream for single HomePods" makes Steady
        // their default.
        let buffered = Earlier { homepod_buffered: true, ..b };
        assert_eq!(setting(HOMEPOD, &d, &buffered, &none).choice, Some(DelayChoice::Steady));
        // A choice stored for a speaker that has none (a pair) is ignored.
        let s = setting(PAIR, &with(-50, 0, Some(DelayChoice::Steady)), &b, &none);
        assert_eq!((s.choice, s.change_ms), (None, -50));
    }

    /// A HomePod's floor: what it reported it needs plus the margin, else
    /// the floor of its model, never outside the HomePod range.
    #[test]
    fn a_homepods_floor_follows_what_it_reported() {
        assert_eq!(homepod_floor_ms(true, None), 120);
        assert_eq!(homepod_floor_ms(false, None), 135);
        assert_eq!(homepod_floor_ms(true, Some(69)), 119);
        assert_eq!(homepod_floor_ms(false, Some(85)), 135);
        assert_eq!(homepod_floor_ms(false, Some(100)), 150, "a report wins over the model");
        assert_eq!(homepod_floor_ms(true, Some(9_000)), HOMEPOD_MAX_MS);
        assert_eq!(homepod_floor_ms(true, Some(0)), HOMEPOD_NEED_MARGIN_MS);
    }

    /// A HomePod is never asked for less than its floor. A change stored
    /// below it stays as stored and applies as the floor; a press works
    /// from the floor. A floor above the HomePod's own delay holds there
    /// too.
    #[test]
    fn a_homepod_is_never_asked_below_its_floor() {
        let b = Earlier::default();
        let none = Live::default();
        let stored = with(-150, 0, Some(DelayChoice::Short));
        let s = setting(MINI, &stored, &b, &none);
        assert_eq!((s.change_ms, s.delay_ms(), s.floor_ms), (-80, 120, 120));
        assert_eq!(stored.delay_change_ms, -150, "what was stored stays");
        assert_eq!(s.after(Request::Remove(25)), Some((-80, true)));
        assert_eq!(s.after(Request::Add(25)), Some((-55, false)));
        // A pair the same way.
        assert_eq!(setting(PAIR, &with(-150, 0, None), &b, &none).delay_ms(), 135);
        // A HomePod that reported needing 180 ms: nothing can be removed,
        // and it is asked for its floor until more is added than that.
        let needy = Kind::HomePod { buffered_on_steady: false, floor_ms: homepod_floor_ms(true, Some(180)) };
        let s = setting(needy, &with(0, 0, Some(DelayChoice::Short)), &b, &none);
        assert_eq!((s.limits.unwrap().remove_ms, s.delay_ms()), (0, 230));
        assert_eq!(setting(needy, &with(50, 0, Some(DelayChoice::Short)), &b, &none).delay_ms(), 250);
    }

    /// The figure: what is asked, never below a floor, plus what the
    /// receiver adds on AirPlay 1 and the general AirPlay 2 path, and
    /// whether it rests on what was asked or on what the receiver said.
    #[test]
    fn the_figure_counts_what_the_receiver_adds_and_its_floor() {
        use DelayChoice::*;
        let b = Earlier::default();
        let none = Live::default();
        let figure = |kind: Kind, stored: &SpeakerSettings, live: &Live| {
            let s = setting(kind, stored, &b, live);
            (s.figure(), s.figure().with_change(s.change_ms))
        };
        let asked = |own_ms, floor_ms| Figure { own_ms, floor_ms, from: FigureFrom::Asked };
        let said = |own_ms, floor_ms| Figure { own_ms, floor_ms, from: FigureFrom::Reported };
        // Short delay and Steady over realtime play 250 ms later than asked.
        assert_eq!(figure(of(Family::OtherApple), &with(0, 0, Some(Short)), &none), (asked(550, 250), 550));
        assert_eq!(figure(of(Family::OtherApple), &with(-100, 0, Some(Short)), &none), (asked(550, 250), 450));
        assert_eq!(figure(of(Family::OtherApple), &with(0, -300, Some(Steady)), &none), (asked(2250, 250), 1950));
        // A receiver's own minimum below what is asked is a floor only.
        let min = |ms| Live { receiver_min_ms: Some(ms), ..Default::default() };
        assert_eq!(figure(of(Family::OtherApple), &with(0, 0, Some(Short)), &min(100)), (asked(550, 350), 550));
        // Lowered to it, the delay is what the receiver said.
        assert_eq!(figure(of(Family::OtherApple), &with(-200, 0, Some(Short)), &min(100)), (said(550, 350), 350));
        // Above Short delay's own delay, it is what plays.
        assert_eq!(figure(of(Family::OtherApple), &with(0, 0, Some(Short)), &min(500)), (said(550, 750), 750));
        // Asked for more than that, it rests on what was asked again.
        assert_eq!(figure(of(Family::OtherApple), &with(250, 0, Some(Short)), &min(500)), (asked(550, 750), 800));
        // The buffered stream holds its own 2 s.
        let buffered = Live { buffered: Some(true), ..Default::default() };
        assert_eq!(figure(of(Family::OtherApple), &with(0, 0, Some(Steady)), &buffered), (asked(2000, 0), 2000));
        // The HomePod profile plays at its pinned latency, never below the
        // floor; a latency it reported above what was asked is what plays.
        assert_eq!(figure(HOMEPOD, &with(0, 0, Some(Short)), &none), (asked(200, 135), 200));
        assert_eq!(figure(HOMEPOD, &with(-150, 0, Some(Short)), &none), (asked(200, 135), 135));
        assert_eq!(figure(HOMEPOD, &with(0, 0, Some(Short)), &min(250)), (said(200, 250), 250));
        // On Steady over realtime a HomePod takes the general path.
        assert_eq!(figure(HOMEPOD, &with(0, 0, Some(Steady)), &none), (asked(2250, 250), 2250));
        // Elsewhere nothing is added.
        assert_eq!(figure(Kind::Upnp, &with(-50, 0, None), &none), (asked(200, 0), 150));
        let reported = Live { sendspin_own_ms: Some(300), sendspin_add_max_ms: Some(800), ..Default::default() };
        assert_eq!(figure(Kind::Sendspin, &with(0, 0, None), &reported), (said(300, 0), 300));
        assert_eq!(figure(Kind::Sendspin, &with(0, 0, None), &none), (asked(500, 0), 500));
        assert_eq!(RECEIVER_ADDS_MS, 250);
    }

    #[test]
    fn each_choice_keeps_its_own_change() {
        let b = Earlier::default();
        let none = Live::default();
        let s = with(100, -300, Some(DelayChoice::Steady));
        assert_eq!(setting(PLAIN, &s, &b, &none).change_ms, -300);
        assert_eq!(setting(PLAIN, &s, &b, &none).buffer_ms(), 1700);
        let s = with(100, -300, Some(DelayChoice::Short));
        assert_eq!(setting(PLAIN, &s, &b, &none).change_ms, 100);
        assert_eq!(setting(PLAIN, &s, &b, &none).buffer_ms(), 400);
    }

    #[test]
    fn a_press_stops_at_the_limit_and_says_so() {
        let b = Earlier::default();
        let none = Live::default();
        // Remove 100 ms at 150 ms removed on a Sonos: 200 removed, stopped.
        let s = setting(Kind::Upnp, &with(-150, 0, None), &b, &none);
        assert_eq!(s.after(Request::Remove(100)), Some((-200, true)));
        assert_eq!(s.after(Request::Remove(25)), Some((-175, false)));
        assert_eq!(s.after(Request::Add(1500)), Some((1000, true)));
        assert_eq!(s.after(Request::Set(-150)), Some((-150, false)));
        assert_eq!(s.after(Request::Set(-5000)), Some((-200, true)));
        // From 50 removed, Add 25 twice is back at the speaker's own delay.
        let s = setting(Kind::Upnp, &with(-50, 0, None), &b, &none);
        let (once, _) = s.after(Request::Add(25)).unwrap();
        let s = setting(Kind::Upnp, &with(once, 0, None), &b, &none);
        assert_eq!(s.after(Request::Add(25)), Some((0, false)));
        // Nothing can be removed from a Sendspin speaker.
        let s = setting(Kind::Sendspin, &SpeakerSettings::default(), &b, &none);
        assert_eq!(s.after(Request::Remove(25)), Some((0, true)));
    }

    #[test]
    fn a_stored_change_beyond_the_limits_counts_as_the_limit() {
        let b = Earlier::default();
        // A Sendspin speaker whose buffer holds less than what was stored.
        let live = Live { sendspin_own_ms: Some(300), sendspin_add_max_ms: Some(800), ..Default::default() };
        let s = setting(Kind::Sendspin, &with(1000, 0, None), &b, &live);
        assert_eq!((s.own_ms, s.change_ms, s.delay_ms()), (300, 800, 1100));
        // A press works from what applies, not from what was stored.
        assert_eq!(s.after(Request::Remove(25)), Some((775, false)));
    }

    #[test]
    fn the_receivers_own_minimum_limits_short_delay() {
        let b = Earlier::default();
        let live = Live { receiver_min_ms: Some(100), ..Default::default() };
        let s = setting(PLAIN, &with(0, 0, Some(DelayChoice::Short)), &b, &live);
        assert_eq!(s.limits, Some(Limits { remove_ms: 200, add_ms: 699 }));
        // And the delay never reads below it.
        let s = setting(PLAIN, &with(0, -1000, Some(DelayChoice::Steady)), &b, &Live { receiver_min_ms: Some(1500), ..Default::default() });
        assert_eq!(s.delay_ms(), 1500);
    }

    #[test]
    fn the_buffered_stream_on_steady_cant_be_changed() {
        let b = Earlier::default();
        let buffered = Kind::AirPlay { buffered_on_steady: true, family: Family::Unknown };
        let s = setting(buffered, &with(0, -300, Some(DelayChoice::Steady)), &b, &Live::default());
        assert_eq!((s.applies, s.limits, s.delay_ms()), (Err(Unchangeable::KeptBySpeakerOnSteady), None, 2000));
        assert_eq!(s.after(Request::Remove(25)), None);
        // Short delay on the same speaker can.
        let s = setting(buffered, &with(0, 0, Some(DelayChoice::Short)), &b, &Live::default());
        assert_eq!(s.applies, Ok(Applies::Reconnect));
        // What the session runs decides once it plays.
        let d = SpeakerSettings::default();
        let s = setting(buffered, &d, &b, &Live { buffered: Some(false), ..Default::default() });
        assert_eq!(s.applies, Ok(Applies::Reconnect));
        let s = setting(PLAIN, &d, &b, &Live { buffered: Some(true), ..Default::default() });
        assert_eq!(s.applies, Err(Unchangeable::KeptBySpeakerOnSteady));
        let s = setting(Kind::MusicAssistant, &d, &b, &Live::default());
        assert_eq!(s.applies, Err(Unchangeable::MusicAssistant));
    }

    #[test]
    fn storing_a_change_makes_the_delay_the_speakers_own() {
        let b = Earlier { buffer_ms: 1700, ..Earlier::default() };
        let none = Live::default();
        // Nothing stored: the earlier every-speaker buffer gives Steady with
        // 300 ms removed.
        let mut s = SpeakerSettings::default();
        assert_eq!(choice_and_change(PLAIN, &s, &b), (Some(DelayChoice::Steady), -300));
        // Removing 25 ms more keeps it there, as its own.
        store(&mut s, PLAIN, &b, Some(DelayChoice::Steady), -325);
        assert_eq!((s.delay_choice, s.steady_delay_change_ms), (Some(DelayChoice::Steady), -325));
        // Whatever the earlier setting becomes.
        let other = Earlier { buffer_ms: 500, ..b };
        assert_eq!(setting(PLAIN, &s, &other, &none).buffer_ms(), 1675);
        // A switch of choice keeps what the earlier settings gave the other.
        let mut s = SpeakerSettings { airplay_latency_ms: Some(250), ..Default::default() };
        store(&mut s, PLAIN, &b, Some(DelayChoice::Steady), 0);
        assert_eq!((s.delay_change_ms, s.steady_delay_change_ms, s.airplay_latency_ms), (-50, 0, None));
        // A pair has no choice, but its delay is its own too.
        let mut s = SpeakerSettings::default();
        store(&mut s, PAIR, &b, None, -20);
        assert_eq!((s.delay_choice.is_some(), s.delay_change_ms), (true, -20));
        assert_eq!(setting(PAIR, &s, &Earlier { homepod_ms: 900, ..b }, &none).buffer_ms(), 180);
        // Choosing Short on a third-party RAOP receiver stores that choice.
        let mut s = SpeakerSettings::default();
        store(&mut s, of(Family::AirPlay1Only), &Earlier::default(), Some(DelayChoice::Short), -50);
        assert_eq!((s.delay_choice, s.delay_change_ms, s.steady_delay_change_ms), (Some(DelayChoice::Short), -50, 0));
        // Other speakers keep a plain change.
        let mut s = SpeakerSettings::default();
        store(&mut s, Kind::Upnp, &b, None, -50);
        assert_eq!((s.delay_choice, s.delay_change_ms), (None, -50));
    }

    #[test]
    fn milliseconds_and_frames() {
        assert_eq!(ms_to_frames(25), 1102);
        assert_eq!(ms_to_frames(-100), -4410);
        assert_eq!(frames_to_ms(1102), 25);
        assert_eq!(frames_to_ms(-4410), -100);
        assert_eq!(frames_to_ms(22), 0);
        assert_eq!(frames_to_ms(23), 1);
    }
}
