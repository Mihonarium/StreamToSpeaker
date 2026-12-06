//! The facts used by the panel and the views by the clock.

use std::borrow::Cow;

use super::facts::{
    Applies, CutOutOffer, DelayRange, DelaySteps, NetworkSeen, NoticeFacts, PcOutput, Progress, SearchFacts,
    SpeakerDelay, SpeakerKind, VolumeFacts,
};
use super::situation::{RowState, Situation, Spot, WayChoice};
use super::state::{PcOutputId, SpeakerId};
use super::text::{t, Lang};

/// Everything the surfaces show, as facts without words.
#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub lang: Lang,
    pub connection: u64,
    pub(crate) playback_issue: Option<PlaybackIssue>,
    pub attempt: Option<u64>,
    pub situation: Situation,
    /// The Windows sign-in entry, read while the final welcome page is visible.
    pub start_at_sign_in: bool,
    /// Apps Windows sees using our output device, while its usual output devices are on the PC.
    pub apps_on_ours: Option<Vec<String>>,
    /// Windows' enabled outputs, in list order.
    pub outputs: Vec<PcOutput>,
    /// Visible speakers, in list order.
    pub speakers: Vec<SpeakerSeen>,
    /// Speakers that have no row but that a note can name: a Sonos room
    /// inside another room's group.
    pub unlisted: Vec<(SpeakerId, String)>,
    pub volume: VolumeFacts,
    /// Progress of a delay change at the current place.
    pub progress: Progress,
    pub steps: DelaySteps,
    pub search: SearchFacts,
    /// This PC's network connections, with the names Windows has for them.
    pub networks: Vec<NetworkSeen>,
    pub repair: RepairNow,
    /// What the notice line can say.
    pub notices: NoticeFacts,
}

/// What the current connection tells us while Windows has sound for this speaker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackIssue {
    Disconnected,
    NoReader,
    OtherReader,
    ClockNotReached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakerSeen {
    pub id: SpeakerId,
    pub name: String,
    pub kind: SpeakerKind,
    /// Available ways in order of increasing delay.
    pub ways: Vec<WaySeen>,
    /// The active way or the one a click will use.
    pub way: WayChoice,
    /// Last AirPlay choice when the speaker offers both.
    pub airplay: Option<WayChoice>,
    pub realtime: RealtimeSeen,
    pub carried_delay: bool,
    /// The identity the speaker uses for its AirPlay password.
    pub airplay_id: Option<SpeakerId>,
    pub needs_airplay_password: bool,
    /// Played on from this PC before.
    pub used_here: bool,
    pub last_used: Option<u64>,
    /// Shown only to distinguish two rows with the same name.
    pub address: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RealtimeSeen {
    pub heard: Option<crate::airplay::record::Heard>,
    pub back_to_buffered: bool,
    pub failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaySeen {
    pub way: WayChoice,
    pub delay: SpeakerDelay,
    pub range: DelayRange,
    pub adjustment_floor_ms: u32,
    pub applies: Applies,
    /// What the app offers after the sound cut out on this way, until it is
    /// taken, closed or the delay is changed.
    pub offer: Option<CutOutOffer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairNow {
    Unavailable,
    NotAsked,
    TurnedOff,
    TurnOnFailed,
    Running,
    Worked,
    DidntWork,
    FilesChanged,
    NoRecord,
    NotApproved,
}

impl WaySeen {
    pub(crate) fn setting_range(&self, lang: Lang, speaker: &str) -> String {
        let (min, max) = self.shown_bounds();
        t!(lang, SetDelayRange, speaker = speaker, min = min, max = max)
    }

    pub(crate) fn shown_bounds(&self) -> (u32, u32) {
        let (min, max) = self.bounds();
        (self.delay.shown_setting(min), self.delay.shown_setting(max))
    }

    pub fn bounds(&self) -> (u32, u32) {
        let min = self.delay.own_ms.saturating_sub(self.range.max_removed_ms).max(self.adjustment_floor_ms);
        (min, self.delay.own_ms.saturating_add(self.range.max_added_ms).max(min))
    }
}

impl SpeakerSeen {
    pub(crate) fn reported_silent(&self, way: WayChoice) -> bool {
        way == WayChoice::AirPlayShort && self.realtime.heard == Some(crate::airplay::record::Heard::Silent)
    }

    pub fn offers(&self, way: WayChoice) -> bool {
        self.ways.iter().any(|w| w.way == way)
    }

    pub(crate) fn display_name(&self, lang: Lang) -> Cow<'_, str> {
        if self.id.is_music_assistant() {
            Cow::Owned(t!(lang, MaName))
        } else {
            Cow::Borrowed(&self.name)
        }
    }

    pub(super) fn row_name(&self, scene: &Scene) -> String {
        let name = self.display_name(scene.lang);
        if let Some(address) = &self.address {
            if scene
                .speakers
                .iter()
                .any(|other| other.id != self.id && other.display_name(scene.lang) == name)
            {
                return t!(
                    scene.lang,
                    RowWithAddress,
                    name = name.as_ref(),
                    address = address
                );
            }
        }
        name.into_owned()
    }

    /// The AirPlay way a speaker that is on its own way can be switched to:
    /// the one it last used by AirPlay, else the steadier one it offers.
    pub fn airplay_way(&self) -> Option<WayChoice> {
        if self.way != WayChoice::Native {
            return None;
        }
        let offers = |way: WayChoice| self.offers(way) && !self.reported_silent(way);
        self.airplay
            .filter(|way| offers(*way))
            .or_else(|| [WayChoice::AirPlaySteady, WayChoice::AirPlayShort].into_iter().find(|way| offers(*way)))
    }

    pub(super) fn row_state(&self, scene: &Scene) -> RowState {
        scene
            .situation
            .speaker(&self.id)
            .map_or(RowState::Plain, |s| s.state)
    }
}

impl RowState {
    pub(crate) fn grey(self) -> bool {
        matches!(self, Self::NotFound | Self::CantPlay | Self::RepairFirst | Self::PairWaiting { .. })
    }
}

/// Compare decimal runs by magnitude, including numbers too long for an integer.
fn by_name(mut a: &str, mut b: &str) -> std::cmp::Ordering {
    while let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) {
        let order = if x.is_ascii_digit() && y.is_ascii_digit() {
            let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
            let (left, rest) = a.split_at(digits(a));
            let (right, tail) = b.split_at(digits(b));
            a = rest;
            b = tail;
            let left = left.trim_start_matches('0');
            let right = right.trim_start_matches('0');
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        } else {
            a = &a[x.len_utf8()..];
            b = &b[y.len_utf8()..];
            x.cmp(&y)
        };
        if !order.is_eq() { return order; }
    }
    a.len().cmp(&b.len())
}

impl Scene {
    pub(crate) fn ordered_speakers(&self) -> Vec<&SpeakerSeen> {
        let mut rows: Vec<_> = self.speakers.iter()
            .map(|s| (s, s.row_name(self).to_lowercase())).collect();
        rows.sort_by(|(a, x), (b, y)| a.id.is_music_assistant().cmp(&b.id.is_music_assistant())
            .then_with(|| by_name(x, y)).then_with(|| a.id.cmp(&b.id)));
        rows.into_iter().map(|(speaker, _)| speaker).collect()
    }

    pub(crate) fn speaker(&self, id: &SpeakerId) -> Option<&SpeakerSeen> {
        self.speakers.iter().find(|s| &s.id == id)
    }

    pub fn speaker_name(&self, id: &SpeakerId) -> String {
        if id.is_music_assistant() {
            t!(self.lang, MaName)
        } else {
            self.speaker(id)
                .map(|s| s.row_name(self))
                .or_else(|| self.unlisted.iter().find(|(k, _)| k == id).map(|(_, name)| name.clone()))
                .unwrap_or_else(|| t!(self.lang, KindSpeaker))
        }
    }

    /// The place in the middle of a sentence.
    pub(crate) fn place_name(&self) -> String {
        match &self.situation.spot {
            Spot::ThisPc(_) => t!(self.lang, ThisPcInSentence),
            Spot::Speaker(id) => self.speaker_name(id),
        }
    }

    pub(crate) fn output(&self, id: Option<&PcOutputId>) -> Option<&PcOutput> {
        id.and_then(|id| self.outputs.iter().find(|output| &output.id == id))
    }

    /// The name an output is shown by: its own name ("Speakers"), or
    /// Windows' full name, which adds the device, while another output
    /// has the same name.
    pub(crate) fn output_label(&self, output: &PcOutput) -> String {
        output.label_among(&self.outputs)
    }
}
