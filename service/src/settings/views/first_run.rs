//! The root page of the ordinary window while the engine is in first run.
use egui::Ui;

use super::parts::{gap, page_button, page_link, slider_line, switch_line};
use crate::model::{
    command::FirstRunAction,
    panel::{About, NoteView, QuestionView},
    situation::{Confirm, FirstRunStep, Standing},
    text::t,
    Command, Open, Snapshot, SpeakerId,
};
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::surface::ChimePicker;
use crate::ui::{button::Button, theme::size};

pub(crate) struct FirstRunPage {
    pub step: FirstRunStep,
    pub tray: bool,
    picker: ChimePicker,
    default: WelcomeDefault,
}

impl FirstRunPage {
    pub fn new(step: FirstRunStep) -> Self {
        Self {
            step,
            tray: true,
            picker: ChimePicker::default(),
            default: WelcomeDefault::default(),
        }
    }

    pub fn same_page(&self, new: &FirstRunStep) -> bool {
        match (&self.step, new) {
            (FirstRunStep::Two { speaker: a, .. }, FirstRunStep::Two { speaker: b, .. }) => a == b,
            (a, b) => a == b,
        }
    }
}

fn action(ask: &mut dyn FnMut(Ask), act: FirstRunAction) {
    ask(Ask::Command(Command::FirstRunAction(act)));
}

fn plain(ui: &mut Ui, words: &str) {
    let t = crate::ui::theme::Theme::of(ui.ctx());
    crate::surface::grid::page_paragraph(ui, words, t.font(size::BODY), t.c.text);
}

fn show_note(ui: &mut Ui, note: &NoteView, ask: &mut dyn FnMut(Ask)) {
    let theme = crate::ui::theme::Theme::of(ui.ctx());
    ui.label(crate::surface::grid::box_title(ui, &note.title, ui.available_width(), &theme));
    plain(ui, &note.sentence);
    if let Some(a) = &note.button {
        if page_button(&a.label).show(ui).clicked() {
            match &a.command {
                Command::Open(page) => ask(Ask::Open(page.clone())),
                cmd => ask(Ask::Command(cmd.clone())),
            }
        }
    }
}

pub(super) fn question(ui: &mut Ui, snap: &Snapshot, speaker: &SpeakerId, default: &mut WelcomeDefault) -> Option<Command> {
    if let Some(failure) = snap.scene.situation.pick_failed.as_ref().filter(|p|
        &p.speaker == speaker && (p.by == crate::model::situation::SwitchBy::FirstRun
            || matches!(snap.scene.situation.first_run, Some(FirstRunStep::Two { .. })))) {
        let (title, _) = crate::model::notes::didnt_get_ready(&snap.scene, speaker, &failure.why);
        plain(ui, &title);
        use crate::model::{situation::PickWhy, state::Secret};
        if matches!(snap.scene.situation.first_run, Some(FirstRunStep::One)) && snap.scene.speaker(speaker).is_some() {
            match failure.why {
                PickWhy::NeedsSecret(Secret::Password) | PickWhy::WrongSecret(Secret::Password) => {
                    if page_button(&t!(snap.lang, EnterThePassword)).show(ui).clicked() {
                        return Some(Command::Open(Open::WelcomePassword(speaker.clone())));
                    }
                }
                PickWhy::NeedsSecret(Secret::Code) | PickWhy::WrongSecret(Secret::Code) => {
                    if page_button(&t!(snap.lang, EnterTheCode)).show(ui).clicked() {
                        return Some(Command::FirstRunAction(FirstRunAction::Chime(speaker.clone())));
                    }
                }
                _ => {}
            }
        }
        return None;
    }
    let Some(q) = snap
        .scene
        .situation
        .confirm_in_panel
        .as_ref()
        .filter(|q| q.what.speaker() == speaker)
    else {
        return None;
    };
    let About::Question(words) = &snap.panel.about else {
        return None;
    };
    let line = if matches!(q.what, Confirm::ChimeBusy { .. }) {
        t!(
            snap.lang,
            SetChimeBusy,
            speaker = &snap.scene.speaker_name(speaker)
        )
    } else {
        format!("{} {}", words.title, words.sentence)
    };
    plain(ui, &line);
    let answer = confirmation_buttons(ui, words, default);
    gap(ui);
    answer
}

/// Remember the action, so a fresh default gets focus once and a repaint
/// (including a volume change) leaves the person's Tab choice alone.
#[derive(Default)]
pub(super) struct WelcomeDefault(Option<Command>);

impl WelcomeDefault {
    fn button(&mut self, ui: &mut Ui, button: Button<'_>, command: Command) -> Option<Command> {
        let response = button.target(&command).default_action(true).show(ui);
        if self.0.as_ref() != Some(&command) {
            response.request_focus();
            crate::ui::look::set_focus_visible(ui.ctx(), true);
            if !ui.clip_rect().contains_rect(response.rect) { response.scroll_to_me(None); }
            self.0 = Some(command.clone());
        }
        response.clicked().then_some(command)
    }

    pub(super) fn reset(&mut self) { self.0 = None; }
}

fn escape(ui: &Ui) -> bool {
    ui.input_mut(|i| i.focused && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
}

fn confirmation_buttons(ui: &mut Ui, words: &QuestionView, default: &mut WelcomeDefault) -> Option<Command> {
    ui.horizontal_wrapped(|ui| {
        let yes = page_button(&words.yes.label).target(&words.yes.command).max_width(ui.max_rect().width()).show(ui);
        let no = default.button(ui, page_button(&words.no.label), words.no.command.clone());
        if escape(ui) { Some(words.no.command.clone()) }
        else { no.or_else(|| yes.clicked().then(|| words.yes.command.clone())) }
    }).inner
}

impl crate::model::view::WelcomeOperation {
    pub(super) fn show(&self, ui: &mut Ui, default: &mut WelcomeDefault, ask: &mut dyn FnMut(Ask)) {
        let command = match self {
            Self::Confirm(q) => {
                plain(ui, &q.sentence);
                confirmation_buttons(ui, q, default)
            }
            Self::Connecting { cancel: Some(action), .. } => {
                let button = Button::primary(&action.label).text_size(size::BODY)
                    .accessible_name(action.spoken.as_ref().unwrap_or(&action.label));
                default.button(ui, button, action.command.clone())
                    .or_else(|| escape(ui).then(|| action.command.clone()))
            }
            Self::Connecting { cancel: None, .. } => { default.reset(); None }
        };
        if let Some(c) = command { ask(Ask::Command(c)); }
    }
}

pub(super) fn chime_volume(
    ui: &mut Ui,
    snap: &Snapshot,
    name: &str,
    level: u8,
    limit: u8,
    ask: &mut dyn FnMut(Ask),
) {
    let lang = snap.lang;
    let label = t!(lang, FirstVolume, speaker = name);
    let value = t!(lang, VolumeNumber, level = level);
    if let Some(level) = slider_line(
        ui,
        &label,
        &value,
        f32::from(level),
        0.0..=f32::from(limit),
        1.0,
        &label,
    ) {
        action(ask, FirstRunAction::ChimeVolume(level as u8));
    }
}

impl ViewContent for FirstRunPage {
    fn has_back(&self, snap: &Snapshot) -> bool {
        matches!(self.step, FirstRunStep::Two { .. }) && snap.welcome_operation.is_none()
    }

    fn bar(&self, snap: &Snapshot) -> ViewBar {
        if let Some(pending) = &snap.welcome_operation {
            return ViewBar { title: pending.title().to_owned(), ..Default::default() };
        }
        let title = match &self.step {
            FirstRunStep::One if snap.scene.situation.only_some_apps => t!(snap.lang, FirstPickAppsTitle),
            FirstRunStep::One => t!(snap.lang, FirstPickTitle),
            FirstRunStep::Two { speaker, level: None, .. } if snap.scene.situation.only_some_apps => t!(
                snap.lang, FirstSwitchAppsTitle, speaker = &snap.scene.speaker_name(speaker)
            ),
            FirstRunStep::Two { speaker, level: None, .. } => t!(
                snap.lang, FirstSwitchTitle, speaker = &snap.scene.speaker_name(speaker)
            ),
            FirstRunStep::Two { speaker, .. } => t!(
                snap.lang,
                FirstHearTitle,
                speaker = &snap.scene.speaker_name(speaker)
            ),
            FirstRunStep::Three { speaker } if snap.scene.situation.place_speaker() != Some(speaker)
                || matches!(snap.panel.about, About::Note(_)) => snap.panel.place.name.clone(),
            FirstRunStep::Three { .. } => {
                let place = &snap.panel.place;
                // That the speaker plays is the person's to say: without
                // their *I heard it* the bar gives the place and its status.
                if snap.scene.situation.heard_at_welcome && place.whole_pc_is_playing(&snap.scene) {
                    t!(snap.lang, FirstPlayingTitle, speaker = &place.name)
                } else {
                    let ready_for_apps = snap.scene.situation.only_some_apps
                        && (place.state.sign == crate::model::panel::Sign::Bars || place.state.text == t!(snap.lang, OnlyChosenApps));
                    return ViewBar {
                        title: if ready_for_apps { t!(snap.lang, FirstAppsTitle, speaker = &place.name) } else { place.name.clone() },
                        line: Some(place.state.text.clone()),
                        button: None,
                    };
                }
            }
        };
        ViewBar {
            title,
            ..Default::default()
        }
    }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let speaker = match &self.step {
            FirstRunStep::One => None,
            FirstRunStep::Two { speaker, .. } | FirstRunStep::Three { speaker } => Some(speaker),
        };
        let id = egui::Id::new((std::mem::discriminant(&self.step), speaker));
        ui.push_id(id, |ui| self.content(ui, snap, ask));
    }

    fn has_links(&self, snap: &Snapshot) -> bool {
        !matches!(self.step, FirstRunStep::Three { .. }) && snap.welcome_operation.is_none()
    }

    fn links(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        match self.step {
            FirstRunStep::One => {
                for (label, page) in [
                    (t!(snap.lang, SpeakerMissing), Open::SpeakerMissing(None)),
                    (t!(snap.lang, Settings), Open::Settings),
                ] {
                    if page_link(&label).show(ui).clicked() {
                        ask(Ask::Open(page));
                    }
                }
                let on_pc = snap.scene.situation.place_speaker().is_none();
                let leave = if on_pc { t!(snap.lang, FirstUsePcForNow) } else { t!(snap.lang, Close) };
                if page_link(&leave).show(ui).clicked() {
                    if on_pc { ask(Ask::Command(Command::StayOnThisPc)); }
                    action(ask, FirstRunAction::Close);
                }
            }
            FirstRunStep::Two { .. } => {
                if page_link(&t!(snap.lang, ChooseAnotherSpeaker))
                    .show(ui)
                    .clicked()
                {
                    action(ask, FirstRunAction::ChooseAnother);
                }
            }
            FirstRunStep::Three { .. } => {}
        }
    }
}

impl FirstRunPage {
    fn content(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = snap.lang;
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        if let Some(pending) = &snap.welcome_operation {
            ui.push_id("welcome-pending", |ui| pending.show(ui, &mut self.default, ask));
            return;
        }
        if matches!(self.step, FirstRunStep::One | FirstRunStep::Two { level: None, .. })
            && snap.scene.situation.standing.contains(&Standing::NoSpeakerChosen) {
            plain(ui, &t!(lang, NoSpeakerChosen));
            plain(ui, &t!(lang, ChooseSpeakerLater));
            if page_button(&t!(lang, Close)).show(ui).clicked() { ask(Ask::Command(Command::CloseNote)); }
            gap(ui);
        }
        match &self.step {
            FirstRunStep::One => {
                if snap.scene.situation.confirm_in_panel.is_none() { self.default.reset(); }
                ui.scope(|ui| {
                    let commands = self.picker.show(ui, snap, |ui, instruction| {
                        if snap.scene.situation.standing.contains(&Standing::OutputMissing)
                            || snap.scene.repair == crate::model::scene::RepairNow::Running {
                            show_note(ui, &crate::model::notes::repair(&snap.scene), ask);
                        } else if let Some(words) = instruction {
                            plain(ui, words);
                        }
                        ui.spacing_mut().item_spacing.y = 0.0;
                    }, |ui, id| {
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            question(ui, snap, id, &mut self.default)
                        }).inner
                    });
                    for c in commands {
                        match c {
                            Command::Open(page) => ask(Ask::Open(page)),
                            c => ask(Ask::Command(c)),
                        }
                    }
                });
                use crate::model::facts::SearchPhase;
                if self.picker.is_empty() {
                    if let Some(adapter) = &snap.scene.notices.adapter_off {
                        plain(ui, &t!(lang, NoticeNotLooking, adapter = adapter));
                        if page_button(&t!(lang, SetLookEverywhere)).show(ui).clicked() { ask(Ask::Command(Command::SearchAllNetworks)); }
                    } else if matches!(snap.scene.search.phase, SearchPhase::NoneFound | SearchPhase::Off) {
                        if snap.scene.search.phase == SearchPhase::Off {
                            plain(ui, &t!(lang, SetFindSearchOff));
                        } else {
                            plain(ui, &t!(lang, NoSpeakersListed));
                        }
                        plain(ui, &t!(lang, SetShowsUpWhen));
                        plain(ui, &t!(lang, KindsBluetooth));
                        super::parts::open_sound_settings(ui, lang, ask);
                        plain(ui, &t!(lang, KindsCast));
                        if snap.scene.search.phase == SearchPhase::NoneFound && page_button(&t!(lang, SetSearchAgain)).show(ui).clicked() {
                            ask(Ask::Command(Command::SearchAgain));
                        }
                    }
                }
            }
            // Nothing to hear yet, so no volume to choose: the speaker
            // starts at its own level.
            FirstRunStep::Two { speaker, level: None, .. } => {
                let name = snap.scene.speaker_name(speaker);
                plain(ui, &if snap.scene.situation.only_some_apps { t!(lang, FirstNoChimeApps, speaker = &name) }
                    else { t!(lang, FirstNoChime, speaker = &name) });
                if let Some(command) = self.default.button(ui, Button::primary(&t!(lang, SwitchToSpeaker, speaker = &name)).text_size(size::BODY),
                    Command::FirstRunAction(FirstRunAction::UseWithoutChecking)) {
                    ask(Ask::Command(command));
                }
                if let Some(c) = question(ui, snap, speaker, &mut self.default) { ask(Ask::Command(c)); }
            }
            FirstRunStep::Two {
                speaker,
                level: Some(level),
                limit,
            } => {
                let name = snap.scene.speaker_name(speaker);
                plain(ui, &if snap.scene.situation.only_some_apps { t!(lang, FirstHearApps, speaker = &name) }
                    else { t!(lang, FirstHearLine, speaker = &name) });
                ui.horizontal(|ui| {
                    if let Some(command) = self.default.button(ui, Button::primary(&t!(lang, HeardIt)).text_size(size::BODY),
                        Command::FirstRunAction(FirstRunAction::Heard)) {
                        ask(Ask::Command(command));
                    }
                    if page_button(&t!(lang, DidntHear)).show(ui).clicked() {
                        ask(Ask::Open(Open::CantHear(Some(speaker.clone()))));
                    }
                });
                if let Some(c) = question(ui, snap, speaker, &mut self.default) { ask(Ask::Command(c)); }
                gap(ui);
                chime_volume(ui, snap, &name, *level, *limit, ask);
                if page_button(&t!(lang, PlayAgain)).show(ui).clicked() {
                    action(ask, FirstRunAction::ChimeAgain);
                }
            }
            FirstRunStep::Three { speaker } => {
                if snap.scene.situation.place_speaker() == Some(speaker) {
                    if snap.scene.situation.only_some_apps {
                        plain(ui, &t!(lang, SetSomeAppsHelp));
                        if page_link(&t!(lang, ChooseApps)).show(ui).clicked() { ask(Ask::Open(Open::VolumeMixer)); }
                    } else {
                        plain(ui, &if snap.scene.situation.pc_output.is_some() { t!(lang, FirstStays, speaker = &snap.scene.speaker_name(speaker)) } else { t!(lang, NothingToPlayOn) });
                    }
                }
                if snap.scene.situation.place_speaker() == Some(speaker) && page_link(&t!(lang, CantHear)).show(ui).clicked() {
                    ask(Ask::Open(Open::CantHear(Some(speaker.clone()))));
                }
                if let About::Note(note) = &snap.panel.about {
                    show_note(ui, note, ask);
                }
                if self.tray {
                    crate::shell::tray_guide::show(ui);
                    plain(ui, &crate::shell::tray_guide::sentence(ui, lang));
                    plain(ui, &t!(lang, FirstIcon));
                }
                gap(ui);
                if snap.scene.situation.only_some_apps {
                    super::settings_list::selected_apps_silence(ui, lang, snap.scene.start_at_sign_in);
                }
                if let Some(on) =
                    switch_line(ui, &t!(lang, SetStartAtSignIn), snap.scene.start_at_sign_in)
                {
                    action(ask, FirstRunAction::StartAtSignIn(on));
                }
                ui.horizontal(|ui| {
                    if let Some(command) = self.default.button(ui, Button::primary(&t!(lang, Done)).text_size(size::BODY),
                        Command::FirstRunAction(FirstRunAction::Done)) {
                        ask(Ask::Command(command));
                    }
                    if snap.scene.situation.can_switch_to_pc() && page_button(&t!(lang, SwitchToPc)).show(ui).clicked() {
                        ask(Ask::Command(Command::Switch { place: crate::model::Place::ThisPc, way: None }));
                        action(ask, FirstRunAction::Done);
                    }
                });
            }
        }
    }
}
