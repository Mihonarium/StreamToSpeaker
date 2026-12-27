//! The four parts of the panel, and the notice line above its links.

use super::command::{Command, DelayStep, NoticeKind, Open, VolumeOwner};
use super::facts::press;
use super::facts::{Applies, Progress, SearchPhase, SpeakerDelay, SpeakerKind};
use super::notes;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowIcon {
    Pc,
    Headphones,
    Display,
    Speaker,
    Group,
    HomePodPair,
    Tv,
    MusicAssistant,
}

use super::scene::{RepairNow, Scene, SpeakerSeen, WaySeen};
use super::situation::{
    Ahead, Away, Cause, Doing, Picking, Popup, RowState, Spot, Standing, SwitchBy, WayChoice,
};
use super::state::{Place, SpeakerId};
use super::text::{t, Lang, Number};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Panel {
    pub place: PlacePart,
    pub list: ListPart,
    pub about: About,
    /// The line above the links, while there is something to say there.
    pub notice: Option<NoticeLine>,
    pub links: [Act; 3],
}
/// Something in the background (such as a newer version), in one line above the links: at most one at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeLine {
    pub kind: NoticeKind,
    pub mark: Option<Mark>,
    pub text: String,
    /// What to do about it.
    pub link: Option<Act>,
    pub other_links: Vec<Act>,
    /// The ×, named by what it does.
    pub close: Option<Act>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacePart {
    pub name: String,
    pub output: Option<String>,
    pub state: StateLine,
    pub volume: Option<VolumeView>,
}
impl PlacePart {
    pub(crate) fn whole_pc_is_playing(&self, scene: &Scene) -> bool {
        self.state.sign == Sign::Bars && !scene.situation.only_some_apps
            && !scene.situation.standing.iter().any(|s| matches!(s, Standing::AppElsewhere { .. }))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeView {
    /// Absent only on a dimmed PC slider with no output to control.
    pub owner: Option<VolumeOwner>,
    pub level: u8,
    pub muted: bool,
    /// What the place of the number shows: the level, or *Muted*.
    pub number: String,
    /// The word it shows while muted, so that it keeps one width either way.
    pub muted_text: String,
    pub limit: Option<u8>,
    pub spoken: String,
    pub tip: Option<String>,
    pub mute_spoken: String,
    pub dimmed: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateLine {
    pub sign: Sign,
    pub text: String,
    pub link: Option<Act>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sign {
    /// Nothing plays there: the bars at rest.
    Still,
    /// Sound plays there: the bars, moving.
    Bars,
    Spinner,
    SpinnerWarn,
    /// The place can't play now: the warning mark.
    Warn,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Act {
    pub label: String,
    pub spoken: Option<String>,
    pub command: Command,
}
impl Act {
    pub(super) fn new(label: String, command: Command) -> Self {
        Self {
            label,
            spoken: None,
            command,
        }
    }
    pub(super) fn open(label: String, page: Open) -> Self {
        Self::new(label, Command::Open(page))
    }
    pub(super) fn spoken(mut self, spoken: String) -> Self {
        self.spoken = Some(spoken);
        self
    }
}
/// This PC, then every speaker, in the order the app lists them: none is
/// ever folded away behind a click.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPart {
    pub this_pc: PcRow,
    pub rows: Vec<Row>,
    pub search: Option<SearchLine>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcRow {
    pub name: String,
    pub spoken: String,
    pub output: String,
    pub marked: bool,
    pub command: Option<Command>,
    pub tooltip: Option<String>,
    pub outputs: Vec<OutputRow>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRow {
    pub available: bool,
    pub name: String,
    pub spoken: String,
    pub tooltip: String,
    pub marked: bool,
    pub command: Command,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub place: Place,
    pub icon: RowIcon,
    pub name: String,
    pub state: RowState,
    pub text: Option<String>,
    pub mark: Option<Mark>,
    pub link: Option<Act>,
    pub grey: bool,
    pub marked: bool,
    pub command: Option<Command>,
    pub tooltip: Option<String>,
    pub gear: Act,
    pub spoken: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchLine {
    pub text: String,
    pub spinner: bool,
    pub link: Option<Act>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum About {
    Delay(DelayControls),
    Search(SearchLine),
    Note(NoteView),
    Question(QuestionView),
    Line { text: String, link: Option<Act> },
    Empty,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteView {
    pub mark: Mark,
    pub title: String,
    pub sentence: String,
    pub button: Option<Act>,
    /// The ×, with its name.
    pub close: Option<Act>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Warn,
    Info,
    Busy,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionView {
    pub title: String,
    pub sentence: String,
    pub yes: Act,
    pub no: Act,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayControls {
    pub speaker: SpeakerId,
    pub head: DelayHead,
    pub rows: Vec<DelayRow>,
    pub recovery: Option<(String, Act)>,
    pub offer: Option<Act>,
    pub reset: Option<Act>,
    pub line: Option<String>,
    pub dimmed: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DelayHead {
    One(Figured),
    Ways { label: String, lines: Vec<WayLine> },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Figured {
    pub before: String,
    pub figure: String,
    pub after: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WayLine {
    pub way: WayChoice,
    pub chosen: bool,
    pub name: String,
    pub gives: Figured,
    pub history: Vec<String>,
    pub command: Option<Command>,
    pub connecting: Option<Act>,
    pub spoken: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayRow {
    pub question: String,
    pub verb: String,
    pub small: Act,
    pub large: Act,
    pub enabled: bool,
    /// The large step is offered too. Not where no more than the small
    /// step is left before the limit: it could only do what the small
    /// button does, and would be that button a second time. It stays in
    /// its place, greyed, under its usual amount.
    pub large_enabled: bool,
}

pub fn panel(scene: &Scene) -> Panel {
    let lang = scene.lang;
    let mut list = list(scene);
    let place = place_part(scene);
    let mut about = about(scene, &list);
    if matches!(about, About::Empty) {
        if let Some(search) = list.search.take() { about = About::Search(search); }
    }
    let notice = notice(scene, &place, &list, &about);
    Panel {
        place,
        about,
        list,
        notice,
        links: [
            Act::open(
                t!(lang, CantHear),
                Open::CantHear(scene.situation.place_speaker().or_else(|| scene.situation.note.as_ref()
                    .filter(|n| n.shows() && (n.failure() || n.available_again)).map(|n| n.cause.speaker())).cloned()),
            ),
            Act::open(t!(lang, SpeakerMissing), Open::SpeakerMissing(None)),
            Act::open(t!(lang, Settings), Open::Settings),
        ],
    }
}

pub(super) fn place_part(scene: &Scene) -> PlacePart {
    let lang = scene.lang;
    let (name, output, owner, level) = match &scene.situation.spot {
        Spot::ThisPc(id) => (
            t!(lang, ThisPc),
            scene.output(id.as_ref()).map(|o| scene.output_label(o)),
            scene.situation.pc_volume_output().cloned().map(VolumeOwner::PcOutput),
            scene.volume.pc,
        ),
        Spot::Speaker(id) => (
            scene.speaker_name(id),
            None,
            Some(if id.is_music_assistant() {
                VolumeOwner::MusicAssistant
            } else {
                VolumeOwner::Speaker(id.clone())
            }),
            scene.volume.place,
        ),
    };
    let volume_name = scene.volume.room_only.as_deref().unwrap_or(&name);
    let volume = level.map(|level| VolumeView {
        dimmed: owner.is_none(),
        owner,
        level: level.value,
        muted: level.muted,
        number: if level.muted { t!(lang, VolumeMuted) } else { t!(lang, VolumeNumber, level = level.value) },
        muted_text: t!(lang, VolumeMuted),
        limit: level.limit,
        spoken: if scene.situation.place_speaker().is_some_and(SpeakerId::is_music_assistant) {
            t!(lang, MaLevelSpoken)
        } else if let Some(limit) = level.limit {
            t!(lang, PlaceVolumeLimited, place = volume_name, limit = limit)
        } else { t!(lang, PlaceVolume, place = volume_name) },
        tip: if scene.situation.place_speaker().is_some_and(SpeakerId::is_music_assistant) {
            Some(t!(lang, MaLevelSpoken))
        } else { level.limit.map(|limit| {
            if scene.volume.room_only.is_none() && scene.situation.place_speaker().and_then(|id| scene.speaker(id)).is_some_and(|s| s.kind == SpeakerKind::SonosGroup) {
                t!(lang, VolumeLimitGroupTip, speaker = volume_name, limit = limit)
            } else { t!(lang, VolumeLimitTip, speaker = volume_name, limit = limit) }
        }) },
        mute_spoken: if level.muted {
            t!(lang, UnmutePlace, place = volume_name)
        } else {
            t!(lang, MutePlace, place = volume_name)
        },
    });
    let mut state = state_line(scene);
    if state.sign == Sign::Bars {
        let quiet = level.and_then(|l| {
            if l.muted { Some(t!(lang, VolumeMuted)) }
            else if l.value == 0 { Some(t!(lang, PlayingAtZero)) }
            else { None }
        });
        if let Some(quiet) = quiet {
            state.sign = Sign::Still;
            state.text = lang.join_parts(&[state.text, quiet]);
        }
    }
    PlacePart {
        name,
        output,
        volume,
        state,
    }
}

fn state_line(scene: &Scene) -> StateLine {
    let lang = scene.lang;
    let sit = &scene.situation;
    let line = |sign, text| StateLine {
        sign,
        text,
        link: None,
    };
    if let Some(id) = sit.place_speaker() {
        if matches!(sit.doing, Doing::Trying | Doing::Connecting) {
            let ahead = sit
                .note
                .as_ref()
                .filter(|n| n.ahead == Some(Ahead::Connecting));
            let mut state = match ahead.map(|n| &n.cause) {
                Some(Cause::NetworkLost { .. }) => {
                    line(Sign::SpinnerWarn, t!(lang, RetryNoNetwork))
                }
                Some(Cause::NotRespondingAtStart {
                    why: Away::NoNetwork,
                    ..
                }) => line(Sign::SpinnerWarn, t!(lang, WaitForNetwork)),
                None if sit.doing == Doing::Connecting => line(Sign::Spinner, t!(lang, Connecting)),
                _ => line(Sign::SpinnerWarn, t!(lang, RetryNotResponding)),
            };
            state.link = sit.can_cancel_connection().then(|| cancel_connecting(lang, &scene.speaker_name(id)));
            return state;
        }
        if sit
            .standing
            .iter()
            .any(|s| matches!(s, Standing::CantReadSound { .. }))
        {
            return line(Sign::Warn, t!(lang, RowCantReadSound));
        }
        if sit.standing.iter().any(|s| matches!(s, Standing::PausedAtSpeaker { .. })) {
            return line(Sign::Still, t!(lang, PausedOnSpeaker));
        }
        // The speaker plays again, and a player its pause stopped is still
        // paused: that player, not the speaker.
        if let Some(app) = sit.standing.iter().find_map(|s| match s {
            Standing::PausedPlayer { app, .. } => Some(app),
            _ => None,
        }) {
            return line(Sign::Still, t!(lang, PausedOnPc, app = app.as_str()));
        }
        if sit.standing.contains(&Standing::MusicAssistantNotConnected) {
            return line(Sign::Warn, t!(lang, RowNotConnected));
        }
        if sit.standing.contains(&Standing::MusicAssistantNotStarted) {
            return line(Sign::Still, t!(lang, NotPlayingYet));
        }
        if let Some(away) = sit.away {
            return line(
                Sign::Warn,
                match away {
                    Away::NotResponding => t!(lang, NotResponding),
                    Away::BlockedHere => t!(lang, RowBlockedHere),
                    // The app doesn't look for Music Assistant: it connects to the app.
                    Away::NotFound if sit.place_speaker().is_some_and(|id| id.is_music_assistant()) => t!(lang, RowNotConnected),
                    Away::NotFound => t!(lang, RowNotFoundShort),
                    Away::NoNetwork => t!(lang, NoNetworkConnection),
                },
            );
        }
        if let Some(issue) = &scene.playback_issue {
            use super::scene::PlaybackIssue;
            let name = scene.speaker_name(id);
            let text = match issue {
                PlaybackIssue::Disconnected => t!(lang, RowNotConnected),
                PlaybackIssue::NoReader | PlaybackIssue::ClockNotReached => t!(lang, NotPlayingYet),
                PlaybackIssue::OtherReader => t!(lang, SetCheckConnected, speaker = &name),
            };
            return StateLine { sign: Sign::Warn, text, link: Some(Act::open(t!(lang, Why), Open::CantHear(Some(id.clone())))) };
        }
        if sit.doing == Doing::Playing && scene.speaker(id).is_some_and(|s| s.reported_silent(s.way)) {
            return line(Sign::Still, t!(lang, SetCheckCantTell, speaker = &scene.speaker_name(id)));
        }
        if let Some(Standing::AppElsewhere { app, .. }) = sit
            .standing
            .iter()
            .find(|s| matches!(s, Standing::AppElsewhere { .. }))
        {
            let state = match sit.doing {
                Doing::Playing => Some((Sign::Bars, t!(lang, PlayingExcept, app = app))),
                Doing::NothingPlaying => Some((Sign::Still, t!(lang, AppPlaysOnPc, app = app))),
                _ => None,
            };
            if let Some((sign, text)) = state {
                return StateLine {
                    sign,
                    text,
                    link: Some(Act::open(t!(lang, Why), Open::CantHear(Some(id.clone())))),
                };
            }
        }
        if let Some(Standing::OnlySomeApps { none_playing, apps }) = sit.standing.iter().find(|s| matches!(s, Standing::OnlySomeApps { .. })) {
            if *none_playing {
                return StateLine {
                    sign: Sign::Still,
                    text: t!(lang, OnlyChosenApps),
                    link: Some(Act::open(t!(lang, ChooseApps), Open::VolumeMixer)),
                };
            }
            if sit.doing == Doing::Playing {
                let words = match apps.as_slice() {
                    [app] => t!(lang, PlayingApps, apps = app),
                    [first, second] => t!(lang, PlayingTwoApps, first = first, second = second),
                    _ => t!(lang, PlayingChosenApps),
                };
                return line(Sign::Bars, words);
            }
        }
        if sit.doing == Doing::Playing {
            if let Some(Standing::RoomJoined { room }) = sit.standing.iter().find(|s| matches!(s, Standing::RoomJoined { .. })) {
                return line(Sign::Bars, t!(lang, PlayingInJoinedRoom, room = room));
            }
        }
    }
    if let Some(output) = sit.standing.iter().find_map(|s| match s {
        Standing::SoundOnOutput(id) => scene.output(Some(id)),
        _ => None,
    }) {
        return line(Sign::Still, t!(lang, SoundOnOutput, output = &scene.output_label(output)));
    }
    match sit.doing {
        Doing::Playing => line(Sign::Bars, t!(lang, Playing)),
        Doing::NothingToPlayOn | Doing::OutputWontPlay if sit.place_speaker().is_none() => {
            let listed = sit.doing == Doing::OutputWontPlay && scene.output(sit.pc_output.as_ref()).is_some();
            StateLine { sign: Sign::Warn, text: if listed { t!(lang, OutputWontPlay) } else { t!(lang, NothingToPlayOn) },
                link: Some(Act::open(t!(lang, Why), Open::CantHear(None))) }
        }
        _ => line(Sign::Still, t!(lang, NothingPlaying)),
    }
}

pub(super) fn switch(place: Place) -> Command {
    Command::Switch { place, way: None }
}

fn cancel_on_place(scene: &Scene) -> Option<Command> {
    scene.situation.can_cancel_connection().then_some(Command::CancelSwitch)
}

fn pc_row(scene: &Scene) -> PcRow {
    let lang = scene.lang;
    let output_id = scene.situation.pc_output.as_ref();
    let marked = scene.situation.place_speaker().is_none();
    let outputs = if scene.outputs.len() > 1 {
        scene
            .outputs
            .iter()
            .map(|o| {
                let current = scene.situation.plays_on_output(&o.id);
                let name = scene.output_label(o);
                OutputRow {
                    available: true,
                    spoken: t!(lang, PcOutputEntry, output = &name),
                    tooltip: if current { o.friendly.clone() } else { t!(lang, SwitchToPcOutput, output = &o.friendly) },
                    marked: current,
                    name,
                    command: Command::SwitchOutput(o.id.clone()),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let output = scene.output(output_id).map(|o| scene.output_label(o))
        .unwrap_or_else(|| t!(lang, NoOutputConnected));
    PcRow {
        name: t!(lang, ThisPc),
        spoken: if !marked || outputs.is_empty() { t!(lang, PcRowWithOutput, output = &output) } else { t!(lang, ThisPc) },
        output,
        marked,
        command: if marked {
            cancel_on_place(scene)
        } else {
            scene.situation.can_switch_to_pc().then(|| switch(Place::ThisPc))
        },
        tooltip: scene.situation.can_switch_to_pc().then(|| t!(lang, SwitchToPc)),
        outputs,
    }
}

impl SpeakerKind {
    pub(crate) fn native_connection(&self, lang: Lang) -> String {
        match self {
            Self::Sonos | Self::SonosPair | Self::SonosGroup => t!(lang, KindSonos),
            Self::Other { maker: Some(maker) } if !maker.trim().is_empty() => maker.clone(),
            Self::Sendspin => t!(lang, KindSendspin),
            _ => t!(lang, SetUpnpKind),
        }
    }
}

impl SpeakerSeen {
    fn has_native(&self) -> bool {
        self.ways.iter().any(|w| w.way == WayChoice::Native)
    }

    pub(super) fn adjustable_way(&self) -> Option<WayChoice> {
        self.ways.iter().find(|w| w.applies != Applies::Fixed && !self.reported_silent(w.way)).map(|w| w.way)
    }

    pub(super) fn fixed_delay_line(&self, lang: Lang, name: &str) -> String {
        if self.ways.iter().any(|w| w.applies != Applies::Fixed && self.reported_silent(w.way)) {
            t!(lang, FixedDelayOnWay, speaker = name, way = &self.way_name(lang, self.way))
        } else {
            t!(lang, FixedSpeakerDelay, speaker = name)
        }
    }

    pub(crate) fn way_name(&self, lang: Lang, way: WayChoice) -> String {
        match way {
            WayChoice::Native => self.kind.native_connection(lang),
            WayChoice::AirPlayShort => t!(lang, RealTime),
            WayChoice::AirPlaySteady => t!(lang, Buffered),
        }
    }

    fn icon(&self) -> RowIcon {
        if self.id.is_music_assistant() {
            return RowIcon::MusicAssistant;
        }
        match self.kind {
            SpeakerKind::SonosGroup => RowIcon::Group,
            // A Sonos stereo pair shows the same pair glyph as HomePods.
            SpeakerKind::HomePodPair | SpeakerKind::SonosPair => RowIcon::HomePodPair,
            SpeakerKind::AppleTv => RowIcon::Tv,
            _ => RowIcon::Speaker,
        }
    }
}

pub(crate) fn speaker_row(scene: &Scene, speaker: &SpeakerSeen) -> Row {
    let lang = scene.lang;
    let id = &speaker.id;
    let name = speaker.row_name(scene);
    let state = speaker.row_state(scene);
    let (text, spoken) = match state {
        RowState::Plain => (None, name.clone()),
        RowState::Connecting => (
            Some(t!(lang, Connecting)),
            t!(lang, SpokenConnecting, name = &name),
        ),
        RowState::NotResponding => (
            Some(t!(lang, NotResponding)),
            t!(lang, SpokenNotResponding, name = &name),
        ),
        RowState::BlockedHere => (
            Some(t!(lang, RowBlockedHere)),
            t!(lang, SpokenBlockedHere, name = &name),
        ),
        // The app doesn't look for Music Assistant: it connects to the app.
        RowState::NotFound if id.is_music_assistant() => (
            Some(t!(lang, RowNotConnected)),
            t!(lang, SpokenNotConnected, name = &name),
        ),
        RowState::NotFound => (
            Some(t!(lang, RowNotFoundShort)),
            t!(lang, SpokenNotFound, name = &name),
        ),
        RowState::CantPlay => (Some(t!(lang, RowCantPlay)), t!(lang, SpeakerCantPlay, speaker = &name)),
        RowState::PlayingElse => (
            Some(t!(lang, RowPlayingElse)),
            t!(lang, SpokenPlayingElse, name = &name),
        ),
        RowState::MayBeInUse => (
            Some(t!(lang, MayBeInUse)),
            t!(lang, SpokenMayBeInUse, name = &name),
        ),
        RowState::RepairFirst => (
            Some(t!(lang, RowRepairFirst)),
            t!(lang, SpokenRepairFirst, name = &name),
        ),
        RowState::PairWaiting { found, of } => (
            Some(t!(lang, RowPairWaiting, found = found, of = of)),
            t!(lang, SpokenPairWaiting, name = &name, found = found, of = of),
        ),
    };
    let mark = match state {
        RowState::Connecting => Some(Mark::Busy),
        RowState::NotResponding | RowState::BlockedHere => Some(Mark::Warn),
        _ => None,
    };
    let link = matches!(state, RowState::NotResponding | RowState::BlockedHere | RowState::NotFound | RowState::CantPlay | RowState::PairWaiting { .. }).then(|| {
        if id.is_music_assistant() {
            // Its own page says whether it is connected and what that takes.
            Act::open(t!(lang, Why), Open::MusicAssistantSettings).spoken(t!(lang, MaWhySpoken))
        } else if matches!(state, RowState::NotResponding | RowState::BlockedHere) {
            Act::open(t!(lang, Why), Open::CantHear(Some(id.clone()))).spoken(t!(lang, CantHearWhySpoken, speaker = &name))
        } else {
            Act::open(t!(lang, Why), Open::SpeakerMissing(Some(id.clone()))).spoken(t!(
                lang,
                MissingWhySpoken,
                speaker = &name
            ))
        }
    });
    let grey = state.grey();
    let marked = scene.situation.place_speaker() == Some(id);
    let place = Place::of_speaker(id);
    let command = if grey {
        None
    } else if marked {
        cancel_on_place(scene)
    } else {
        Some(switch(place.clone()))
    };
    let tooltip = match state {
        RowState::NotFound if id.is_music_assistant() => Some(t!(lang, MaNotConnected)),
        RowState::CantPlay => Some(t!(lang, SpeakerCantPlay, speaker = &name)),
        RowState::NotFound => Some(t!(lang, RowTipNotFound, speaker = &name)),
        RowState::PairWaiting { found, of } => Some(t!(lang, RowTipPairWaiting, speaker = &name, found = found, of = of)),
        RowState::RepairFirst => Some(t!(lang, RowTipRepairFirst, speaker = &name)),
        _ if marked => None,
        _ if speaker.has_native() && speaker.way != WayChoice::Native =>
            Some(t!(lang, PlayWithWay, speaker = &name, way = &speaker.way_name(lang, speaker.way))),
        _ if speaker.has_native() && speaker.ways.iter().any(|w| w.way != WayChoice::Native) =>
            Some(t!(lang, SwitchByWay, speaker = &name, way = &speaker.way_name(lang, speaker.way))),
        _ => Some(t!(lang, SwitchToSpeaker, speaker = &name)),
    };
    let gear = if id.is_music_assistant() {
        Act::open(t!(lang, MaGear), Open::MusicAssistantSettings)
    } else {
        Act::open(t!(lang, SpeakerGear, speaker = &name), Open::SpeakerSettings(id.clone()))
    };
    Row {
        place,
        icon: speaker.icon(),
        gear,
        name,
        state,
        text,
        mark,
        link,
        grey,
        marked,
        command,
        tooltip,
        spoken,
    }
}

/// Every speaker gets its row, in the app's order, which doesn't change
/// when one is used for the first time. While the app isn't looking for
/// speakers, the notice line says so instead of a line about the search.
fn list(scene: &Scene) -> ListPart {
    let not_looking = scene.notices.adapter_off.is_some();
    ListPart {
        this_pc: pc_row(scene),
        rows: scene.ordered_speakers().into_iter().map(|s| speaker_row(scene, s)).collect(),
        search: if scene.speakers.is_empty() && !not_looking { search_line(scene) } else { None },
    }
}

pub(crate) fn listening_line(scene: &Scene, r: &super::facts::ListeningNotice) -> NoticeLine {
    use super::facts::ListeningState::*;
    let lang = scene.lang;
    use super::command::ListeningAction::*;
    let address = r.address.to_string();
    let speaker = scene.speaker_name(&r.speaker);
    let who = match &r.name {
        _ if r.part_of && r.state == Refused && r.name.as_ref().is_none_or(|n| scene.speaker(&r.speaker).is_some_and(|s| s.name.eq_ignore_ascii_case(n))) => t!(lang, ListeningPartAddress, address = &address),
        Some(name) => t!(lang, ListeningNamed, name = name, address = &address),
        None if matches!(r.state, Allowed | AllowedWhilePlaying) => t!(lang, ListeningAtAddress, address = &address),
        None => t!(lang, ListeningUnknown, address = &address),
    };
    let action = |label, action| Act::new(label, Command::Listening { session: r.session, address: r.address, action });
    let mut other_links = vec![];
    let device = r.name.clone().unwrap_or_else(|| t!(lang, ListeningUnnamed, address = &address));
    let (text, link) = match r.state {
        Playing => {
          let stop = r.name.as_ref().map_or_else(|| t!(lang, ListeningStopIt), |_| t!(lang, ListeningStopNamed, device = &device));
          let allow = r.name.as_ref().map_or_else(|| t!(lang, ListeningAllowThis), |_| t!(lang, SetAllowNamed, who = &device));
          other_links.push(action(allow, Allow { until_close: r.temporary }));
          other_links.push(action(t!(lang, ListeningAllowOthers), AllowAny));
          other_links.push(action(t!(lang, ListeningBlockOthers), BlockOthers));
          let activity = if r.reading { t!(lang, ListeningPlaying, device = &device, speaker = &speaker) }
              else { t!(lang, ListeningRequested, device = &device, speaker = &speaker) };
          (format!("{activity}\n{}", t!(lang, ListeningChangeSettings)), action(stop, Stop))
        }
        Blocked => (t!(lang, ListeningBlocked, device = &device), action(t!(lang, ListeningUndo), UndoStop)),
        AllAllowed => (t!(lang, ListeningAllAllowed), action(t!(lang, ListeningUndo), UndoAny)),
        OthersBlocked => (t!(lang, ListeningOthersBlocked, speaker = &speaker), action(t!(lang, ListeningUndo), UndoAny)),
        Allowed | AllowedWhilePlaying => {
          let mut allowed = if r.temporary { t!(lang, ListeningTempAllowed, device = &who, speaker = &speaker) }
              else { t!(lang, ListeningAllowed, device = &who, speaker = &speaker) };
          if r.state == Allowed {
              other_links.push(Act::new(t!(lang, TrySpeakerAgain, speaker = &speaker), Command::Reconnect(r.speaker.clone())));
              allowed = format!("{allowed} {}", t!(lang, ListeningAllowedThen, speaker = &speaker));
          }
          (allowed, action(t!(lang, ListeningUndo), UndoAllow))
        }
        Refused => {
          let scope = if r.temporary { t!(lang, ListeningTempScope, speaker = &speaker) } else { t!(lang, ListeningScope, speaker = &speaker) };
          let asked = if r.part_of { t!(lang, ListeningMember, speaker = &speaker, device = &who) }
              else { format!("{} {}", t!(lang, ListeningAsked, device = &who), t!(lang, SetCheckRefusedLine, speaker = &speaker)) };
          let name = r.name.as_deref().map(str::trim).filter(|n| !r.ambiguous && !n.is_empty()
              && n.parse::<crate::stream_gate::Peer>().is_err() && !scene.speakers.iter().any(|s| s.name.eq_ignore_ascii_case(n)));
          let label = name.map_or_else(|| t!(lang, ListeningAllowThis), |who| t!(lang, SetAllowNamed, who = who));
          let all = t!(lang, ListeningAllSpeakers);
          other_links.push(action(t!(lang, ListeningAllowOthers), AllowAny));
          (format!("{asked} {scope} {all}"), action(label, Allow { until_close: r.temporary }))
        }
    };
    if r.more > 0 {
        other_links.push(Act::open(t!(lang, ListeningMore, count = r.more as u32), Open::SpeakerSettings(r.speaker.clone())));
    }
    NoticeLine { kind: NoticeKind::RefusedInGroup, mark: Some(Mark::Info), text, link: Some(link),
        other_links, close: Some(action(t!(lang, Close), Hide)) }
}

/// The notice line: the first of these that applies. The donation line
/// waits while any problem shows.
fn notice(scene: &Scene, place: &PlacePart, list: &ListPart, about: &About) -> Option<NoticeLine> {
    let lang = scene.lang;
    let facts = &scene.notices;
    let line = |kind, mark, text, link: Act, close: Option<Act>| NoticeLine {
        kind,
        mark,
        text,
        link: Some(link),
        other_links: vec![],
        close,
    };
    if let Some(r) = &facts.listening { return Some(listening_line(scene, r)); }
    let close = |label: String, kind| Some(Act::new(label, Command::DismissNotice(kind)));
    if let Some(text) = &facts.settings_save {
        return Some(NoticeLine { kind: NoticeKind::SettingsSave, mark: Some(Mark::Warn), text: text.text.clone(), link: text.open.clone().map(|o| Act::open(t!(lang, SetOpenSettingsFolder), o)), other_links: vec![], close: None });
    }
    if let Some(text) = &facts.settings_load {
        let kind = NoticeKind::SettingsLoad;
        return Some(NoticeLine { kind, mark: Some(Mark::Info), text: text.text.clone(), link: text.open.clone().map(|o| Act::open(t!(lang, NoticeShowKeptFile), o)), other_links: vec![], close: if text.open.is_none() { close(t!(lang, Close), kind) } else { None } });
    }
    // Said under an empty list already (see `about`), it isn't said twice.
    let said_under_the_list = matches!(about, About::Line { link: Some(a), .. } if *a == not_looking_link(lang));
    if let Some(adapter) = facts.adapter_off.as_ref().filter(|_| !said_under_the_list) {
        let mut notice = line(
            NoticeKind::AdapterOff,
            Some(Mark::Warn),
            t!(lang, NoticeNotLooking, adapter = adapter),
            not_looking_link(lang),
            None,
        );
        notice.other_links.push(Act::open(t!(lang, ChooseWhereToLook), Open::SearchNetworks));
        return Some(notice);
    }
    if let Some(missed) = &scene.situation.popups.missed {
        let mut then = scene.clone();
        then.situation.spot = missed.place.clone().map_or(Spot::ThisPc(None), Spot::Speaker);
        then.situation.only_some_apps = missed.only_some_apps;
        let message = if let Popup::PlayingOn { speaker } = &missed.what {
            // A held notice remembers the connection but has no reading of that room's stream.
            t!(lang, SetCheckConnected, speaker = &scene.speaker_name(speaker))
        } else {
            let words = super::by_clock::popup_words(&then, &missed.what);
            lang.join_parts(&std::iter::once(words.title).chain(words.sentence).collect::<Vec<_>>())
        };
        return Some(NoticeLine {
            kind: NoticeKind::MissedPopup, mark: Some(Mark::Info),
            text: t!(lang, MissedPopupAt, time = &lang.time(missed.at), message = &message),
            link: None, other_links: vec![], close: close(t!(lang, Close), NoticeKind::MissedPopup),
        });
    }
    if let Some(offer) = &facts.update {
        use crate::settings::port::{Act as Setting, UpdateState, Updates};
        let available = UpdateState::Available { version: offer.version.clone(), at: None };
        let (state, stopped) = crate::settings::real::update_view(available, offer.progress.clone(), offer.stopped.clone());
        let speaker = scene.situation.place_speaker().map(|id| scene.speaker_name(id));
        let u = Updates { state, stopped, speaker, installs_here: offer.installs_here, daily: None };
        let words = crate::settings::views::update_words(lang, &u);
        let link = words.buttons.first().and_then(|(label, act)| {
            let open = match act {
                Setting::UpdateNow(_) => Open::Update(offer.version.clone()),
                Setting::Install => Open::InstallUpdate,
                Setting::CancelInstall => Open::CancelUpdate,
                Setting::CheckNow => Open::CheckForUpdates,
                Setting::WhatsNew => Open::DownloadPage,
                _ => return None,
            };
            Some(Act::open(label.clone(), open))
        });
        let text = words.panel_text();
        let remind = matches!(offer.progress, crate::update_install::Progress::Idle)
            .then(|| Act::new(t!(lang, HideForAWeek), Command::HideUpdate(offer.version.clone())));
        return Some(NoticeLine { kind: NoticeKind::UpdateReady, mark: Some(Mark::Info), text, link, other_links: remind.into_iter().collect(), close: None });
    }
    if let Some(version) = &facts.updated_to {
        return Some(line(
            NoticeKind::Updated,
            Some(Mark::Info),
            t!(lang, NoticeUpdated, version = version),
            Act::open(t!(lang, SetWhatsNew), Open::WhatsNew),
            close(t!(lang, Close), NoticeKind::Updated),
        ));
    }
    if facts.donation_due && scene.situation.first_run.is_none() && !problem_shows(scene, place, list, about) {
        return Some(line(
            NoticeKind::Donation,
            None,
            t!(lang, NoticeDonate),
            Act::open(t!(lang, Donate), Open::Donate),
            close(t!(lang, DismissDonation), NoticeKind::Donation),
        ));
    }
    None
}

/// Whether the panel shows a problem: the mark by the clock, the app's
/// missing sound output, not looking for speakers, the place's state, a
/// note, a row, or no speaker found.
fn problem_shows(scene: &Scene, place: &PlacePart, list: &ListPart, about: &About) -> bool {
    scene.situation.amber
        || (scene.speakers.is_empty() && scene.search.phase == SearchPhase::NoneFound)
        || scene.situation.standing.contains(&Standing::OutputMissing)
        || scene.notices.adapter_off.is_some()
        || matches!(place.state.sign, Sign::Warn | Sign::SpinnerWarn)
        || matches!(about, About::Note(n) if matches!(n.mark, Mark::Warn | Mark::Busy))
        || scene.situation.confirm_in_panel.is_some()
        || scene.situation.popups.confirmation.is_some()
        || matches!(about, About::Question(_))
        || list.rows.iter().any(|r| matches!(r.state, RowState::NotFound | RowState::CantPlay | RowState::NotResponding | RowState::BlockedHere | RowState::RepairFirst | RowState::PairWaiting { .. }))
        || matches!(about, About::Search(s) if s.link.is_some())
        || list.search.as_ref().is_some_and(|s| s.link.is_some())
}

pub(crate) fn search_line(scene: &Scene) -> Option<SearchLine> {
    let lang = scene.lang;
    match scene.search.phase {
        SearchPhase::Found | SearchPhase::Off => None,
        SearchPhase::Looking => Some(SearchLine { text: t!(lang, Searching), spinner: true, link: None }),
        SearchPhase::NoneFound => None,
    }
}

pub(crate) fn none_found(lang: Lang) -> NoteView {
    NoteView {
        mark: Mark::Info,
        title: t!(lang, NoSpeakersListed),
        sentence: t!(lang, NoneFoundLine),
        button: Some(Act::new(t!(lang, SetSearchAgain), Command::SearchAgain)),
        close: None,
    }
}

impl ListPart {
    fn can_choose_speaker(&self) -> bool { self.rows.iter().any(|r| r.command.is_some()) }
}

/// Describe the choices that are actually on screen. Discovery can change
/// while the pointer holds the visible list still. A held row can lose its action.
pub(crate) fn welcome_directions(scene: &Scene, rows: &mut [Row]) -> Option<String> {
    let lang = scene.lang;
    let mut offers_chime = false;
    let mut no_chime = Vec::new();
    for row in rows.iter_mut().filter(|r| r.command.is_some()) {
        let can_chime = row.place.speaker()
            .and_then(|id| scene.situation.speaker(&id))
            .is_some_and(|s| s.can_chime);
        if can_chime {
            offers_chime = true;
            row.spoken = t!(lang, ChimeOnSpeaker, speaker = &row.name);
            row.tooltip = Some(row.spoken.clone());
        } else {
            row.tooltip = Some(row.spoken.clone());
            no_chime.push(row);
        }
    }
    if !no_chime.is_empty() {
        if offers_chime {
            for row in no_chime {
                let label = t!(lang, FirstNoTestChime);
                row.spoken = lang.join_parts(&[row.spoken.clone(), label.clone()]);
                row.tooltip = Some(row.spoken.clone());
                row.text = Some(match row.text.take() {
                    Some(status) => lang.join_parts(&[status, label]),
                    None => label,
                });
            }
        }
        Some(t!(lang, FirstPickSpeaker))
    } else if offers_chime {
        Some(t!(lang, FirstPickChime))
    } else if rows.iter().any(|r| matches!(r.state, RowState::PairWaiting { .. })) {
        Some(t!(lang, FirstCheckPair))
    } else {
        None
    }
}

pub(crate) fn first_run_search(scene: &Scene) -> Option<SearchLine> {
    if scene.notices.adapter_off.is_some() { return None; }
    let lang = scene.lang;
    let text = match scene.search.phase {
        // The empty picker explains a completed or disabled search itself.
        SearchPhase::NoneFound | SearchPhase::Off => return None,
        SearchPhase::Looking => t!(lang, Searching),
        SearchPhase::Found if scene.search.searching => t!(lang, LookingForMore),
        SearchPhase::Found => t!(lang, FirstLaterSpeakers),
    };
    Some(SearchLine { text, spinner: scene.search.phase == SearchPhase::Looking
        || (scene.search.phase == SearchPhase::Found && scene.search.searching), link: None })
}

fn about(scene: &Scene, list: &ListPart) -> About {
    let sit = &scene.situation;
    let lang = scene.lang;
    if let Some(q) = &sit.confirm_in_panel {
        return About::Question(notes::question(scene, q));
    }
    if sit.standing.contains(&Standing::OutputMissing) || matches!(scene.repair, RepairNow::Running | RepairNow::Worked | RepairNow::DidntWork) {
        return About::Note(notes::repair(scene));
    }
    if sit.standing.contains(&Standing::NoSpeakerChosen) {
        return About::Note(notes::no_speaker_chosen(scene, list.can_choose_speaker()));
    }
    if let Some(n) = &sit.note {
        if n.shows()
            && !sit
                .picking
                .as_ref()
                .is_some_and(|p| &p.speaker == n.cause.speaker())
        {
            return About::Note(notes::note(scene, n));
        }
    }
    if let Some(p) = &sit.picking {
        if p.by == SwitchBy::Way && Some(&p.speaker) == sit.place_speaker() {
            return delay_about(scene, &p.speaker);
        }
        let speaker = scene.speaker_name(&p.speaker);
        let released = sit.place_speaker().is_some() && sit.doing == Doing::NothingPlaying && scene.connection == 0;
        return About::Line {
            text: if sit.only_some_apps || matches!(sit.spot, Spot::ThisPc(None)) || released { t!(lang, ConnectingToSpeaker, speaker = &speaker) } else { t!(
                lang,
                ConnectingFromPlace,
                speaker = &speaker,
                place = &scene.place_name()
            ) },
            link: p.can_cancel.then(|| cancel_connecting(lang, &speaker)),
        };
    }
    if let Some(note) = notes::standing(scene) {
        return About::Note(note);
    }
    if let Some(id) = sit.place_speaker() {
        if id.is_music_assistant() {
            // Music Assistant sets its speakers' delay, so the part has
            // no delay controls; it says where they are and what the
            // volume slider sets.
            return About::Line { text: t!(lang, MaPlaceLine), link: None };
        }
        return delay_about(scene, id);
    }
    if list.can_choose_speaker() {
        About::Line {
            text: if sit.only_some_apps { t!(lang, ClickSpeakerApps) } else { t!(lang, ClickSpeaker) },
            link: None,
        }
    } else if let Some(adapter) = scene.notices.adapter_off.as_ref().filter(|_| list.rows.is_empty()) {
        // Nothing is listed because the app isn't looking: the line under
        // the list says why, in place of the notice line.
        About::Line { text: t!(lang, NoticeNotLooking, adapter = adapter), link: Some(not_looking_link(lang)) }
    } else if list.rows.is_empty() && scene.search.phase == SearchPhase::NoneFound {
        About::Note(none_found(lang))
    } else {
        About::Empty
    }
}

fn not_looking_link(lang: Lang) -> Act {
    Act::new(t!(lang, SetLookEverywhere), Command::SearchAllNetworks)
}

pub(crate) fn cancel_connecting(lang: Lang, speaker: &str) -> Act {
    Act::new(t!(lang, Cancel), Command::CancelSwitch).spoken(t!(
        lang,
        CancelConnecting,
        speaker = speaker
    ))
}

/// A way's delay in seconds, with millisecond resolution.
pub fn delay_figure(lang: Lang, delay: SpeakerDelay) -> String {
    speaker_figure(lang, delay, true)
}

pub(crate) fn hundredths_seconds(lang: Lang, ms: u32) -> String {
    let hundredths = (u64::from(ms) + 5) / 10;
    format!("{}{}{:02}", hundredths / 100, lang.decimal_separator(), hundredths % 100)
}

fn speaker_figure(lang: Lang, delay: SpeakerDelay, seconds: bool) -> String {
    if let super::facts::DelayFrom::Measured(ms) = delay.from {
        if ms % 10 != 0 {
            return format_delay(lang, ms.into(), false, true);
        }
        let value = hundredths_seconds(lang, ms);
        t!(lang, FigureAbout, seconds = &value)
    } else {
        format_delay(lang, delay.total_ms(), false, seconds)
    }
}

fn format_delay(lang: Lang, ms: i64, measured: bool, seconds: bool) -> String {
    if !seconds && ms < 1000 {
        if measured {
            t!(lang, SetMs, ms = ms)
        } else {
            t!(lang, AboutMs, ms = ms)
        }
    } else {
        let seconds = Number {
            value: ms,
            scale: 3,
        };
        if measured {
            t!(lang, Seconds, seconds = seconds)
        } else {
            t!(lang, FigureAbout, seconds = seconds)
        }
    }
}

pub(crate) fn lower_limit(lang: Lang, speaker: &str, way: &WaySeen) -> String {
    let (min, _) = way.shown_bounds();
    t!(lang, LowerDelayLimit, speaker = speaker, delay = &format_delay(lang, min.into(), true, way.way != WayChoice::Native))
}

/// The Delay part as the panel, the phone page and the menu by the clock
/// show it. Theirs is the speaker the sound is on, and the heading over its
/// ways says how the sound gets there.
pub(crate) fn delay_about(scene: &Scene, id: &SpeakerId) -> About {
    delay_part(scene, id, scene.situation.place_speaker() == Some(id))
}

/// The Delay part on a speaker's own page, which every speaker has.
/// `playing` is the page's own word for it: while it is false the page says
/// under these controls that the speaker isn't playing now, and the heading
/// over its ways says what will be used, not what is happening.
pub(crate) fn page_delay_about(scene: &Scene, id: &SpeakerId, playing: bool) -> About {
    delay_part(scene, id, playing)
}

fn delay_part(scene: &Scene, id: &SpeakerId, in_use: bool) -> About {
    let Some(speaker) = scene.speaker(id) else {
        return About::Empty;
    };
    let Some(current) = speaker.ways.iter().find(|w| w.way == speaker.way) else {
        return About::Empty;
    };
    let lang = scene.lang;
    let name = scene.speaker_name(id);
    let changing = scene
        .situation
        .picking
        .as_ref()
        .filter(|p| p.by == SwitchBy::Way && p.speaker == *id);
    let here = scene.situation.place_speaker() == Some(id);
    let dimmed = changing.is_some() || (here && (scene.situation.away.is_some()
        || matches!(scene.situation.doing, Doing::Connecting | Doing::Trying)));

    let alternative = speaker.adjustable_way().filter(|_| current.applies == Applies::Fixed);
    let head = delay_head(lang, speaker, &name, current, changing, dimmed, in_use);
    let before = current.delay.change_ms;
    let at_limit = |step| press(current.range, before, step).after_ms == before;
    let (min_ms, max_ms) = current.bounds();
    let target = (i64::from(current.delay.own_ms) + i64::from(before)).max(i64::from(current.adjustment_floor_ms));
    let lower = target <= i64::from(min_ms) || at_limit(DelayStep::Remove(1));
    let upper = target >= i64::from(max_ms) || at_limit(DelayStep::Add(1));
    let row = |remove| {
        // A step that would pass the speaker's limit stops at it. The
        // button names and asks for what is left before the limit, so that
        // the same amount in the other row takes it back.
        let room = if remove { target - i64::from(min_ms) } else { i64::from(max_ms) - target };
        let enabled = !dimmed && current.applies != Applies::Fixed && !(if remove { lower } else { upper });
        // What is left is no more than the small step: the small button
        // applies all of it, and the large one has nothing of its own.
        let large_enabled = enabled && !(room > 0 && room <= i64::from(scene.steps.small_ms));
        let button = |step_ms: u32, offered: bool| {
            let ms = if room > 0 && offered { i64::from(step_ms).min(room) as u32 } else { step_ms };
            let (step, spoken) = if remove {
                (DelayStep::Remove(ms), t!(lang, RemoveMs, ms = ms))
            } else {
                (DelayStep::Add(ms), t!(lang, AddMs, ms = ms))
            };
            Act::new(
                t!(lang, SetMs, ms = ms),
                Command::ChangeDelay {
                    speaker: id.clone(),
                    step,
                },
            )
            .spoken(spoken)
        };
        DelayRow {
            question: if remove {
                t!(lang, SoundBehind)
            } else {
                t!(lang, SoundBreakingUp)
            },
            verb: if remove {
                t!(lang, RemoveBare)
            } else {
                t!(lang, AddBare)
            },
            small: button(scene.steps.small_ms, true),
            large: button(scene.steps.large_ms, large_enabled || !enabled),
            enabled,
            large_enabled,
        }
    };
    let progress = if here { scene.progress } else { Progress::Settled };
    let buffered = speaker.offers(WayChoice::AirPlaySteady);
    let recovery = (speaker.realtime.back_to_buffered && buffered
        && (speaker.way == WayChoice::AirPlayShort || changing.is_some_and(|p| p.way == WayChoice::AirPlayShort)))
        .then(|| (t!(lang, NoSound), Act::new(t!(lang, BackToBufferedShort), Command::BackToBuffered(id.clone()))
            .spoken(t!(lang, BackToBuffered))));
    let offer = (here && !dimmed && current.way == WayChoice::AirPlayShort && buffered && current.offer.is_some())
        .then(|| Act::new(t!(lang, SetTrySteady, speaker = &name), Command::UseBufferedOffer(id.clone())));
    let reset = (!dimmed && current.applies != Applies::Fixed && target != i64::from(current.delay.own_ms.max(current.adjustment_floor_ms)) && progress == Progress::Settled && offer.is_none())
        .then(|| Act::new(t!(lang, SetDefaultDelay, ms = current.delay.shown_setting(current.delay.own_ms.max(current.adjustment_floor_ms))), Command::UseDefaultDelay(id.clone())));
    let line = match progress {
        _ if offer.is_some() => Some(t!(lang, CuttingOut, speaker = &name)),
        _ if lower && current.applies != Applies::Fixed && current.way != WayChoice::Native =>
            Some(lower_limit(lang, &name, current)),
        Progress::Live { to_go_ms } if to_go_ms < 0 => {
            Some(t!(lang, Removing, ms = to_go_ms.unsigned_abs()))
        }
        Progress::Live { to_go_ms } => Some(t!(lang, Adding, ms = to_go_ms)),
        Progress::ReconnectPending | Progress::Reconnecting => Some(t!(lang, ApplyingNewDelay)),
        Progress::Settled if current.applies == Applies::Fixed => {
            let other_line = match &head {
                DelayHead::Ways { lines, .. } => lines.iter().find(|l| Some(l.way) == alternative),
                DelayHead::One(_) => None,
            };
            Some(match other_line {
                Some(l) => t!(lang, FixedWayDelay, way = &l.name),
                None => speaker.fixed_delay_line(lang, &name),
            })
        }
        Progress::Settled if lower => Some(lower_limit(lang, &name, current)),
        Progress::Settled if upper => Some(t!(lang, UpperDelayLimit, speaker = &name)),
        Progress::Settled
            if here && current.applies == Applies::Reconnect && scene.situation.doing == Doing::Playing =>
        {
            Some(t!(lang, ChangeStopsSound, speaker = &name))
        }
        Progress::Settled => None,
    };
    About::Delay(DelayControls {
        speaker: id.clone(),
        head,
        rows: if current.applies == Applies::Fixed { vec![] } else { vec![row(true), row(false)] },
        recovery, reset, offer,
        line,
        dimmed,
    })
}

fn delay_head(
    lang: Lang,
    speaker: &SpeakerSeen,
    name: &str,
    current: &WaySeen,
    changing: Option<&Picking>,
    dimmed: bool,
    in_use: bool,
) -> DelayHead {
    let visible = speaker.ways.iter();
    if speaker.ways.len() == 1 && current.way == WayChoice::Native {
        DelayHead::One(Figured {
            before: t!(lang, SpeakerIs, speaker = name),
            figure: speaker_figure(lang, current.delay, false),
            after: t!(lang, BehindPictureEnd),
        })
    } else {
        let lines = visible
            .map(|w| {
                let chosen = w.way == current.way;
                let pending = changing.filter(|p| p.way == w.way);
                let gives = if pending.is_some() {
                    Figured {
                        before: t!(lang, Connecting),
                        figure: String::new(),
                        after: String::new(),
                    }
                } else {
                    Figured {
                        before: String::new(),
                        figure: delay_figure(lang, w.delay),
                        after: if w.way == WayChoice::AirPlaySteady {
                            t!(lang, BehindSteadier)
                        } else {
                            t!(lang, BehindPicture)
                        },
                    }
                };
                let way_name = speaker.way_name(lang, w.way);
                let mut history = Vec::new();
                if w.way == WayChoice::AirPlayShort {
                    if speaker.reported_silent(w.way) {
                        history.push(t!(lang, SilentLastTime, speaker = name));
                    }
                    if speaker.realtime.failed {
                        history.push(t!(lang, RealtimeDidntStart, speaker = name));
                    }
                }
                let mut parts = vec![
                    way_name.clone(),
                    [&gives.before[..], &gives.figure, &gives.after].concat(),
                ];
                parts.extend(history.iter().cloned());
                let spoken = lang.join_parts(&parts);
                WayLine {
                    way: w.way,
                    chosen,
                    name: way_name,
                    gives, history,
                    spoken,
                    connecting: pending
                        .filter(|p| p.can_cancel)
                        .map(|_| cancel_connecting(lang, name)),
                    command: (!chosen && !dimmed).then(|| Command::ChooseWay {
                        speaker: speaker.id.clone(),
                        way: w.way,
                    }),
                }
            })
            .collect();
        DelayHead::Ways {
            // In use, the way is how the sound gets to the speaker now.
            // Otherwise it is kept for the next time the speaker plays, and
            // the heading says so.
            label: if in_use { t!(lang, WaysToSpeaker, speaker = name) } else { t!(lang, SetWaysToSpeakerNext, speaker = name) },
            lines,
        }
    }
}
