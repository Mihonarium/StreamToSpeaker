//! Observations shared by the place driver, views and settings.
use super::situation::ConnKind;
use super::state::{PcOutputId, SpeakerId};
/// One of Windows' sound outputs, with Windows' own names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcOutput {
    pub id: PcOutputId,
    /// Windows' full name, e.g. "Speakers (Realtek Audio)".
    pub friendly: String,
    /// The endpoint's own name, e.g. "Speakers", "Headphones".
    pub name: String,
    /// The device it belongs to, e.g. "Realtek Audio".
    pub device: String,
    pub kind: OutputKind,
}

impl PcOutput {
    /// The name it is shown by among `outputs`: its own name ("Speakers"),
    /// or Windows' full name, which adds the device, while another output
    /// has the same name.
    pub(crate) fn label_among(&self, outputs: &[PcOutput]) -> String {
        let shared = outputs.iter().filter(|o| o.name == self.name).count() > 1;
        if self.name.is_empty() || (shared && !self.friendly.is_empty()) {
            self.friendly.clone()
        } else {
            self.name.clone()
        }
    }
}

/// One of this PC's network connections, as Windows describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkSeen {
    /// Windows' id of the adapter it is on, where known.
    pub adapter: Option<String>,
    /// The network's name: a Wi-Fi network's own, or the one Windows gave
    /// it.
    pub name: Option<String>,
    /// Whether Windows treats it as a private network (`true`) or a public
    /// one (`false`); `None` where it can't be told or is neither.
    pub private: Option<bool>,
    pub kind: ConnKind,
    /// Its adapter is a VPN's tunnel, as far as Windows' description of it
    /// says.
    pub vpn: bool,
}

/// What an output is, for its icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    Speakers,
    Headphones,
    /// A monitor or TV over HDMI or DisplayPort.
    Display,
    Other,
}

/// A speaker, group or pair the app knows.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerFacts {
    pub id: SpeakerId,
    /// The name as the speaker's own app shows it (or the person's *Show
    /// as* name).
    pub name: String,
    /// Its own name, without *Show as*: kept as the name it was last seen
    /// under.
    pub own_name: String,
    pub kind: SpeakerKind,
    /// Its network address, shown only when two entries share a name.
    pub address: String,
    pub presence: Presence,
    /// Played on from this PC before.
    pub used_here: bool,
    pub hidden: bool,
    pub advertises_password: bool,
    /// The same speaker reached another way (a Sonos speaker by its own
    /// protocol and by AirPlay): the two are listed next to each other.
    pub twin: Option<SpeakerId>,
    /// When it was last played on from this PC, as a number that grows with
    /// time; of two ways to one speaker, the one used last is listed first.
    pub last_used: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeakerKind {
    Sonos,
    /// A Sonos stereo pair: two speakers that play as one room.
    SonosPair,
    SonosGroup,
    HomePod,
    HomePodPair,
    AppleTv,
    /// Any other AirPlay speaker.
    AirPlay,
    Sendspin,
    /// Any other network speaker; `maker` is its manufacturer's name when
    /// it reports one ("Denon").
    Other { maker: Option<String> },
}

/// The speaker's delay as rows show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeakerDelay {
    /// The speaker's own delay with nothing removed or added, in ms: what
    /// it plays at as far as the app knows, what its receiver adds to what
    /// is asked included (see `from`).
    pub own_ms: u32,
    /// What the person removed (negative) or added, in ms; the target when
    /// a change is still being applied.
    pub change_ms: i32,
    /// The least it plays at whatever is removed, in ms: the floor its
    /// receiver imposes (with what the receiver adds); 0 for none.
    pub floor_ms: u32,
    /// What the figure rests on.
    pub from: DelayFrom,
}

/// What a speaker's delay figure rests on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DelayFrom {
    /// What this PC asks the speaker for, with what its receiver is known
    /// to add: an estimate.
    #[default]
    Asked,
    /// What the speaker reported about itself: a latency of its own at or
    /// above what this PC asks for, or a Sendspin speaker's own buffer.
    Reported,
    /// Listening estimate at the current adjustment.
    Measured(u32),
}

impl SpeakerDelay {
    /// A delay of `own_ms` that rests on what is asked, with nothing
    /// removed or added and no floor.
    pub fn asked(own_ms: u32) -> Self {
        SpeakerDelay { own_ms, change_ms: 0, floor_ms: 0, from: DelayFrom::Asked }
    }

    /// The delay with the change, never below the floor.
    pub(crate) fn total_ms(self) -> i64 {
        i64::from(crate::delay::Figure::adjusted(self.own_ms, self.floor_ms, self.change_ms))
    }

    /// The number on the speaker page and in both exact editors.
    pub(crate) fn shown_ms(self) -> u32 {
        match self.from {
            DelayFrom::Measured(ms) => ms,
            _ => self.total_ms() as u32,
        }
    }

    /// Distance from the adjustable setting to the listening estimate.
    fn listening_offset(self) -> i64 {
        match self.from {
            DelayFrom::Measured(ms) => i64::from(ms) - i64::from(self.own_ms) - i64::from(self.change_ms),
            _ => 0,
        }
    }

    pub(crate) fn shown_setting(self, setting: u32) -> u32 {
        (i64::from(setting) + self.listening_offset()).clamp(0, u32::MAX.into()) as u32
    }

    pub(crate) fn exact_step(self, shown: u32) -> DelayStep {
        let change = i64::from(shown) - self.listening_offset() - i64::from(self.own_ms);
        DelayStep::SetTotal(change.clamp(i32::MIN.into(), i32::MAX.into()) as i32)
    }
}

/// What the app offers on a way of playing to a speaker after the sound
/// cut out there (it never changes a delay itself), until the offer is
/// taken or closed (`Command::DelayOffer`) or the delay is changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutOutOffer {
    /// Add this much delay back, in ms.
    Add { ms: u32 },
    /// An AirPlay speaker on its short delay: switch to its steadier way.
    UseSteady,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Found,
    /// Remembered, not found right now.
    NotFound,
    /// Announced, with no supported transport.
    CantPlay,
    /// A stereo pair with `found` of its `of` HomePods present: it can't
    /// play until they all are.
    WaitingForPair { found: u8, of: u8 },
}

/// The search for speakers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchFacts {
    pub phase: SearchPhase,
    pub searching: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchPhase {
    /// All speaker searches are off for this run.
    Off,
    /// Speakers were found (or the search isn't news).
    #[default]
    Found,
    /// Searching, nothing found yet (the first 10 seconds).
    Looking,
    /// Nothing found after 10 seconds.
    NoneFound,
}
/// What the notice line above the panel's links can say, as facts. The
/// panel shows the first that applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticeFacts {
    pub listening: Option<ListeningNotice>,
    /// The network adapter the app is set to look for speakers on isn't
    /// connected, so the app isn't looking: the adapter's name.
    pub adapter_off: Option<String>,
    /// A newer version is on offer and its line isn't hidden.
    pub update: Option<UpdateOffer>,
    /// The version the app was updated to, until its line is closed or its
    /// release notes opened.
    pub updated_to: Option<String>,
    /// The line about donations is due: two weeks after the app first
    /// played on a speaker, then at most once a month.
    pub donation_due: bool,
    pub settings_save: Option<SettingsNotice>,
    pub settings_load: Option<SettingsNotice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsNotice {
    pub text: String,
    pub open: Option<super::command::Open>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListeningState { Playing, Refused, Allowed, AllowedWhilePlaying, Blocked, AllAllowed, OthersBlocked }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningNotice {
    /// The device has an open stream reader. Admission alone can also produce a notice.
    pub reading: bool,
    pub part_of: bool,
    pub speaker: SpeakerId,
    pub session: u64,
    pub address: crate::stream_gate::Peer,
    pub name: Option<String>,
    pub temporary: bool,
    pub state: ListeningState,
    pub more: usize,
    pub ambiguous: bool,
}

/// A newer version than the one that runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOffer {
    pub progress: crate::update_install::Progress,
    pub stopped: Option<crate::update_install::Stop>,
    pub version: String,
    /// *Update now* installs it here; otherwise its download page opens.
    pub installs_here: bool,
}

/// Volume levels the Now card may show; the state decides whose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeFacts {
    /// A group whose slider controls only its leading room.
    pub room_only: Option<String>,
    /// This PC's output, when its level can be read.
    pub pc: Option<Level>,
    /// The current speaker's own level, or the level sent to Music
    /// Assistant.
    pub place: Option<Level>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level {
    /// 0–100.
    pub value: u8,
    pub muted: bool,
    /// The speaker's volume limit, shown as a tick.
    pub limit: Option<u8>,
}

impl Level {
    pub const fn at(value: u8) -> Self {
        Level { value, muted: false, limit: None }
    }
}

/// The delay control's facts for the speaker being played on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayFacts {
    pub speaker: SpeakerId,
    pub range: DelayRange,
    pub applies: Applies,
    /// Short delay or Steady, for AirPlay speakers and single HomePods.
    pub choice: Option<ChoiceFacts>,
    pub progress: Progress,
    pub note: Option<DelayNote>,
}

/// How far the delay can go from the speaker's own, in ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelayRange {
    pub max_removed_ms: u32,
    pub max_added_ms: u32,
}

/// How a change reaches the speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applies {
    /// While playing, without a gap (Sonos and other UPnP speakers).
    Live,
    /// By reconnecting: a few seconds of silence (AirPlay, HomePods,
    /// Sendspin until it takes changes live).
    Reconnect,
    /// Not at all yet: an AirPlay speaker on Steady reached over AirPlay 2.
    Fixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DelayChoice {
    Short,
    Steady,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChoiceFacts {
    pub current: DelayChoice,
    /// The speaker's delay on Steady and on Short delay, with nothing
    /// removed or added, in ms.
    pub steady_ms: u32,
    pub short_ms: u32,
}

/// A change on its way to the speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Settled,
    /// Being applied while playing; `to_go_ms` is still to remove
    /// (negative) or to add.
    Live { to_go_ms: i32 },
    /// Waiting the moment before the reconnect that applies it.
    ReconnectPending,
    /// The reconnect is running.
    Reconnecting,
}

/// Something to say under the delay buttons that the numbers alone don't
/// show. Each lasts until the next change, or while it is true; the engine
/// drops it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayNote {
    /// The speaker didn't accept `tried_ms`; the change is back to
    /// `back_to_ms`.
    NotAccepted { tried_ms: i32, back_to_ms: i32 },
    /// It ran dry soon after a removal with `with_ms`; some went back.
    DroppedOut { with_ms: i32, back_to_ms: i32 },
    /// The delay choice was just switched; the other choice keeps
    /// `other_kept_ms`.
    ChoiceSwitched { other_kept_ms: i32 },
}

/// The delay buttons' step sizes (usually 25 and 100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelaySteps {
    pub small_ms: u32,
    pub large_ms: u32,
}

impl Default for DelaySteps {
    fn default() -> Self {
        DelaySteps { small_ms: 25, large_ms: 100 }
    }
}


use super::DelayStep;
/// What a press does: the change after it, stopped at the speaker's limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pressed {
    pub before_ms: i32,
    pub after_ms: i32,
    /// The step wanted to go past a limit and stopped at it.
    pub stopped_at_limit: bool,
}

/// What `step` does to a change of `before_ms` within `range`. A step that
/// would pass a limit stops at it; one that starts beyond a limit (the
/// range shrank) never moves further past it.
pub fn press(range: DelayRange, before_ms: i32, step: DelayStep) -> Pressed {
    let lower = -(range.max_removed_ms as i64);
    let upper = range.max_added_ms as i64;
    let before = before_ms as i64;
    let (target, after) = match step {
        DelayStep::Remove(ms) => {
            let target = before - ms as i64;
            (target, if target >= lower { target } else { lower.min(before) })
        }
        DelayStep::Add(ms) => {
            let target = before + ms as i64;
            (target, if target <= upper { target } else { upper.max(before) })
        }
        DelayStep::SetTotal(total) => {
            let target = total as i64;
            (target, target.clamp(lower, upper))
        }
        DelayStep::Reset => (0, 0),
    };
    Pressed { before_ms, after_ms: after as i32, stopped_at_limit: after != target }
}
