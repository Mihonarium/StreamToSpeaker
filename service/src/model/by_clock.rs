//! The views that share the panel's place and words outside the panel.

use super::command::{Command, Open};
use super::notes;
use super::panel::{place_part, switch, Act, QuestionView};
use super::scene::Scene;
use super::situation::{Cause, Confirm, Popup, Shown, Spot};
use super::state::Place;
use super::text::t;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopupView {
    pub title: String,
    pub sentence: Option<String>,
    pub button: Option<Act>,
    pub link: Option<Act>,
    /// The ×, with its name.
    pub close: Act,
}

pub fn popup(scene: &Scene) -> Option<Shown<PopupView>> {
    let shown = scene.situation.popups.popup.as_ref()?;
    let mut what = popup_words(scene, &shown.what);
    if let Popup::PlayingOn { speaker } = &shown.what {
        let place = place_part(scene);
        if scene.situation.place_speaker() != Some(speaker) || !place.whole_pc_is_playing(scene) {
            what.title = place.name;
            what.sentence = Some(place.state.text);
        }
    }
    Some(Shown { seq: shown.seq, since_ms: shown.since_ms, what })
}

pub(super) fn popup_words(scene: &Scene, what: &Popup) -> PopupView {
    let lang = scene.lang;
    let mut link = None;
    let (title, sentence, button) = match what {
        Popup::WindowClosed => {
            let words = window_words(scene);
            link = Some(words.quit);
            (words.title, Some(words.sentence), None)
        }
        Popup::Note(n) => {
            let v = notes::note(scene, n);
            let completed = n.ahead.is_none() && !n.available_again
                && matches!(scene.situation.spot, Spot::ThisPc(Some(_)))
                && !matches!(n.cause, Cause::HeadphonesGone { .. } | Cause::HeadphonesConnected { .. }
                    | Cause::PlayingAtStart { .. } | Cause::SwitchedAfterQuiet { .. }
                    | Cause::DidntGetReady { .. } | Cause::OtherNetwork { .. });
            let sentence = if !completed { v.sentence }
                else if scene.situation.only_some_apps { t!(lang, ChosenAppsNowOn, place = &scene.place_name()) }
                else { t!(lang, SoundIsOnPc) };
            (v.title, Some(sentence), v.button)
        }
        Popup::PlayingOn { speaker } => (
            t!(lang, PlayingTitle, speaker = &scene.speaker_name(speaker)),
            None,
            scene.situation.can_switch_to_pc().then(|| notes::switch_to_pc(lang)),
        ),
        Popup::OtherDevicePlaying { speaker, name, address, reading } => {
            let device = name.clone().unwrap_or_else(|| t!(lang, ListeningUnnamed, address = &address.to_string()));
            (if *reading { t!(lang, ListeningPopupTitle, device = &device) } else { t!(lang, ListeningRequestTitle, device = &device) }, Some(t!(lang, ListeningPopupBody, speaker = &scene.speaker_name(speaker))), None)
        }
        Popup::AlsoPlayingIn { room } => (
            t!(lang, NowAlsoPlaying, room = room),
            Some(t!(
                lang,
                GroupedInSonos,
                room = room,
                place = &scene.place_name()
            )),
            None,
        ),
        Popup::DidntGetReady { speaker, why } => {
            let (title, sentence) = notes::didnt_get_ready(scene, speaker, why);
            let button = notes::buffered_after_failure(scene, speaker, Some(why)).or_else(|| {
                use super::situation::PickWhy;
                matches!(why, PickWhy::NotResponding | PickWhy::BlockedHere | PickWhy::NeedsSecret(_) | PickWhy::WrongSecret(_))
                    .then(|| Act::open(t!(lang, OpenShort), Open::Panel))
            });
            (title, Some(sentence), button)
        }
        Popup::NoSpeakerChosen => (
            t!(lang, NoSpeakerChosen),
            Some(if matches!(scene.situation.spot, Spot::ThisPc(None)) { t!(lang, ChooseByClockOnly) } else { t!(lang, ChooseByClock, place = &scene.place_name()) }),
            None,
        ),
        Popup::CallOn { speaker } => {
            let v = notes::call_on(scene, speaker);
            (v.title, Some(v.sentence), v.button)
        }
    };
    PopupView { title, sentence, button, link, close: Act::new(t!(lang, Close), Command::ClosePopup) }
}

pub fn confirmation(scene: &Scene) -> Option<Shown<QuestionView>> {
    let shown = scene.situation.popups.confirmation.as_ref()?;
    let mut question = notes::question(scene, shown);
    if !scene.situation.only_some_apps && !matches!(scene.situation.spot, Spot::ThisPc(None)) && !matches!(shown.what, Confirm::ChimeBusy { .. }) {
        question.sentence = t!(
            scene.lang,
            UntilYouSwitch,
            sentence = &question.sentence,
            place = &scene.place_name()
        );
    }
    Some(Shown {
        seq: shown.seq,
        since_ms: shown.since_ms,
        what: question,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tray {
    pub tooltip: String,
    pub accent: bool,
    pub amber: bool,
    pub menu: Vec<MenuEntry>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub group_start: bool,
    pub enabled: bool,
    pub status: Option<String>,
    pub label: String,
    pub checked: bool,
    pub command: Option<Command>,
}

impl MenuEntry {
    fn new(label: String, command: Option<Command>) -> Self {
        Self {
            group_start: false,
            enabled: command.is_some(),
            status: None,
            label,
            checked: false,
            command,
        }
    }
    fn place(label: String, place: Place, checked: bool) -> Self {
        Self {
            group_start: false,
            enabled: true,
            status: None,
            label,
            checked,
            command: (!checked).then(|| switch(place)),
        }
    }
}

pub fn tray(scene: &Scene) -> Tray {
    tray_for_pick(scene, scene.situation.can_cancel_connection())
}

pub(crate) fn tray_for_pick(scene: &Scene, can_cancel: bool) -> Tray {
    let lang = scene.lang;
    let place = place_part(scene);
    let accent = scene.situation.place_speaker().is_some();
    let cancel = can_cancel.then_some(Command::CancelSwitch);
    let mut menu = vec![
        MenuEntry::new(t!(lang, AppName), None),
        MenuEntry::new(t!(lang, OpenShort), Some(Command::Open(Open::Panel))),
    ];
    // This PC: one entry, or one for each of its outputs when it has several
    // (each says it is this PC's, so none reads as a speaker on the network).
    if scene.outputs.len() > 1 {
        menu.extend(scene.outputs.iter().map(|output| {
            let checked = scene.situation.plays_on_output(&output.id);
            MenuEntry {
                group_start: false,
                enabled: true,
                status: None,
                label: t!(lang, PcOutputEntry, output = &scene.output_label(output)),
                checked,
                command: if checked { cancel.clone() } else { Some(Command::SwitchOutput(output.id.clone())) },
            }
        }));
    } else {
        let mut pc = MenuEntry::place(t!(lang, ThisPc), Place::ThisPc, !accent);
        if pc.checked { pc.command = cancel.clone(); }
        if accent && !scene.situation.can_switch_to_pc() { pc.enabled = false; pc.command = None; }
        menu.push(pc);
    }
    menu.extend(scene.ordered_speakers().into_iter().map(|s| {
        let row = super::panel::speaker_row(scene, s);
        MenuEntry {
            group_start: false, enabled: !row.grey, label: row.name, status: row.text, checked: row.marked,
            command: if row.marked { cancel.clone() } else { row.command },
        }
    }));
    menu[2].group_start = true;
    if let Some(id) = scene.situation.place_speaker().filter(|id| scene.speaker(id).is_some_and(|s| s.way != super::situation::WayChoice::Native)) {
        if let super::panel::About::Delay(d) = super::panel::delay_about(scene, id) {
            if let super::panel::DelayHead::Ways { lines, .. } = d.head {
                for (i, line) in lines.into_iter().enumerate() {
                    let mut entry = MenuEntry::new(line.spoken, line.command);
                    entry.group_start = i == 0;
                    entry.checked = line.chosen;
                    menu.push(entry);
                }
            }
        }
    }
    let settings = menu.len();
    menu.push(MenuEntry::new(
        t!(lang, Settings),
        Some(Command::Open(Open::Settings)),
    ));
    menu[settings].group_start = true;
    menu.push(MenuEntry::new(
        quit_label(scene, scene.situation.only_some_apps),
        Some(Command::Quit),
    ));
    // An amber icon over "This PC" doesn't say what happened: the title
    // of the note about a failure does. It is the note the panel shows
    // unless a question, a repair or a switch stands in its place. With a
    // speaker as the place, its state says it already.
    let why = scene
        .situation
        .note
        .as_ref()
        .filter(|n| scene.situation.amber && !accent && n.failure())
        .map(|n| notes::note(scene, n).title);
    let mut parts = vec![place.name, place.state.text];
    parts.extend(why);
    Tray {
        tooltip: format!("{} – {}", t!(lang, AppName), lang.join_parts(&parts)),
        amber: scene.situation.amber,
        accent,
        menu,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowWords {
    pub strip: Option<String>,
    pub title: String,
    pub sentence: String,
    pub quit: Act,
}

pub(crate) fn quit_label(scene: &Scene, selected_apps: bool) -> String {
    let lang = scene.lang;
    if selected_apps { t!(lang, QuitLeavingAppsSilent) }
    else if scene.situation.can_switch_to_pc() && scene.apps_on_ours.as_ref().is_none_or(Vec::is_empty) { t!(lang, QuitAndPlayOnPc) }
    else { t!(lang, Quit) }
}

pub fn window_words(scene: &Scene) -> WindowWords {
    let lang = scene.lang;
    WindowWords {
        strip: (!scene.situation.window_close_explained).then(|| t!(lang, WindowStrip)),
        title: t!(lang, AppStillRunning),
        sentence: t!(lang, IconByClock),
        quit: {
            let label = quit_label(scene, scene.situation.only_some_apps);
            let plain = label == t!(lang, Quit);
            let quit = Act::new(label, Command::Quit);
            if plain { quit.spoken(t!(lang, QuitTheApp)) } else { quit }
        },
    }
}
