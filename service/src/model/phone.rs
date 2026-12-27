//! The phone page: the panel on a phone, as the page and the API's
//! `GET /api/status` get it. Everything a person reads comes from the
//! panel's own words; the page only lays them out.
//!
//! What a phone can do is what the panel offers, less what only the app's
//! own windows do: a question's answer, the note's ×, a window or page to
//! open, a repair. For those the page says where on the PC to do them.

use serde::Serialize;

use super::command::{Command, DelayStep};
use super::panel::{About, Act, DelayControls, DelayHead, DelayRow, Mark, Row, Sign};
use super::situation::{RowState, Spot};
use super::text::{t, Lang};
use super::view::View;

/// The id that names This PC wherever the API names a place
/// (`POST /api/select` with `{"id": "this-pc"}`).
pub const THIS_PC_ID: &str = "this-pc";
pub(crate) const OUTPUT_PREFIX: &str = "pc-output:";

/// Where the sound plays and what can be done about it, now: the controls
/// of what plays first, then the list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    /// Changes whenever anything on the page would.
    pub version: u64,
    pub place: PlaceNow,
    /// The delay control of the speaker that is the place, while the panel
    /// shows one.
    pub delay: Option<DelayPart>,
    /// What the panel says about the place instead: a note, a question or
    /// a line.
    pub message: Option<Message>,
    /// This PC, then every speaker the panel lists, in its order.
    pub places: Vec<Entry>,
    /// The search's line while the panel shows one (*Looking for
    /// speakers…*).
    pub search: Option<Search>,
}

/// Line 1, line 2 and the volume of the place.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlaceNow {
    /// [`THIS_PC_ID`] or the speaker's id.
    pub id: String,
    pub name: String,
    /// This PC's output in use (*Speakers*).
    pub output: Option<String>,
    /// Line 2: *Playing*, *Nothing playing*, *Connecting…*
    pub state: String,
    /// `playing`, `still`, `busy` or `warn`: the sign before line 2.
    pub sign: &'static str,
    /// What line 2 offers.
    pub offers: Offers,
    pub volume: Option<Volume>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Volume {
    pub owner: String,
    pub level: u8,
    pub muted: bool,
    /// What the panel shows where the number is.
    pub number: String,
    /// The highest level that can be chosen (a volume limit), else 100.
    pub max: u8,
    /// Whether the slider can be moved.
    pub enabled: bool,
    /// *Kitchen volume*
    pub label: String,
    /// *Mute Kitchen* or *Unmute Kitchen*
    pub mute_label: String,
}

/// One row of the list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    /// A speaker ID, [`THIS_PC_ID`], or `pc-output:<id>` for a specific PC output.
    pub id: String,
    pub name: String,
    /// The row's state (*Not found*, *Connecting…*) or This PC's output.
    pub state: Option<String>,
    /// It is the place.
    pub current: bool,
    /// A tap switches to it.
    pub can_switch: bool,
    /// The row carries the warning mark.
    pub warn: bool,
    /// A switch to it is under way.
    pub busy: bool,
    /// What a screen reader says for the row.
    pub spoken: String,
    /// Where on the PC the row's help is: *On the PC, choose “Why?”.*
    pub on_pc: Option<String>,
}

/// What the panel offers at one spot: the buttons a phone can press, and,
/// for what only the PC does, the sentence that says where.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Offers {
    pub buttons: Vec<Button>,
    /// *On the PC, choose “Enter the code…”.*
    pub on_pc: Option<String>,
}

/// A button: `POST /api/act` with its `act` does what it says.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Button {
    pub label: String,
    /// What a screen reader says, where it says more than the label.
    pub spoken: Option<String>,
    /// The act's name, the same for as long as it is offered.
    pub act: String,
}

/// The delay control, laid out for a thumb: the way in use, one column of
/// buttons under each symptom, the line under them, the exact delay.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DelayPart {
    pub connection: String,
    pub speaker_id: String,
    /// *Kitchen is about 150 ms behind the picture.*, or the way in use
    /// with its delay where there are several.
    pub text: String,
    /// The ways to choose from, where the speaker has several.
    pub ways: Option<Ways>,
    /// *Sound behind the picture?* with its *Remove* buttons, then *Sound
    /// breaking up?* with its *Add* buttons.
    pub columns: Vec<Column>,
    /// *Removing… 75 ms to go*, a limit, what a change costs.
    pub line: Option<String>,
    /// The way back while the listener is trying Real time.
    pub recovery: Option<(String, Button)>,
    pub offer: Option<Button>,
    /// The delay typed in, while it can be changed.
    pub exact: Option<Exact>,
}

/// *How this PC sends sound to Kitchen*, and each way with its delay.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Ways {
    pub label: String,
    pub options: Vec<WayOption>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WayOption {
    /// *Sonos*, *AirPlay*
    pub name: String,
    /// *about 0.15 s delay*, or *Connecting…*
    pub gives: String,
    pub chosen: bool,
    pub spoken: String,
    /// The act that switches to it, while it can be chosen.
    pub act: Option<String>,
    /// *Cancel* while a switch to it connects.
    pub cancel: Option<Button>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Column {
    pub question: String,
    /// The larger step first, so that the smaller one is nearer the thumb.
    pub buttons: Vec<Step>,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Step {
    /// *Remove 25 ms*
    pub label: String,
    /// `remove` or `add`, for `POST /api/delay`.
    pub change: &'static str,
    pub ms: u32,
    /// The button can be pressed. The larger step can't where no more than
    /// the smaller one is left before the limit: it stays in its place,
    /// greyed.
    pub enabled: bool,
}

/// The phone sends the displayed delay as `delay_ms` to `POST /phone/delay`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Exact {
    /// *Type an exact delay…*
    pub open: String,
    /// *Delay*, before the field.
    pub label: String,
    /// *ms*, after it.
    pub unit: String,
    /// *Set*
    pub set: String,
    pub min_ms: u32,
    pub max_ms: u32,
    pub range: String,
    pub below: String,
    pub above: String,
    /// The delay in use, which the field opens with.
    pub ms: u32,
    /// *Use the default: 150 ms*, while the delay isn't the speaker's own.
    pub default: Option<Button>,
    /// What the page says when the sound goes elsewhere while a delay is
    /// being typed: *The delay typed for Kitchen wasn't set.*
    pub dropped: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Message {
    pub title: Option<String>,
    pub text: String,
    pub warn: bool,
    pub offers: Offers,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Search {
    pub text: String,
    pub offers: Offers,
}

/// The words the page needs before it can ask the app anything, and when
/// it can't: put into the page as it is served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageWords {
    /// The page's language, as HTML names it.
    pub code: &'static str,
    pub title: String,
    /// *Can't reach DESKTOP-7Q. Last update {time}.*: the page fills in
    /// the time of its last update.
    pub cant_reach: String,
    pub connecting: String,
    pub cant_reach_yet: String,
    pub no_answer: String,
    pub action_failed: String,
    pub waiting: String,
    /// *Try DESKTOP-7Q again*
    pub try_again: String,
    pub link_gone: String,
    /// The button under it that loads the page again.
    pub reload: String,
    /// The name of the × that closes a message or the delay's field.
    pub close: String,
}

/// `pc` is this PC's name, as people know it on their network; `window`,
/// whether this run of the app has its window (see [`status_for_run`]).
pub fn page_words(lang: Lang, pc: &str, window: bool) -> PageWords {
    let get_link = if window { t!(lang, PhoneGetLink) } else { t!(lang, PhoneGetLinkNoWindow) };
    PageWords {
        code: match lang {
            Lang::English => "en",
            #[cfg(test)]
            Lang::Test => "x-test",
        },
        title: t!(lang, AppName),
        cant_reach: t!(lang, PhoneCantReach, pc = pc, time = "{time}"),
        connecting: t!(lang, PhoneConnecting, pc = pc),
        cant_reach_yet: t!(lang, PhoneCantReachYet, pc = pc),
        no_answer: t!(lang, PhoneNoAnswer, pc = pc),
        action_failed: t!(lang, PhoneActionFailed),
        waiting: t!(lang, PhoneWaiting, pc = pc),
        try_again: t!(lang, TrySpeakerAgain, speaker = pc),
        link_gone: format!("{} {}", t!(lang, PhoneLinkGone), get_link),
        reload: t!(lang, PhoneReload),
        close: t!(lang, Close),
    }
}

/// Guidance for scripts refused by the API. `window`: this run of the app
/// has its window, and so its Settings (see [`status_for_run`]).
pub(crate) fn scripts_access_error(lang: Lang, enabled: bool, window: bool) -> String {
    match (enabled, window) {
        (true, true) => t!(lang, ApiKeyNeeded),
        (false, true) => t!(lang, ApiOff),
        (true, false) => t!(lang, ApiKeyNeededNoWindow),
        (false, false) => t!(lang, ApiOffNoWindow),
    }
}

/// The id of the place line 1 names.
pub fn place_id(view: &View) -> String {
    match &view.scene.situation.spot {
        Spot::ThisPc(_) => THIS_PC_ID.to_string(),
        Spot::Speaker(id) => id.as_str().to_string(),
    }
}

/// The page's view of `view`, in a run of the app that has its window.
pub fn status(view: &View) -> Status {
    status_for_run(view, true)
}

/// The page's view of `view`. `window`: this run of the app has its window
/// (a `--headless` run has none). What only the window does is named for
/// the PC while there is a window to do it in; without one the page says
/// that, and how to get one.
pub fn status_for_run(view: &View, window: bool) -> Status {
    Page { window, ..Page::new(view) }.status()
}

/// What `POST /api/act` answers when the act isn't offered any more: the
/// page changed before the tap arrived.
pub fn act_gone(lang: Lang) -> String {
    t!(lang, PhoneActGone)
}

/// The command of the act named `act`, while `view` offers it.
pub fn act(view: &View, act: &str) -> Option<Command> {
    let mut page = Page::new(view);
    page.status();
    page.acts.into_iter().find(|(name, _)| name == act).map(|(_, command)| command)
}

/// Whether a phone does what `cmd` does: the commands the app takes from a
/// phone. The rest (a question's answer, the note's ×, a window or page to
/// open, a repair, a chime) only the app's own windows send.
pub fn doable(cmd: &Command) -> bool {
    if let Command::PhoneControl { command, .. } = cmd { return doable(command); }
    matches!(
        cmd,
        Command::Switch { .. }
            | Command::PlayOnSpeaker(_)
            | Command::TryAgain(_)
            | Command::CancelSwitch
            | Command::StayOnThisPc
            | Command::SwitchOutput(_)
            | Command::UseBufferedOffer(_)
            | Command::BackToBuffered(_)
            | Command::ChooseWay { .. }
            | Command::ChangeDelay { .. }
            | Command::SetDelay { .. }
            | Command::UseDefaultDelay(_)
            | Command::DelayOffer { .. }
            | Command::SetVolume { .. }
            | Command::SetMuted { .. }
    )
}

/// Whether a phone does `cmd` now, in `view`: a command the app takes from
/// a phone, and not a switch to a speaker the app would ask about first
/// (one that may be playing something else), which only its window makes.
pub fn done_here(view: &View, cmd: &Command) -> bool {
    doable(cmd) && busy_target(&view.scene.situation, cmd).is_none()
}

/// A busy speaker can be taken over from the PC. Check the same rule
/// when offering a phone control and when the engine receives its command.
pub(crate) fn busy_target(situation: &super::situation::Situation, cmd: &Command) -> Option<super::SpeakerId> {
    let id = match cmd {
        Command::Switch { place, .. } => place.speaker()?,
        Command::PlayOnSpeaker(k) | Command::TryAgain(k) => k.clone(),
        _ => return None,
    };
    situation.speaker(&id).is_some_and(|s| matches!(s.state, RowState::PlayingElse | RowState::MayBeInUse)).then_some(id)
}

/// The name an act goes by: the same for the same command, so a page that
/// asks again keeps its buttons, and a tap names what the page showed.
fn act_name(cmd: &Command) -> String {
    // FNV-1a over the command as Rust describes it.
    hash_text(&format!("{cmd:?}"))
}

fn hash_text(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub(crate) fn volume_owner(scene: &super::scene::Scene) -> String {
    match &scene.situation.spot {
        Spot::ThisPc(_) => scene.situation.pc_volume_output().map_or_else(|| THIS_PC_ID.to_owned(), |id| format!("{OUTPUT_PREFIX}{}", id.as_str())),
        Spot::Speaker(id) => id.as_str().to_owned(),
    }
}

pub(crate) fn delay_connection(scene: &super::scene::Scene) -> String {
    let place = scene.situation.place_speaker();
    let way = place.and_then(|id| scene.speaker(id)).map(|s| s.way);
    hash_text(&format!("{place:?}/{way:?}/{}", scene.connection))
}

pub(crate) fn control_target(scene: &super::scene::Scene, cmd: &Command) -> Option<String> {
    match cmd {
        Command::CancelSwitch => Some(hash_text(&format!("{:?}/{:?}", scene.situation.picking, scene.attempt))),
        Command::SetVolume { .. } | Command::SetMuted { .. } => Some(volume_owner(scene)),
        Command::ChangeDelay { .. } | Command::SetDelay { .. } | Command::UseDefaultDelay(_) | Command::BackToBuffered(_) | Command::UseBufferedOffer(_) => Some(delay_connection(scene)),
        _ => None,
    }
}

pub(crate) fn guarded(scene: &super::scene::Scene, cmd: Command) -> Command {
    match control_target(scene, &cmd) {
        Some(target) => Command::PhoneControl { target, command: Box::new(cmd) },
        None => cmd,
    }
}

/// The page being made from a view, with every act it offers by name.
struct Page<'a> {
    view: &'a View,
    lang: Lang,
    /// This run of the app has its window.
    window: bool,
    acts: Vec<(String, Command)>,
}

impl<'a> Page<'a> {
    fn new(view: &'a View) -> Self {
        Page { view, lang: view.lang, window: true, acts: Vec::new() }
    }

    fn name(&mut self, cmd: &Command) -> String {
        let cmd = guarded(&self.view.scene, cmd.clone());
        let name = act_name(&cmd);
        if !self.acts.iter().any(|(known, _)| *known == name) {
            self.acts.push((name.clone(), cmd.clone()));
        }
        name
    }

    fn button(&mut self, act: &Act) -> Button {
        Button { label: act.label.clone(), spoken: act.spoken.clone(), act: self.name(&act.command) }
    }

    /// `acts` as a phone gets them: a button for each it can do, and one
    /// sentence for those only the PC does.
    fn offers<'b>(&mut self, acts: impl IntoIterator<Item = &'b Act>) -> Offers {
        let mut offers = Offers::default();
        let mut on_pc = Vec::new();
        for act in acts {
            if done_here(self.view, &act.command) {
                let button = self.button(act);
                offers.buttons.push(button);
            } else {
                on_pc.push(act.label.as_str());
            }
        }
        offers.on_pc = match (on_pc.as_slice(), self.window) {
            ([], _) => None,
            ([one], true) => Some(t!(self.lang, PhoneOnPc, act = *one)),
            ([one, other, ..], true) => Some(t!(self.lang, PhoneOnPcEither, one = *one, other = *other)),
            // A run without a window has nothing on the PC to choose them in.
            ([one], false) => Some(t!(self.lang, PhoneOnPcNoWindow, act = *one)),
            ([one, other, ..], false) => Some(t!(self.lang, PhoneOnPcEitherNoWindow, one = *one, other = *other)),
        };
        offers
    }

    fn status(&mut self) -> Status {
        let view = self.view;
        let panel = &view.panel;
        let place = &panel.place;
        let sign = match place.state.sign {
            Sign::Bars => "playing",
            Sign::Still => "still",
            Sign::Spinner | Sign::SpinnerWarn => "busy",
            Sign::Warn => "warn",
        };
        let volume = place.volume.as_ref().map(|v| Volume {
            owner: volume_owner(&view.scene),
            level: v.level,
            muted: v.muted,
            number: v.number.clone(),
            max: v.limit.unwrap_or(100).min(100),
            enabled: !v.dimmed && v.owner.is_some(),
            label: v.spoken.clone(),
            mute_label: v.mute_spoken.clone(),
        });
        let place_offers = self.offers(place.state.link.iter());
        let (delay, message) = match &panel.about {
            About::Delay(d) => (Some(self.delay_part(d)), None),
            // The note's × is the app's own: on a phone the note goes when
            // the app lets it go.
            About::Note(n) => {
                let offers = self.offers(n.button.iter());
                let warn = n.mark == Mark::Warn;
                (None, Some(Message { title: Some(n.title.clone()), text: n.sentence.clone(), warn, offers }))
            }
            // A question is answered where it shows: in the app's window.
            About::Question(q) => {
                let offers = self.offers([&q.yes, &q.no]);
                (None, Some(Message { title: Some(q.title.clone()), text: q.sentence.clone(), warn: false, offers }))
            }
            About::Line { text, link } => {
                let offers = self.offers(link.iter());
                (None, Some(Message { title: None, text: tapped(self.lang, text), warn: false, offers }))
            }
            About::Empty | About::Search(_) => (None, None),
        };
        let pc = &panel.list.this_pc;
        let mut places = if view.scene.outputs.len() > 1 {
            view.scene.outputs.iter().map(|output| {
                let name = t!(self.lang, PcOutputEntry, output = &view.scene.output_label(output));
                let current = view.scene.situation.plays_on_output(&output.id);
                Entry {
                    id: format!("{OUTPUT_PREFIX}{}", output.id.as_str()),
                    spoken: name.clone(),
                    name,
                    state: None,
                    current,
                    can_switch: !current,
                    warn: false,
                    busy: false,
                    on_pc: None,
                }
            }).collect()
        } else {
            vec![Entry {
                id: THIS_PC_ID.to_string(),
                name: pc.name.clone(),
                state: Some(pc.output.clone()),
                current: pc.marked,
                can_switch: !pc.marked && pc.command.is_some(),
                warn: false,
                busy: false,
                spoken: pc.tooltip.clone().unwrap_or_else(|| pc.name.clone()),
                on_pc: None,
            }]
        };
        let window = self.window;
        places.extend(panel.list.rows.iter().map(|row| entry(view, row, window)));
        let search = match &panel.about {
            About::Search(s) => Some(s),
            _ => panel.list.search.as_ref(),
        };
        let search = match search {
            Some(s) => Some(Search { text: s.text.clone(), offers: self.offers(s.link.iter()) }),
            None => None,
        };
        Status {
            version: view.version,
            place: PlaceNow {
                id: place_id(view),
                name: place.name.clone(),
                output: place.output.clone(),
                state: place.state.text.clone(),
                sign,
                offers: place_offers,
                volume,
            },
            delay,
            message,
            places,
            search,
        }
    }

    fn delay_part(&mut self, d: &DelayControls) -> DelayPart {
        let lang = self.lang;
        let text = match &d.head {
            DelayHead::One(f) => [f.before.as_str(), &f.figure, &f.after].concat(),
            DelayHead::Ways { lines, label } => {
                lines.iter().find(|l| l.chosen).map(|l| l.spoken.clone()).unwrap_or_else(|| label.clone())
            }
        };
        let ways = match &d.head {
            DelayHead::Ways { label, lines } => {
                let mut options = Vec::new();
                for l in lines {
                    let act = l.command.as_ref().filter(|c| done_here(self.view, c)).map(|c| self.name(c));
                    let cancel = l.connecting.as_ref().map(|a| self.button(a));
                    options.push(WayOption {
                        name: l.name.clone(),
                        gives: lang.join_parts(&std::iter::once([l.gives.before.as_str(), &l.gives.figure, &l.gives.after].concat().trim().to_string()).chain(l.history.iter().cloned()).collect::<Vec<_>>()),
                        chosen: l.chosen,
                        spoken: l.spoken.clone(),
                        act,
                        cancel,
                    });
                }
                Some(Ways { label: label.clone(), options })
            }
            DelayHead::One(_) => None,
        };
        let column = |row: &DelayRow| {
            let step = |(act, enabled): (&Act, bool)| {
                let enabled = enabled && !d.dimmed;
                match &act.command {
                    Command::ChangeDelay { step: DelayStep::Remove(ms), .. } => {
                        Some(Step { label: t!(lang, RemoveMs, ms = *ms), change: "remove", ms: *ms, enabled })
                    }
                    Command::ChangeDelay { step: DelayStep::Add(ms), .. } => {
                        Some(Step { label: t!(lang, AddMs, ms = *ms), change: "add", ms: *ms, enabled })
                    }
                    _ => None,
                }
            };
            Column {
                question: row.question.clone(),
                buttons: [(&row.large, row.large_enabled), (&row.small, row.enabled)].into_iter().filter_map(step).collect(),
                enabled: row.enabled && !d.dimmed,
            }
        };
        let columns: Vec<Column> = d.rows.iter().map(column).collect();
        // The delay typed in, where a button could change it: not while the
        // speaker connects, nor where its delay can't be changed.
        let in_use = self
            .view
            .scene
            .speaker(&d.speaker)
            .and_then(|s| s.ways.iter().find(|w| w.way == s.way))
            .filter(|_| columns.iter().any(|c| c.enabled));
        let exact = match in_use {
            Some(way) => {
                let delay = way.delay;
                let default = d.reset.as_ref().map(|a| self.button(a));
                let (min_ms, max_ms) = way.shown_bounds();
                let name = self.view.scene.speaker_name(&d.speaker);
                Some(Exact {
                    min_ms, max_ms,
                    range: way.setting_range(lang, &name),
                    below: super::panel::lower_limit(lang, &name, way),
                    above: t!(lang, SetNearestDelay, speaker = &name, ms = max_ms),
                    open: t!(lang, SetExactDelay),
                    label: t!(lang, DelayLabel),
                    unit: t!(lang, MsUnit),
                    set: t!(lang, SetDelayValue),
                    ms: delay.shown_ms(),
                    default,
                    dropped: t!(lang, PhoneDraftDropped, speaker = &name),
                })
            }
            None => None,
        };
        DelayPart { connection: delay_connection(&self.view.scene), speaker_id: d.speaker.as_str().to_string(), text, ways, columns, line: d.line.clone(), recovery: d.recovery.as_ref().map(|(s, a)| (s.clone(), self.button(a))), offer: d.offer.as_ref().map(|a| self.button(a)), exact }
    }
}

/// The panel's line, with *Tap* where the panel says *Click*: a phone is
/// tapped.
fn tapped(lang: Lang, line: &str) -> String {
    if line == t!(lang, ClickSpeaker) {
        t!(lang, PhoneTapSpeaker)
    } else if line == t!(lang, ClickSpeakerApps) {
        t!(lang, PhoneTapSpeakerApps)
    } else {
        line.to_string()
    }
}

/// A row as a phone gets it. Its *Why?* and its settings are help on the
/// PC: on a phone the row says its state, and names the help by the label
/// it has on the PC while this run has the `window` that shows it.
fn entry(view: &View, row: &Row, window: bool) -> Entry {
    let id = row.place.speaker().map(|s| s.as_str().to_string()).unwrap_or_default();
    Entry {
        id,
        name: row.name.clone(),
        state: row.text.clone(),
        current: row.marked,
        can_switch: !row.marked && !row.grey && row.command.as_ref().is_some_and(|cmd| matches!(cmd, Command::Switch { .. }) && done_here(view, cmd)),
        warn: row.mark == Some(Mark::Warn),
        busy: row.state == RowState::Connecting,
        spoken: row.spoken.clone(),
        on_pc: row.link.as_ref().filter(|help| window && !done_here(view, &help.command)).map(|help| t!(view.lang, PhoneOnPc, act = &help.label)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::command::Open;
    use super::super::samples;
    use super::super::view::view;
    use super::*;

    fn view_of(sample: &str) -> View {
        view(samples::named(sample), Some(&samples::kitchen()), false, 1)
    }

    fn status_of(sample: &str) -> Status {
        status(&view_of(sample))
    }

    /// Every sample, with its view.
    fn every_view() -> Vec<(&'static str, View)> {
        samples::all().into_iter().map(|s| (s.name, view(s.scene, Some(&samples::kitchen()), false, 1))).collect()
    }

    /// Every act a page offers, by name.
    fn acts_on(s: &Status) -> Vec<String> {
        let offers = [Some(&s.place.offers), s.message.as_ref().map(|m| &m.offers), s.search.as_ref().map(|x| &x.offers)];
        let mut names: Vec<String> = offers.into_iter().flatten().flat_map(|o| o.buttons.iter().map(|b| b.act.clone())).collect();
        if let Some(d) = &s.delay {
            for o in d.ways.iter().flat_map(|w| &w.options) {
                names.extend(o.act.clone());
                names.extend(o.cancel.as_ref().map(|b| b.act.clone()));
            }
            names.extend(d.offer.iter().map(|b| b.act.clone()));
            names.extend(d.recovery.iter().map(|(_, b)| b.act.clone()));
            names.extend(d.exact.as_ref().and_then(|e| e.default.as_ref()).map(|b| b.act.clone()));
        }
        names
    }

    #[test]
    fn playing_on_either_airplay_way_has_the_same_status() {
        for sample in ["airplay-recovery", "airplay-silence"] {
            assert_eq!(status_of(sample).place.state, "Playing", "{sample}");
        }
    }

    #[test]
    fn a_speaker_that_plays_shows_its_volume_and_its_delay_in_the_panels_words() {
        let s = status_of("kitchen-playing");
        assert_eq!(s.place.name, "Kitchen");
        assert_eq!(s.place.state, "Playing");
        assert_eq!(s.place.sign, "playing");
        let v = s.place.volume.as_ref().unwrap();
        assert!(v.enabled);
        assert_eq!(v.label, "Kitchen volume");
        let d = s.delay.as_ref().expect("the delay control");
        assert_eq!(d.speaker_id, samples::kitchen().as_str());
        let words: Vec<(&str, Vec<&str>)> =
            d.columns.iter().map(|c| (c.question.as_str(), c.buttons.iter().map(|b| b.label.as_str()).collect())).collect();
        assert_eq!(
            words,
            [
                ("Sound lags the video?", vec!["100 ms less delay", "25 ms less delay"]),
                ("Sound cutting out?", vec!["100 ms more delay", "25 ms more delay"]),
            ]
        );
        assert_eq!((d.columns[0].buttons[1].change, d.columns[0].buttons[1].ms), ("remove", 25));
        assert!(s.message.is_none());
    }

    #[test]
    fn this_pc_is_in_the_list_and_can_be_switched_back_to() {
        let s = status_of("kitchen-playing");
        let pc = &s.places[0];
        assert_eq!((pc.id.as_str(), pc.name.as_str()), ("pc-output:Speakers", "This PC: Speakers"));
        assert_eq!(s.places[1].name, "This PC: Headphones");
        assert!(s.places[1].can_switch && !s.places[1].current);
        assert!(pc.can_switch && !pc.current);
        let kitchen = s.places.iter().find(|e| e.name == "Kitchen").unwrap();
        assert!(kitchen.current && !kitchen.can_switch);
        // On this PC: This PC is the place, and the speakers are offered.
        let s = status_of("pc-plain");
        assert_eq!(s.place.id, THIS_PC_ID);
        assert!(s.places[0].current && !s.places[0].can_switch);
        assert!(s.places.iter().any(|e| e.name == "Kitchen" && e.can_switch));
        assert!(s.delay.is_none());
        let headphones = status_of("pc-headphones-connected");
        assert!(!headphones.places[0].current && headphones.places[0].can_switch);
        assert!(headphones.places[1].current && !headphones.places[1].can_switch);

        let single = status(&view(samples::scene(), None, false, 1));
        assert_eq!(single.places[0].id, THIS_PC_ID);
        assert!(single.places[0].can_switch);
    }

    #[test]
    fn outputs_with_the_same_short_name_match_the_panel_and_tray() {
        let mut scene = samples::named("kitchen-playing");
        let usb_id = scene.outputs[1].id.clone();
        scene.outputs[1].name = "Speakers".into();
        scene.outputs[1].friendly = "Speakers (USB Audio)".into();
        scene.situation.pc_output = Some(usb_id);

        for on_pc in [false, true] {
            if on_pc { samples::on_pc(&mut scene); }
            let v = view(scene.clone(), None, false, 1);
            let phone = status(&v);
            for (i, label) in ["Speakers (Realtek Audio)", "Speakers (USB Audio)"].iter().enumerate() {
                let panel = &v.panel.list.this_pc.outputs[i];
                let tray = &v.tray.menu[2 + i];
                let entry = &phone.places[i];
                assert_eq!(panel.name, *label);
                assert_eq!(panel.spoken, format!("This PC: {label}"));
                assert_eq!(tray.label, panel.spoken);
                assert_eq!(entry.name, tray.label);
                assert_eq!(entry.spoken, entry.name);
                let id = &scene.outputs[i].id;
                assert_eq!(entry.id, format!("{OUTPUT_PREFIX}{}", id.as_str()));
                assert_eq!(panel.command, Command::SwitchOutput(id.clone()));
                assert_eq!(panel.marked, on_pc && i == 1);
                assert_eq!(tray.checked, panel.marked);
                assert_eq!(entry.current, panel.marked);
                assert_eq!(entry.can_switch, !entry.current);
            }
        }
    }

    #[test]
    fn reported_phone_rows_follow_the_same_action_rule_as_every_offer() {
        for (name, view) in every_view() {
            let status = status(&view);
            for row in &view.panel.list.rows {
                let id = row.place.speaker().unwrap();
                let place = status.places.iter().find(|p| p.id == id.as_str()).unwrap();
                let allowed = !row.marked && !row.grey && row.command.as_ref().is_some_and(|c| matches!(c, Command::Switch { .. }) && done_here(&view, c));
                assert_eq!(place.can_switch, allowed, "{name}: {}", row.name);
            }
        }
    }

    #[test]
    fn the_volume_number_is_the_panels() {
        let s = status_of("kitchen-muted");
        let v = s.place.volume.unwrap();
        assert!(v.muted);
        // Muted, the panel says so where the level is, and so does the page.
        assert_eq!((v.number.as_str(), v.mute_label.as_str()), ("Muted", "Unmute Kitchen"));
        let v = status_of("kitchen-playing").place.volume.unwrap();
        assert_eq!((v.muted, v.number.as_str()), (false, "32"));
    }

    #[test]
    fn a_speaker_that_isnt_found_is_listed_but_not_offered() {
        let s = status_of("kitchen-playing");
        let garage = s.places.iter().find(|e| e.name == "Garage").expect("the grey row");
        assert_eq!(garage.state.as_deref(), Some("Not found"));
        assert!(!garage.can_switch);
    }

    #[test]
    fn the_phone_names_the_pc_help_for_a_missing_speaker() {
        let v = view_of("pc-plain");
        let row = v.panel.list.rows.iter().find(|row| row.name == "Garage").unwrap();
        let help = row.link.as_ref().expect("Garage has a help action on the PC");
        assert_eq!(help.command, Command::Open(Open::SpeakerMissing(row.place.speaker())));
        let s = status(&v);
        let garage = s.places.iter().find(|p| p.name == row.name).unwrap();
        let mut visible = serde_json::to_value(garage).unwrap();
        visible.as_object_mut().unwrap().remove("spoken");
        let guidance = format!("{visible} {}", serde_json::to_string(&s.message).unwrap());
        assert!(guidance.contains(&help.label) || guidance.contains("Speaker missing?"),
            "no visible route to Garage’s help: {guidance}");
    }

    /// Wherever a row's help is in the app's window, the phone names it
    /// by the label it has there: every row of every sample.
    #[test]
    fn every_row_whose_help_is_on_the_pc_names_it_by_its_label() {
        let mut named = 0;
        for (name, v) in every_view() {
            let s = status(&v);
            for row in &v.panel.list.rows {
                let id = row.place.speaker().unwrap().as_str().to_string();
                let entry = s.places.iter().find(|e| e.id == id).unwrap_or_else(|| panic!("{name}: no row for {id}"));
                let expected = row.link.as_ref().map(|help| format!("On the PC, choose “{}”.", help.label));
                assert_eq!(entry.on_pc, expected, "{name}: {}", row.name);
                named += usize::from(expected.is_some());
            }
            // This PC and its outputs have no help of their own.
            let own = s.places.len() - v.panel.list.rows.len();
            assert!(s.places[..own].iter().all(|e| e.on_pc.is_none()), "{name}");
        }
        assert!(named > 0, "no sample has a row with help");
    }

    /// A run without a window sends nobody to a button on the PC: it says
    /// that there is no window, and how to get one, naming the same
    /// button. Every spot of every sample.
    #[test]
    fn a_run_without_a_window_names_no_button_on_the_pc_as_if_it_could_be_pressed() {
        fn spots(s: &Status) -> Vec<&Offers> {
            let mut all = vec![&s.place.offers];
            all.extend(s.message.as_ref().map(|m| &m.offers));
            all.extend(s.search.as_ref().map(|search| &search.offers));
            all
        }
        let (mut one, mut either) = (0, 0);
        for (name, v) in every_view() {
            let with_window = status(&v);
            let without = status_for_run(&v, false);
            for (here, there) in spots(&with_window).into_iter().zip(spots(&without)) {
                // What a phone does itself is the same in both.
                assert_eq!(here.buttons, there.buttons, "{name}");
                let Some(on_pc) = &here.on_pc else {
                    assert_eq!(there.on_pc, None, "{name}");
                    continue;
                };
                let said = there.on_pc.as_ref().unwrap_or_else(|| panic!("{name}: nothing said for {on_pc}"));
                assert!(!said.contains("On the PC, choose"), "{name}: {said}");
                assert!(said.starts_with("This run of Stream To Speaker has no window (it was started with --headless). To choose “"), "{name}: {said}");
                assert!(said.ends_with(", stop it and start it without --headless."), "{name}: {said}");
                // The same labels, in the same order.
                let labels = |text: &str| text.split('“').skip(1).map(|rest| rest.split('”').next().unwrap().to_string()).collect::<Vec<_>>();
                assert_eq!(labels(said), labels(on_pc), "{name}");
                if labels(on_pc).len() == 1 { one += 1 } else { either += 1 }
            }
            // A row's help is a page of the window: nothing is said about it.
            assert!(without.places.iter().all(|e| e.on_pc.is_none()), "{name}");
            // Nothing else on the page differs.
            let mut same = without.clone();
            same.place.offers.on_pc.clone_from(&with_window.place.offers.on_pc);
            if let (Some(m), Some(w)) = (&mut same.message, &with_window.message) { m.offers.on_pc.clone_from(&w.offers.on_pc); }
            if let (Some(s), Some(w)) = (&mut same.search, &with_window.search) { s.offers.on_pc.clone_from(&w.offers.on_pc); }
            for (e, w) in same.places.iter_mut().zip(&with_window.places) { e.on_pc.clone_from(&w.on_pc); }
            assert_eq!(same, with_window, "{name}");
        }
        assert!(one > 0 && either > 0, "covered: {one} with one button, {either} with two");
        // A pick that only the window can make, as a phone or a script is told.
        let views = every_view();
        let (_, v) = &views[0];
        let kitchen = samples::kitchen();
        let name = v.scene.speaker_name(&kitchen);
        let refusal = super::super::command::Refusal::OnlyFromWindow { speaker: kitchen };
        let text = |window| super::super::view::refusal_text_for_run(Lang::English, &refusal, v, window);
        assert_eq!(text(true), format!("To play on “{name}”, pick it in the Stream To Speaker window."));
        assert_eq!(text(false), format!("This run of Stream To Speaker has no window (it was started with --headless). To play on “{name}”, stop it, start it without --headless and pick “{name}” in the window."));
        // Every other refusal is the same in both.
        let other = super::super::command::Refusal::UnknownPlace { name: "Office".into() };
        assert_eq!(super::super::view::refusal_text_for_run(Lang::English, &other, v, false), super::super::view::refusal_text(Lang::English, &other, v));
        // A script without access: Settings is a window.
        for enabled in [false, true] {
            let (with, without) = (scripts_access_error(Lang::English, enabled, true), scripts_access_error(Lang::English, enabled, false));
            assert!(with.contains("In Settings, "), "{with}");
            assert!(!without.contains("In Settings, "), "{without}");
            assert!(without.contains("This run of Stream To Speaker has no window (it was started with --headless). To "), "{without}");
            assert!(without.contains(", stop it, start it without --headless and "), "{without}");
            // What a script reads first is the same.
            let first = |text: &str| text.split(". ").next().unwrap().to_string();
            assert_eq!(first(&with), first(&without));
        }
        // The link that stopped working: Settings is a window, too.
        let gone = page_words(Lang::English, "DESKTOP-7Q", false).link_gone;
        assert_eq!(gone, "This link no longer works. This run of Stream To Speaker has no window (it was started with --headless). On the PC, stream-to-speaker.exe --web-link prints the link: run it as the Windows account the app runs under. If “Control from your phone” is off, start the app with --web.");
    }

    #[test]
    fn the_page_gets_the_words_for_a_typed_delay_it_has_to_drop() {
        let mut found = 0;
        for (name, v) in every_view() {
            let Some(d) = status(&v).delay else { continue };
            let Some(exact) = d.exact else { continue };
            let speaker = v.scene.speaker_name(&super::super::state::SpeakerId::new(&d.speaker_id));
            assert_eq!(exact.dropped, format!("The delay typed for {speaker} wasn’t set."), "{name}");
            found += 1;
        }
        assert!(found > 0, "no sample has a delay to type in");
    }

    #[test]
    fn every_speaker_is_listed() {
        for sample in ["twelve-speakers", "many-speakers"] {
            let v = view(samples::named(sample), None, false, 1);
            let s = status(&v);
            // More speakers than a short list holds, and each is there.
            assert!(v.panel.list.rows.len() >= 12, "{sample}: {}", v.panel.list.rows.len());
            assert_eq!(s.places.len(), v.scene.outputs.len().max(1) + v.panel.list.rows.len(), "{sample}");
        }
    }

    #[test]
    fn the_phone_lists_the_group_and_both_pairs_as_the_panel_does() {
        let v = view_of("kitchen-pairs");
        let s = status(&v);
        let names = s.places.iter().skip(v.scene.outputs.len().max(1)).map(|r| &r.name).collect::<Vec<_>>();
        assert_eq!(names, v.panel.list.rows.iter().map(|r| &r.name).collect::<Vec<_>>());
        let row = |id: &str| s.places.iter().find(|r| r.id == id).unwrap();
        assert_eq!(row("living").name, "Living Room + Dining Room");
        assert!(row("den").can_switch);
        let waiting = row("bedroom");
        assert_eq!(waiting.state.as_deref(), Some("1 of 2 found · can’t play yet"));
        assert!(!waiting.can_switch);
        assert!(!v.scene.situation.speaker(&samples::id("bedroom")).unwrap().can_chime);
    }

    #[test]
    fn what_the_panel_says_instead_of_the_delay_comes_along() {
        let s = status_of("pc-kitchen-stopped-responding");
        let m = s.message.expect("the note");
        assert!(m.title.is_some() && m.warn, "{m:?}");
        // The panel's hint, in a phone's verb.
        let s = status_of("pc-plain");
        assert_eq!(s.message.map(|m| m.text), Some("Tap a speaker to play this PC’s sound on it.".to_string()));
        for (name, v) in every_view() {
            let text = status(&v).message.map(|m| m.text).unwrap_or_default();
            assert!(!text.contains("Click"), "{name}: {text}");
        }
    }

    #[test]
    fn a_switch_that_connects_can_be_cancelled_from_the_phone() {
        let v = view_of("pc-connecting-to-kitchen");
        let m = status(&v).message.expect("the line");
        let [cancel] = m.offers.buttons.as_slice() else { panic!("{m:?}") };
        assert_eq!(cancel.label, "Cancel");
        assert_eq!(cancel.spoken.as_deref(), Some("Cancel connecting to Kitchen"));
        assert_eq!(act(&v, &cancel.act), Some(guarded(&v.scene, Command::CancelSwitch)));
        assert_eq!(m.offers.on_pc, None);
    }

    #[test]
    fn cancel_is_bound_to_the_attempt_and_speaker_shown() {
        let mut v = view_of("pc-connecting-to-kitchen");
        v.scene.attempt = Some(7);
        let cancel = status(&v).message.unwrap().offers.buttons[0].act.clone();
        assert!(act(&v, &cancel).is_some());
        v.scene.attempt = Some(8);
        assert!(act(&v, &cancel).is_none());
        v.scene.situation.picking.as_mut().unwrap().speaker = super::super::state::SpeakerId::new("den");
        assert!(act(&v, &cancel).is_none());
    }

    #[test]
    fn a_notes_button_is_on_the_phone_or_the_page_says_where_on_the_pc() {
        let (mut here, mut on_pc, mut questions) = (0, 0, 0);
        for (name, v) in every_view() {
            let s = status(&v);
            match &v.panel.about {
                About::Note(n) => {
                    let m = s.message.as_ref().unwrap();
                    match &n.button {
                        Some(b) if done_here(&v, &b.command) => {
                            here += 1;
                            let [button] = m.offers.buttons.as_slice() else { panic!("{name}: {m:?}") };
                            assert_eq!(button.label, b.label, "{name}");
                            assert_eq!(act(&v, &button.act).as_ref(), Some(&guarded(&v.scene, b.command.clone())), "{name}");
                            assert_eq!(m.offers.on_pc, None, "{name}");
                        }
                        Some(b) => {
                            on_pc += 1;
                            assert!(m.offers.buttons.is_empty(), "{name}: {m:?}");
                            assert_eq!(m.offers.on_pc, Some(format!("On the PC, choose “{}”.", b.label)), "{name}");
                        }
                        None => assert_eq!(m.offers, Offers::default(), "{name}"),
                    }
                }
                About::Question(q) => {
                    questions += 1;
                    let m = s.message.as_ref().unwrap();
                    assert!(m.offers.buttons.is_empty(), "{name}: {m:?}");
                    let said = format!("On the PC, choose “{}” or “{}”.", q.yes.label, q.no.label);
                    assert_eq!(m.offers.on_pc, Some(said), "{name}");
                }
                _ => {}
            }
        }
        assert!(here > 0 && on_pc > 0 && questions > 0, "covered: {here} here, {on_pc} on the PC, {questions} questions");
    }

    #[test]
    fn a_switch_the_app_would_ask_about_is_named_for_the_pc_not_offered() {
        // Kitchen may be playing something else: its note's *Switch to
        // Kitchen* is made in the app's window, after its question.
        let v = view_of("pc-kitchen-playing-something-else");
        let m = status(&v).message.expect("the note");
        assert!(m.offers.buttons.is_empty(), "{m:?}");
        assert_eq!(m.offers.on_pc.as_deref(), Some("On the PC, choose “Switch to Kitchen”."));
        // The same switch where Kitchen can play is a button.
        let v = view_of("pc-kitchen-available-again");
        let m = status(&v).message.expect("the note");
        assert_eq!(m.offers.buttons.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["Switch to Kitchen"]);
    }

    #[test]
    fn the_way_in_use_can_be_changed_and_the_delay_typed_in() {
        let v = view_of("kitchen-playing");
        let d = status(&v).delay.unwrap();
        assert!(d.text.contains("about 0.15 s delay"), "{}", d.text);
        let ways = d.ways.as_ref().expect("Kitchen's ways");
        assert_eq!(ways.label, "How this PC sends sound to Kitchen");
        let chosen: Vec<_> = ways.options.iter().filter(|o| o.chosen).collect();
        assert_eq!(chosen.len(), 1);
        assert!(chosen[0].act.is_none() && chosen[0].gives.starts_with("about"), "{:?}", chosen[0]);
        let other = ways.options.iter().find(|o| !o.chosen).unwrap();
        assert!(matches!(act(&v, other.act.as_ref().unwrap()), Some(Command::ChooseWay { .. })), "{other:?}");
        let exact = d.exact.as_ref().expect("the exact delay");
        assert_eq!((exact.open.as_str(), exact.label.as_str(), exact.unit.as_str(), exact.set.as_str()), ("Type an exact delay…", "Delay", "ms", "Set"));
        let k = v.scene.speaker(&samples::kitchen()).unwrap();
        let in_use = k.ways.iter().find(|w| w.way == k.way).unwrap().delay;
        assert_eq!(i64::from(exact.ms), in_use.total_ms());
        assert_eq!(exact.default.is_some(), in_use.change_ms != 0);
    }

    #[test]
    fn a_changed_delay_can_go_back_to_the_speakers_own() {
        let mut found = false;
        for (name, v) in every_view() {
            let Some(exact) = status(&v).delay.and_then(|d| d.exact) else { continue };
            let Some(default) = exact.default else { continue };
            found = true;
            assert!(default.label.starts_with("Use the default: "), "{name}: {default:?}");
            assert!(matches!(act(&v, &default.act), Some(Command::PhoneControl { command, .. }) if matches!(*command, Command::UseDefaultDelay(_))), "{name}");
        }
        assert!(found, "no sample has a changed delay");
    }

    #[test]
    fn a_delay_that_cant_change_has_no_field_and_its_buttons_stop_where_the_panels_do() {
        let s = status_of("homepod-steady-only");
        let d = s.delay.unwrap();
        assert!(d.columns.iter().all(|c| !c.enabled) && d.exact.is_none(), "{d:?}");
        let s = status_of("kitchen-least-delay");
        let d = s.delay.unwrap();
        assert!(!d.columns[0].enabled && d.columns[1].enabled, "{d:?}");
        assert!(d.line.is_some() && d.exact.is_some());
    }

    #[test]
    fn every_button_names_an_act_the_phone_can_do() {
        for (name, v) in every_view() {
            let s = status(&v);
            for a in acts_on(&s) {
                let command = act(&v, &a).unwrap_or_else(|| panic!("{name}: {a} names nothing"));
                assert!(doable(&command), "{name}: {command:?}");
            }
        }
        assert_eq!(act(&view_of("kitchen-playing"), "0000000000000000"), None);
    }

    #[test]
    fn what_only_the_apps_windows_do_is_never_a_button() {
        let k = samples::kitchen();
        for command in [
            Command::Open(Open::Settings),
            Command::Open(Open::SettingsFolder),
            Command::Open(Open::ShowSettingsCopy),
            Command::Open(Open::Pair(k.clone())),
            Command::Confirm { seq: 7, yes: true },
            Command::CloseNote,
            Command::ClosePopup,
            Command::RepairOutput,
            Command::TurnOnOutput,
            Command::PlayTakingOver(k.clone()),
            Command::PlayChime { speaker: k.clone(), confirmed: false },
            Command::PlayTestSound(k.clone()),
            Command::RemoveSpeaker(k.clone()),
            Command::ResetSpeaker(k.clone()),
            Command::Quit,
        ] {
            assert!(!doable(&command), "{command:?}");
        }
    }

    #[test]
    fn the_words_for_when_the_app_cant_be_asked() {
        let w = page_words(Lang::English, "DESKTOP-7Q", true);
        assert_eq!(w.cant_reach, "Can’t reach DESKTOP-7Q. Last update {time}.");
        assert_eq!(w.try_again, "Try DESKTOP-7Q again");
        assert_eq!(w.link_gone, "This link no longer works. In Settings on the PC, make sure “Control from your phone” is on. Choose “Copy link”, or scan the code. If the code is hidden, choose “Show the code and link”.");
    }

    #[test]
    fn every_sample_makes_a_page_whose_rows_have_ids_and_names() {
        for (name, v) in every_view() {
            let s = status(&v);
            assert!(s.places.iter().all(|e| !e.id.is_empty() && !e.name.is_empty()), "{name}: {:?}", s.places);
            assert_eq!(s.places.iter().filter(|e| e.current).count(), 1, "{name}");
            serde_json::to_string(&s).unwrap();
        }
    }
}
