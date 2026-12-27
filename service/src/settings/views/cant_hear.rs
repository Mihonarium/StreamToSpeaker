//! *Can't hear it?*: the chain from the apps to the speaker's volume,
//! checked live, stopping at the first broken link with its one action.

use std::sync::Arc;

use egui::Ui;

use crate::model::command::{Command, FirstRunAction, Open, VolumeOwner};
use crate::model::panel::Sign;
use crate::model::Snapshot;
use crate::model::state::SpeakerId;
use crate::model::situation::Standing;
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::ui::button::Button;
use crate::ui::text::{Para, Tone};
use crate::ui::theme::size;

use super::devices::{self, AllowedClick};
use super::parts::{buttons, gap, sentence};
use crate::settings::port::*;
use crate::settings::widgets::{check_line, Found};
use crate::settings::words::w;
use crate::settings::SettingsPort;
use crate::settings::{Dialog, ReportDialog};

pub struct CantHearView {
    port: Arc<dyn SettingsPort>,
    target: Option<SpeakerId>,
    visible: bool,
    welcome_default: super::first_run::WelcomeDefault,
}

impl CantHearView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        Self::for_speaker(port, None)
    }

    pub fn for_speaker(port: Arc<dyn SettingsPort>, target: Option<SpeakerId>) -> Self {
        CantHearView { port, target, visible: false, welcome_default: Default::default() }
    }
}

/// The check's buttons.
fn standard(label: &str) -> Button<'_> {
    Button::standard(label)
}

/// Whose level the place's is: a speaker's own, or the level this PC sends
/// to Music Assistant.
fn volume_owner(id: &SpeakerId) -> VolumeOwner {
    if id.is_music_assistant() {
        VolumeOwner::MusicAssistant
    } else {
        VolumeOwner::Speaker(id.clone())
    }
}

fn check_other_speaker(ui: &mut Ui, snap: &Snapshot, target: &SpeakerId, port: &dyn SettingsPort, ask: &mut dyn FnMut(Ask)) {
    let scene = &snap.scene;
    let lang = scene.lang;
    let name = scene.speaker_name(target);
    let place = scene.place_name();
    let checking = if matches!(scene.situation.spot, crate::model::situation::Spot::ThisPc(None)) {
        w!(lang, SetCheckSpeakerOnly, speaker = &name)
    } else if scene.situation.only_some_apps {
        w!(lang, SetCheckAppsNotOnSpeaker, place = &place, speaker = &name)
    } else {
        w!(lang, SetCheckNotOnSpeaker, place = &place, speaker = &name)
    };
    check_line(ui, Found::Info, &checking, None, |_| ());
    let state = snap.panel.list.rows.iter().find(|r| r.place.speaker().as_ref() == Some(target)).map(|r| &r.state);
    use crate::model::situation::{Away, Cause, PickWhy, RowState};
    if let Some(n) = scene.situation.note.as_ref().filter(|n| n.shows() && n.cause.speaker() == target) {
        let note = crate::model::notes::note(scene, n);
        check_line(ui, if n.failure() { Found::Bad } else { Found::Good }, &note.title, Some(&note.sentence), |ui| {
            if let Some(a) = note.button {
                if Button::standard(&a.label).max_width(ui.available_width()).show(ui).clicked() { ask(Ask::Command(a.command)); }
            }
        });
    } else if matches!(state, None | Some(RowState::NotFound | RowState::CantPlay)) {
        let title = if state == Some(&RowState::CantPlay) { w!(lang, SpeakerCantPlay, speaker = &name) } else { w!(lang, SpeakerNotFound, speaker = &name) };
        check_line(ui, Found::Bad, &title, None, |ui| {
            if Button::standard(&w!(lang, SpeakerMissing)).show(ui).clicked() {
                ask(Ask::Open(Open::SpeakerMissing(Some(target.clone()))));
            }
        });
    } else if state == Some(&RowState::NotResponding) {
        check_line(ui, Found::Bad, &w!(lang, NotRespondingTitle, speaker = &name), Some(&w!(lang, SetCheckTargetLine, speaker = &name)), |ui| {
            if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &name)).max_width(ui.available_width()).show(ui).clicked() {
                ask(Ask::Command(Command::TryAgain(target.clone())));
            }
        });
    } else if state == Some(&RowState::BlockedHere) {
        check_line(ui, Found::Bad, &w!(lang, BlockingHere, speaker = &name), None, |ui| {
            if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &name)).max_width(ui.available_width()).show(ui).clicked() {
                ask(Ask::Command(Command::TryAgain(target.clone())));
            }
        });
    } else {
        check_line(ui, Found::Info, &w!(lang, SetCheckSwitchToFollow, speaker = &name), None, |ui| {
            if Button::standard(&w!(lang, SwitchToSpeaker, speaker = &name)).enabled(state.is_some_and(|s| !s.grey())).max_width(ui.available_width()).show(ui).clicked() {
                ask(Ask::Command(Command::Switch { place: crate::model::Place::of_speaker(target), way: None }));
            }
        });
    }
    // Under the note or the line that says this PC blocked the connection:
    // what does that, and what to do.
    let note_says_blocked = scene.situation.note.as_ref().is_some_and(|n| {
        n.shows()
            && n.cause.speaker() == target
            && matches!(
                n.cause,
                Cause::NotRespondingAtStart { why: Away::BlockedHere, .. }
                    | Cause::DidntGetReady { why: PickWhy::BlockedHere, .. }
                    | Cause::WayFailed { why: PickWhy::BlockedHere, .. }
            )
    });
    if state == Some(&RowState::BlockedHere) || note_says_blocked {
        super::missing::blocked_here_by(ui, lang);
    } else if matches!(state, None | Some(RowState::NotFound | RowState::NotResponding)) {
        for line in &port.discovery_check().lines { super::missing::network_warning(ui, port, ask, line); }
    }
}

fn pc_check(ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
    use crate::model::situation::Doing;
    let lang = snap.lang;
    let scene = &snap.scene;
    let output = scene.outputs.iter().find(|o| Some(&o.id) == scene.situation.pc_output.as_ref());
    let Some(output) = output.filter(|_| scene.situation.doing != Doing::NothingToPlayOn) else {
        check_line(ui, Found::Bad, &w!(lang, NothingToPlayOn), Some(&w!(lang, SetCheckNothingToPlayOnLine)), |_| ());
        return;
    };
    let name = scene.output_label(output);
    if scene.situation.doing == Doing::OutputWontPlay {
        check_line(ui, Found::Bad, &w!(lang, SetCheckOutputWontPlay, output = &name), Some(&w!(lang, SetCheckOutputWontPlayLine)), |ui| {
            if standard(&w!(lang, OpenWindowsSound)).show(ui).clicked() { ask(Ask::Open(crate::model::Open::SoundSettings)); }
        });
        return;
    }
    let input_only = scene.situation.input_active && scene.situation.doing != Doing::Playing;
    if !input_only {
        check_line(ui, Found::Info, &w!(lang, SetCheckOnPc), None, |_| ());
    }
    if let Some(other) = scene.situation.standing.iter().find_map(|s| match s {
        Standing::SoundOnOutput(id) => scene.output(Some(id)),
        _ => None,
    }) {
        check_line(ui, Found::Warning, &w!(lang, SetCheckPcPlaying, output = &scene.output_label(other)), None, |ui| {
            if standard(&w!(lang, SetOpenMixer)).show(ui).clicked() { ask(Ask::Open(Open::VolumeMixer)); }
        });
        return;
    }
    if scene.situation.doing != Doing::Playing {
        let quiet = if input_only { w!(lang, SetCheckOutputQuiet, output = &name) } else { w!(lang, ReadyLine) };
        check_line(ui, Found::Info, &quiet, Some(&w!(lang, SetCheckStartSomethingNoChime)), |_| ());
        return;
    }
    check_line(ui, Found::Good, &w!(lang, SetCheckPlaying), None, |_| ());
    check_line(ui, Found::Good, &w!(lang, SetCheckPcPlaying, output = &name), None, |_| ());
    if let Some(level) = &scene.volume.pc {
        let owner = VolumeOwner::PcOutput(output.id.clone());
        if level.muted || level.value == 0 {
            let (title, button, command) = if level.muted {
                (w!(lang, SetCheckPcMuted), w!(lang, Unmute), Command::SetMuted { owner, muted: false })
            } else {
                (w!(lang, SetCheckPcZero), w!(lang, SetSetTo, level = 20u8), Command::SetVolume { owner, level: 20 })
            };
            check_line(ui, Found::Bad, &title, None, |ui| {
                if standard(&button).show(ui).clicked() { ask(Ask::Command(command)); }
            });
        } else {
            check_line(ui, Found::Good, &w!(lang, SetCheckVolume, speaker = &name), Some(&w!(lang, SetCheckVolumeLevel, level = level.value)), |_| ());
            sentence(ui, &w!(lang, SetCheckPcRoom, output = &name));
        }
    }
}

impl Drop for CantHearView {
    fn drop(&mut self) {
        self.hidden();
    }
}

impl ViewContent for CantHearView {
    fn hidden(&mut self) {
        if self.visible {
            self.port.driver_page_hidden();
            self.visible = false;
        }
    }

    fn bar(&self, _snap: &Snapshot) -> ViewBar {
        ViewBar { title: w!(self.port.lang(), CantHear), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let id = egui::Id::new((&snap.scene.situation.spot, &self.target));
        ui.push_id(id, |ui| self.check(ui, snap, ask));
    }
}

impl CantHearView {
    fn check(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        self.visible = true;
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 8.0;
        if let Some(crate::model::situation::FirstRunStep::Two { speaker, level: Some(level), limit }) = &snap.scene.situation.first_run {
            if self.target.as_ref() == Some(speaker) {
                let name = snap.scene.speaker_name(speaker);
                if let Some(pending) = &snap.welcome_operation {
                    sentence(ui, pending.title());
                    pending.show(ui, &mut self.welcome_default, ask);
                    return;
                }
                self.welcome_default.reset();
                if let Some(command) = super::first_run::question(ui, snap, speaker, &mut self.welcome_default) { ask(Ask::Command(command)); }
                let check = self.port.chime_check(speaker);
                match &check {
                    ChimeCheck::Waiting => {
                        ui.horizontal_top(|ui| {
                            ui.spinner();
                            sentence(ui, &w!(lang, FirstChimeWaiting, speaker = &name));
                        });
                    }
                    ChimeCheck::Requested => check_line(ui, Found::Good, &w!(lang, FirstChimeRequested, speaker = &name), None, |_| ()),
                    ChimeCheck::Reached => check_line(ui, Found::Good, &w!(lang, FirstChimeReached, speaker = &name), None, |_| ()),
                    ChimeCheck::Unknown => check_line(ui, Found::Info, &w!(lang, FirstChimeUnknown, speaker = &name), None, |_| ()),
                    ChimeCheck::NotFetched(public) | ChimeCheck::NotReached(public) => {
                        let airplay = matches!(check, ChimeCheck::NotReached(_));
                        if airplay {
                            check_line(ui, Found::Bad, &w!(lang, SetCheckNotReached, speaker = &name), Some(&w!(lang, SetCheckNotReachedLine)), |_| ());
                        } else {
                            check_line(ui, Found::Warning, &w!(lang, FirstChimeNotFetched, speaker = &name), None, |_| ());
                        }
                        if let Some((network, near)) = public {
                            let why = match (airplay, near) {
                                (true, true) => w!(lang, SetCheckPublicAirPlayNearLine, speaker = &name),
                                (true, false) => w!(lang, SetCheckPublicAirPlayLine, speaker = &name),
                                (false, true) => w!(lang, SetCheckPublicNearLine, speaker = &name),
                                (false, false) => w!(lang, SetCheckPublicLine, speaker = &name),
                            };
                            check_line(ui, Found::Warning, &w!(lang, SetFindPublic, network = network), Some(&why), |ui| {
                                if standard(&w!(lang, SetOpenNetworkSettings)).show(ui).clicked() {
                                    ask(Ask::Open(crate::model::Open::NetworkSettings));
                                }
                            });
                        } else {
                            check_line(ui, Found::Info, &w!(lang, SetCheckFirewall, speaker = &name), Some(&w!(lang, SetCheckFirewallLine, speaker = &name)), |ui| {
                                if standard(&w!(lang, SetOpenWindowsSecurity)).show(ui).clicked() {
                                    ask(Ask::Open(crate::model::Open::WindowsSecurity));
                                }
                            });
                        }
                    }
                }
                if matches!(check, ChimeCheck::Waiting | ChimeCheck::NotFetched(_)) {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                }
                let check_room = !matches!(check, ChimeCheck::NotFetched(_) | ChimeCheck::NotReached(_));
                if check_room {
                    // The advice below is to raise the volume, which a
                    // muted speaker doesn't answer: where the app knows it
                    // is muted, it says so and offers to unmute it.
                    let place = snap.scene.situation.place_speaker() == Some(speaker);
                    let muted = if place { snap.scene.volume.place.map(|v| v.muted) } else { self.port.chime_muted(speaker) };
                    if muted == Some(true) {
                        check_line(ui, Found::Bad, &w!(lang, SetCheckMuted, speaker = &name), None, |ui| {
                            if Button::standard(&w!(lang, Unmute)).show(ui).clicked() {
                                if place {
                                    ask(Ask::Command(Command::SetMuted { owner: volume_owner(speaker), muted: false }));
                                } else {
                                    self.port.act(Act::UnmuteTested(speaker.clone()));
                                }
                            }
                        });
                        // The line goes when the speaker has answered.
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                    }
                    super::first_run::chime_volume(ui, snap, &name, *level, *limit, ask);
                    let advice = if level < limit {
                        w!(lang, FirstDidntHearLouder, speaker = &name)
                    } else {
                        w!(lang, FirstChimeAtLimit, limit = *limit, speaker = &name)
                    };
                    sentence(ui, &advice);
                    sentence(ui, &w!(lang, FirstHeardElsewhere, speaker = &name));
                }
                if check_room && standard(&w!(lang, HeardIt)).show(ui).clicked() {
                    ask(Ask::Command(Command::FirstRunAction(FirstRunAction::Heard)));
                    ask(Ask::Back);
                }
                if standard(&w!(lang, PlayAgain)).show(ui).clicked() {
                    ask(Ask::Command(Command::FirstRunAction(FirstRunAction::ChimeAgain)));
                }
                if standard(&w!(lang, SetWriteReport)).show(ui).clicked() {
                    super::open_dialog(&self.port, Dialog::Report(ReportDialog::for_speaker(Some(speaker))), ask);
                }
                sentence(ui, &w!(lang, FirstUseAnywayLine, speaker = &name));
                buttons(ui, |ui| {
                    if standard(&w!(lang, UseAnyway, speaker = &name)).max_width(ui.max_rect().width()).show(ui).clicked() {
                        ask(Ask::Command(Command::FirstRunAction(FirstRunAction::UseWithoutChecking)));
                        ask(Ask::Back);
                    }
                    if standard(&w!(lang, ChooseAnotherSpeaker)).show(ui).clicked() {
                        ask(Ask::Command(Command::FirstRunAction(FirstRunAction::ChooseAnother)));
                        ask(Ask::Back);
                    }
                });
                if super::parts::use_this_pc(ui, snap, ask) {
                    ask(Ask::Command(Command::FirstRunAction(FirstRunAction::Close)));
                    ask(Ask::Back);
                }
                return;
            }
        }
        let scene = &snap.scene;
        if scene.situation.can_switch_to_pc() { super::parts::use_this_pc(ui, snap, ask); }
        if let Some(target) = self.target.as_ref().filter(|id| Some(*id) != scene.situation.place_speaker()) {
            check_other_speaker(ui, snap, target, self.port.as_ref(), ask);
            return;
        }
        let c = self.port.playback_check(scene);
        // The speaker the sound is on, for the actions that go to it.
        let id: Option<SpeakerId> = snap.scene.situation.place_speaker().cloned();
        // A test chime is offered where the place can play one.
        let chimes = id.as_ref().filter(|_| scene.situation.away.is_none()).filter(|id| snap.scene.situation.speaker(id).is_some_and(|s| s.can_chime));
        let Some(speaker) = c.speaker.clone() else {
            // Windows kept its own output when a speaker was picked: the
            // panel's note, with the ways out.
            let wanted = snap.scene.situation.standing.iter().find_map(|s| match s {
                Standing::WindowsDidntSwitch { speaker } => Some(speaker.clone()),
                _ => None,
            });
            let Some(wanted) = wanted else {
                pc_check(ui, snap, ask);
                sentence(ui, &w!(lang, SetCheckOnPcLineView));
                driver_again(ui, self.port.as_ref(), None);
                return;
            };
            let name = snap.scene.speaker_name(&wanted);
            if scene.situation.pc_output.is_some() { check_line(ui, Found::Info, &w!(lang, SetCheckOnPc), None, |_| ()); }
            check_line(ui, Found::Warning, &w!(lang, SetCheckWindowsDidntSwitch, speaker = &name), Some(&w!(lang, WindowsDidntSwitchLine)), |ui| {
                buttons(ui, |ui| {
                    if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &name)).max_width(ui.max_rect().width()).show(ui).clicked() {
                        ask(Ask::Command(Command::Switch { place: crate::model::state::Place::of_speaker(&wanted), way: None }));
                    }
                    if Button::standard(&w!(lang, OpenWindowsSound)).show(ui).clicked() {
                        ask(Ask::Open(crate::model::command::Open::SoundSettings));
                    }
                });
            });
            driver_again(ui, self.port.as_ref(), Some(w!(lang, SetDriverAgainLineRefused)));
            return;
        };
        let speaker = id.as_ref().and_then(|id| scene.speaker(id))
            .filter(|s| s.name == speaker).map_or(speaker, |s| scene.speaker_name(&s.id));
        if let (Some(away), Some(id)) = (scene.situation.away, &id) {
            use crate::model::situation::Away;
            let title = match away {
                Away::NotFound => w!(lang, SpeakerNotFound, speaker = &speaker),
                Away::NotResponding => w!(lang, DidntRespond, speaker = &speaker),
                Away::BlockedHere => w!(lang, BlockingHere, speaker = &speaker),
                Away::NoNetwork => w!(lang, NoNetworkConnection),
            };
            let next = if scene.situation.pc_output.is_none() { w!(lang, NothingToPlayOn) }
                else if scene.situation.only_some_apps { w!(lang, ChosenAppsWhenStarting, speaker = &speaker) }
                else { w!(lang, MoveWhenSoundStarts, speaker = &speaker) };
            check_line(ui, Found::Bad, &title, Some(&next), |ui| {
                if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &speaker)).max_width(ui.available_width()).show(ui).clicked() {
                    ask(Ask::Command(Command::TryAgain(id.clone())));
                }
            });
            if away == Away::BlockedHere {
                super::missing::blocked_here_by(ui, lang);
            }
        }
        if let Some(app) = snap.scene.situation.standing.iter().find_map(|s| match s {
            Standing::PausedPlayer { app, .. } => Some(app), _ => None,
        }) {
            check_line(ui, Found::Bad, &w!(lang, SetCheckPausedApp, speaker = &speaker, app = app),
                Some(&w!(lang, SetCheckPausedAppLine, app = app)), |_| ());
            return;
        }
        sentence(ui, &w!(lang, SetCheckLead));
        let mut all_good = scene.situation.away.is_none();
        let send = |ask: &mut dyn FnMut(Ask), c: Command| ask(Ask::Command(c));
        // 1. Something plays.
        if let Some(r) = &c.playing {
            match r {
                Ok(app) => {
                    let detail = app.as_ref().map(|a| w!(lang, SetCheckAppPlays, app = a));
                    check_line(ui, Found::Good, &w!(lang, SetCheckPlaying), detail.as_deref(), |_| ());
                }
                Err(_) => {
                    all_good = false;
                    let quiet = if snap.scene.situation.only_some_apps { w!(lang, NothingPlaying) } else { w!(lang, ReadyLine) };
                    let detail = match (snap.scene.situation.only_some_apps, chimes.is_some()) {
                        (true, true) => w!(lang, SetCheckStartSomethingApps, speaker = &speaker),
                        (true, false) => w!(lang, SetCheckStartAppNoChime),
                        (false, true) => w!(lang, SetCheckStartSomething, speaker = &speaker),
                        (false, false) => w!(lang, SetCheckStartSomethingNoChime),
                    };
                    check_line(ui, Found::Info, &quiet, Some(&detail), |ui| {
                        if snap.scene.situation.only_some_apps {
                            if snap.scene.situation.standing.iter().any(|s| matches!(s, Standing::OnlySomeApps { .. })) {
                                if let Some(line) = super::settings_list::open_apps_line(snap) { sentence(ui, &line); }
                            }
                            sentence(ui, &w!(lang, SetSomeAppsHelp));
                            if standard(&w!(lang, ChooseApps)).show(ui).clicked() {
                                ask(Ask::Open(crate::model::Open::VolumeMixer));
                            }
                        }
                        if let Some(id) = chimes {
                            if Button::standard(&w!(lang, PlayTestChime)).show(ui).clicked() {
                                send(ask, Command::PlayTestSound(id.clone()));
                            }
                        }
                    });
                }
            }
        }
        // 2. Windows sends it here.
        if let Some(r) = &c.windows {
            match r {
                Ok(WindowsSends::AppsElsewhere(apps)) | Err(WindowsSends::AppsElsewhere(apps)) => {
                    all_good = false;
                    for (app, output) in apps {
                        let mark = if r.is_ok() { Found::Warning } else { Found::Bad };
                        let title = w!(lang, SetCheckAppElsewhere, app = app, output = output);
                        check_line(ui, mark, &title, Some(&w!(lang, SetCheckRestartApp, app = app)), |ui| {
                            if Button::standard(&w!(lang, SetCheckSetOutput, app = app)).max_width(ui.max_rect().width()).show(ui).clicked() {
                                ask(Ask::Open(crate::model::command::Open::VolumeMixer));
                            }
                        });
                    }
                }
                Ok(_) => check_line(ui, Found::Good, &w!(lang, SetCheckWindows), None, |_| ()),
                Err(WindowsSends::InputLost) => {
                    all_good = false;
                    check_line(ui, Found::Bad, &w!(lang, SetCheckInputLost), Some(&w!(lang, SetCheckInputLostLine, speaker = &speaker)), |_| ());
                }
                Err(WindowsSends::ToUs) => {}
            }
        }
        // 3. Connected.
        if let Some(r) = &c.connected {
            match r {
                Ok(()) => check_line(ui, Found::Good, &w!(lang, SetCheckConnected, speaker = &speaker), None, |_| ()),
                Err(()) => {
                    all_good = false;
                    // While the app connects or tries again by itself, the
                    // step says so, with the panel's line about a try that
                    // follows trouble, and offers nothing: the app is at it
                    // already.
                    let state = &snap.panel.place.state;
                    match state.sign {
                        Sign::Spinner => check_line(ui, Found::Info, &w!(lang, SetCheckConnecting, speaker = &speaker), None, |_| ()),
                        Sign::SpinnerWarn => check_line(ui, Found::Warning, &w!(lang, SetCheckConnecting, speaker = &speaker), Some(&state.text), |_| ()),
                        // Music Assistant's server connects to the app:
                        // a Connect button would do nothing, and its page
                        // says how it connects.
                        _ if c.server_away => check_line(ui, Found::Bad, &w!(lang, SetCheckMaNotConnected), Some(&w!(lang, MaNotConnectedLine)), |ui| {
                            if Button::standard(&w!(lang, HowToConnect)).show(ui).clicked() {
                                ask(Ask::Open(crate::model::command::Open::MusicAssistantSettings));
                            }
                        }),
                        // The button names the speaker it connects to, as
                        // the panel's buttons do.
                        _ => check_line(ui, Found::Bad, &w!(lang, SetCheckNotConnected), None, |ui| {
                            if Button::standard(&w!(lang, PlayOnSpeaker, speaker = &speaker)).max_width(ui.max_rect().width()).show(ui).clicked() {
                                self.port.act(Act::Reconnect);
                            }
                        }),
                    }
                }
            }
        }
        // 4. Taking the sound.
        if let Some(r) = &c.taking {
            let reconnect = |ui: &mut Ui, ask: &mut dyn FnMut(Ask)| {
                if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &speaker)).max_width(ui.max_rect().width()).show(ui).clicked() {
                    match &id {
                        Some(id) => ask(Ask::Command(Command::Reconnect(id.clone()))),
                        None => self.port.act(Act::Reconnect),
                    }
                }
            };
            // The devices privacy turned away during this connection, each
            // in its own line: one still refused with the way to allow it
            // for the speaker, one allowed since with what to do if it
            // stays silent and the way to take that back, in the same
            // place. `retry`: offer to try the speaker again there, where
            // the step has no such button of its own.
            let turned_away = |ui: &mut Ui, ask: &mut dyn FnMut(Ask), retry: bool| {
                let Some(id) = &id else { return };
                let owner = c.group_leader.as_deref().unwrap_or(&speaker);
                for (i, t) in c.turned_away.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(6.0);
                    }
                    let device = devices::device(t.device.as_deref(), &t.address, id.as_str(), t.allowed, &self.port.privacy(), snap);
                    let target = || id.as_str().to_owned();
                    if !t.allowed {
                        if devices::refused(ui, lang, &device, t.at, owner, standard) {
                            self.port.act(Act::Allow { address: t.address.clone(), speaker: target(), until_close: devices::until_close(&device, id.as_str()) });
                        }
                    } else {
                        let detail = w!(lang, SetAllowedLine, speaker = &speaker);
                        let again = w!(lang, TrySpeakerAgain, speaker = &speaker);
                        match devices::allowed(ui, lang, device, owner, Some(&detail), standard, retry.then_some(again.as_str())) {
                            AllowedClick::First => ask(Ask::Command(Command::Reconnect(id.clone()))),
                            AllowedClick::StopAllowing => self.port.act(Act::StopAllowing { address: t.address.clone(), speaker: target() }),
                            AllowedClick::Nothing => {}
                        }
                    }
                }
            };
            match r {
                Taking::CantTell => {
                    let row = id.as_ref().and_then(|id| scene.speaker(id));
                    let unconfirmed = c.on_short && row.is_some_and(|s| s.realtime.heard != Some(crate::airplay::record::Heard::Plays));
                    let again = |ui: &mut Ui, ask: &mut dyn FnMut(Ask)| {
                        if let Some(row) = row.filter(|s| unconfirmed && s.offers(crate::model::situation::WayChoice::AirPlaySteady)) {
                            if Button::standard(&w!(lang, SetTrySteady, speaker = &speaker)).max_width(ui.max_rect().width()).show(ui).clicked() {
                                send(ask, Command::ChooseWay { speaker: row.id.clone(), way: crate::model::situation::WayChoice::AirPlaySteady });
                            }
                        } else { reconnect(ui, ask); }
                    };
                    if c.not_reached {
                        // An AirPlay speaker keeps time with this PC and
                        // connects back to it for that. One that hasn't
                        // is where the sound most likely stops: the step
                        // says so, then what may be why with the way to
                        // it, and only then offers to try again.
                        all_good = false;
                        check_line(ui, Found::Warning, &w!(lang, SetCheckNotReached, speaker = &speaker), Some(&w!(lang, SetCheckNotReachedLine)), |ui| {
                            ui.add_space(6.0);
                            match &c.public_network {
                                Some(network) => {
                                    let why = if c.public_network_near { w!(lang, SetCheckPublicAirPlayNearLine, speaker = &speaker) } else { w!(lang, SetCheckPublicAirPlayLine, speaker = &speaker) };
                                    check_line(ui, Found::Warning, &w!(lang, SetFindPublic, network = network), Some(&why), |ui| {
                                        if Button::standard(&w!(lang, SetOpenNetworkSettings)).show(ui).clicked() {
                                            ask(Ask::Open(crate::model::command::Open::NetworkSettings));
                                        }
                                    });
                                }
                                None => {
                                    check_line(ui, Found::Info, &w!(lang, SetCheckFirewall, speaker = &speaker), Some(&w!(lang, SetCheckFirewallLine, speaker = &speaker)), |ui| {
                                        if Button::standard(&w!(lang, SetOpenWindowsSecurity)).show(ui).clicked() {
                                            ask(Ask::Open(crate::model::command::Open::WindowsSecurity));
                                        }
                                    });
                                }
                            }
                            ui.add_space(8.0);
                            again(ui, ask);
                        });
                    } else if unconfirmed {
                        if row.is_some_and(|s| s.offers(crate::model::situation::WayChoice::AirPlaySteady)) {
                            all_good = false;
                        }
                        check_line(ui, Found::Unknown, &w!(lang, SetCheckCantTell, speaker = &speaker), Some(&w!(lang, SetRealtimeSilent)), |ui| again(ui, ask));
                    } else {
                        check_line(ui, Found::Unknown, &w!(lang, SetCheckCantTell, speaker = &speaker), row.filter(|s| s.way != crate::model::situation::WayChoice::Native).map(|_| w!(lang, SetCheckCantTellLine)).as_deref(), |ui| again(ui, ask));
                    }
                }
                Taking::OtherReader(device) => {
                    all_good = false;
                    check_line(ui, Found::Unknown, &w!(lang, SetCheckOtherReader, device = device, speaker = &speaker), None, |ui| {
                        turned_away(ui, ask, false);
                        reconnect(ui, ask);
                    });
                }
                Taking::Yes | Taking::Renderer(_) => {
                    let receiver = match r {
                        Taking::Renderer(name) => name,
                        _ => &speaker,
                    };
                    // A device still refused may be part of the speaker
                    // (its sub, a room grouped with it) that stays silent:
                    // said under the step, which holds, so the check goes
                    // on, but nothing is all right yet.
                    if c.turned_away.iter().any(|t| !t.allowed) {
                        all_good = false;
                    }
                    check_line(ui, Found::Good, &w!(lang, SetCheckTaking, speaker = receiver), None, |ui| {
                        if !c.turned_away.is_empty() {
                            ui.add_space(6.0);
                            turned_away(ui, ask, true);
                        }
                    });
                }
                Taking::NotAsking { .. } if id.as_ref().is_some_and(SpeakerId::is_music_assistant) => {
                    // Music Assistant's server is connected and hasn't
                    // started this PC's sound: the panel's note, and its
                    // way out.
                    all_good = false;
                    check_line(ui, Found::Bad, &w!(lang, SetCheckMaNotStarted), Some(&w!(lang, MaStartPcSound)), |ui| {
                        if Button::standard(&w!(lang, HowToStart)).show(ui).clicked() {
                            ask(Ask::Open(crate::model::command::Open::MusicAssistantHowTo));
                        }
                    });
                }
                Taking::NotAsking { two_ways } => {
                    all_good = false;
                    // The same speaker by AirPlay: the choice the panel's
                    // own ways make.
                    let airplay = id.as_ref().and_then(|id| snap.scene.speaker(id)).and_then(|s| Some((s, s.airplay_way()?)));
                    check_line(ui, Found::Bad, &w!(lang, SetCheckNotAsking, speaker = &speaker), None, |ui| {
                        // What the app knows that may be why, under the
                        // step it belongs to, each with its way out; then
                        // the step's own ways out, which those lines'
                        // "try again" point to.
                        let why = !c.turned_away.is_empty() || c.public_network.is_some();
                        if why {
                            ui.add_space(6.0);
                        }
                        // Devices that asked for the sound and were turned
                        // away: one may be what plays the speaker's sound.
                        turned_away(ui, ask, false);
                        if let Some(network) = &c.public_network {
                            // No device reached the app for the sound, on
                            // a network Windows treats as public: what the
                            // search check says of it, and why it matters
                            // for this step.
                            let line = if c.public_network_near { w!(lang, SetCheckPublicNearLine, speaker = &speaker) } else { w!(lang, SetCheckPublicLine, speaker = &speaker) };
                            check_line(ui, Found::Warning, &w!(lang, SetFindPublic, network = network), Some(&line), |ui| {
                                if Button::standard(&w!(lang, SetOpenNetworkSettings)).show(ui).clicked() {
                                    ask(Ask::Open(crate::model::command::Open::NetworkSettings));
                                }
                            });
                        }
                        if why {
                            ui.add_space(8.0);
                        }
                        buttons(ui, |ui| {
                            reconnect(ui, ask);
                            if let Some((s, way)) = airplay.filter(|_| *two_ways) {
                                let label = w!(lang, SwitchByWay, speaker = &speaker, way = &s.way_name(lang, way));
                                if Button::standard(&label).max_width(ui.max_rect().width()).show(ui).clicked() {
                                    send(ask, Command::ChooseWay { speaker: s.id.clone(), way });
                                }
                            }
                        });
                    });
                }
                Taking::Paused => {
                    // The panel's note, and its way out.
                    all_good = false;
                    check_line(ui, Found::Bad, &w!(lang, SetCheckPaused, speaker = &speaker), Some(&w!(lang, PausedBySpeaker)), |ui| {
                        buttons(ui, |ui| {
                            if let Some(id) = &id {
                                if Button::standard(&w!(lang, PlayOnSpeaker, speaker = &speaker)).max_width(ui.max_rect().width()).show(ui).clicked() {
                                    send(ask, Command::PlayOnSpeaker(id.clone()));
                                }
                            }
                        });

                    });
                }
            }
        }
        // 5. Its volume.
        if let Some(r) = &c.volume {
            match r {
                Ok(Volume::Level(n)) => {
                    check_line(ui, Found::Good, &w!(lang, SetCheckVolume, speaker = &speaker), Some(&w!(lang, SetCheckVolumeLevel, level = *n)), |_| ())
                }
                Ok(_) => check_line(ui, Found::Good, &w!(lang, SetCheckVolume, speaker = &speaker), None, |_| ()),
                Err(Volume::Muted) => {
                    all_good = false;
                    check_line(ui, Found::Bad, &w!(lang, SetCheckMuted, speaker = &speaker), None, |ui| {
                        if Button::standard(&w!(lang, Unmute)).show(ui).clicked() {
                            match &id {
                                Some(id) => send(ask, Command::SetMuted { owner: volume_owner(id), muted: false }),
                                None => self.port.act(Act::Unmute),
                            }
                        }
                    });
                }
                Err(_) => {
                    all_good = false;
                    if let Some(id) = &id {
                        let level = scene.volume.place.and_then(|v| v.limit).unwrap_or(100).min(20);
                        let (title, label, action) = if level == 0 {
                            (w!(lang, SetLimitIsZero, speaker = &speaker), w!(lang, SetChangeLimit), Ask::Open(Open::SpeakerVolumeLimit(id.clone())))
                        } else {
                            (w!(lang, SetCheckZero, speaker = &speaker), w!(lang, SetSetTo, level = level),
                                Ask::Command(Command::SetVolume { owner: volume_owner(id), level }))
                        };
                        check_line(ui, Found::Bad, &title, None, |ui| {
                            if standard(&label).show(ui).clicked() { ask(action); }
                        });
                    }
                }
            }
        }
        if let Some(row) = id.as_ref().and_then(|id| scene.speaker(id)).filter(|s| s.way != crate::model::situation::WayChoice::Native
            && scene.connection != 0 && c.connected == Some(Ok(()))) {
            if Button::standard(&w!(lang, HeardIt)).show(ui).clicked() {
                send(ask, Command::HeardAirPlay { speaker: row.id.clone(), connection: scene.connection });
            }
        }
        if all_good && c.volume.is_some() {
            gap(ui);
            let mut text = if c.untested { w!(lang, SetCheckUntested, speaker = &speaker) }
                else { w!(lang, SetCheckCantHearRoom, speaker = &speaker) };
            if c.apple_tv {
                text = format!("{text} {}", w!(lang, SetCheckAppleTv));
            }
            let _ = Para::new(&text).lead(&w!(lang, SetCheckAllGood)).size(size::SECONDARY).tone(Tone::Primary).show(ui);
            buttons(ui, |ui| {
                let report = |ui: &mut Ui, ask: &mut dyn FnMut(Ask)| {
                    if Button::standard(&w!(lang, SetWriteReport)).show(ui).clicked() {
                        super::open_dialog(&self.port, Dialog::Report(ReportDialog::for_speaker(id.as_ref())), ask);
                    }
                };
                if c.untested { report(ui, ask); }
                if let Some(id) = chimes {
                    if Button::standard(&w!(lang, PlayTestChime)).show(ui).clicked() {
                        send(ask, Command::PlayTestSound(id.clone()));
                    }
                }
                if !c.untested { report(ui, ask); }
            });
        }
        gap(ui);
        // That the list stops at a broken step is said only when it did:
        // not at a step the app is still working on, nor after a remark.
        let connecting = matches!(snap.panel.place.state.sign, Sign::Spinner | Sign::SpinnerWarn);
        let broken = matches!(c.windows, Some(Err(WindowsSends::AppsElsewhere(_) | WindowsSends::InputLost)))
            || (matches!(c.connected, Some(Err(()))) && !connecting)
            || matches!(c.taking, Some(Taking::NotAsking { .. } | Taking::Paused))
            || matches!(c.volume, Some(Err(_)));
        let update = if matches!(c.playing, Some(Err(_))) {
            w!(lang, SetCheckWaitsForSound)
        } else if broken {
            format!("{} {}", w!(lang, SetCheckLive), w!(lang, SetCheckStops))
        } else {
            w!(lang, SetCheckLive)
        };
        sentence(ui, &update);
        let may_help = matches!(c.windows, Some(Err(WindowsSends::InputLost))) || (all_good && c.volume.is_some());
        driver_again(ui, self.port.as_ref(), may_help.then(|| w!(lang, SetDriverAgainLine)));
    }
}

/// Installing the app's sound driver again, at the end of the check: the
/// last thing to try when the sound still doesn't reach the speaker, also
/// where Windows says the driver is there and works. Before the click the
/// line explains approval and where the sound may play during the install.
/// A run that has started stays visible even if the diagnosis changes.
fn driver_again(ui: &mut Ui, port: &dyn SettingsPort, reason: Option<String>) {
    use crate::platform::{Reinstall, ReinstallFailure};
    let lang = port.lang();
    let state = port.driver_again();
    let offer = |ui: &mut Ui| {
        if Button::standard(&w!(lang, SetDriverAgain)).show(ui).clicked() {
            port.act(Act::ReinstallDriver);
        }
    };
    match state {
        DriverAgain::Off => {}
        DriverAgain::Ready => {
            let Some(reason) = reason else { return };
            gap(ui);
            sentence(ui, &reason);
            offer(ui);
        }
        DriverAgain::Asking | DriverAgain::Running => {
            gap(ui);
            let text = if state == DriverAgain::Asking { w!(lang, SetDriverAgainAsking) } else { w!(lang, SetDriverAgainRunning) };
            check_line(ui, Found::Info, &text, None, |_| ());
            // The page follows the helper, which nothing else redraws it for.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }
        DriverAgain::Ended(end) => {
            gap(ui);
            let restart = w!(lang, RestartForOutput);
            // Both are put right by running Setup, which the download page has.
            let needs_setup = matches!(end, Reinstall::Failed(ReinstallFailure::FilesChanged | ReinstallFailure::NoRecord));
            let (found, title, detail) = match end {
                Reinstall::Done { restart: false } => (Found::Good, w!(lang, SetDriverAgainDone), None),
                Reinstall::Done { restart: true } => (Found::Warning, w!(lang, SetDriverAgainRestart), None),
                Reinstall::NotApproved => (Found::Warning, w!(lang, SetDriverAgainNotApproved), None),
                Reinstall::Failed(why) => (Found::Bad, w!(lang, SetDriverAgainFailed), Some(match why {
                    ReinstallFailure::FilesChanged => w!(lang, SetupFilesChanged),
                    ReinstallFailure::NoRecord => w!(lang, SetupNoRecord),
                    ReinstallFailure::Files => w!(lang, SetDriverAgainFiles),
                    ReinstallFailure::NotAccepted => w!(lang, SetDriverAgainNotAccepted),
                    ReinstallFailure::TestSigning => w!(lang, SetDriverAgainTestSigning),
                    ReinstallFailure::Device => format!("{} {restart}", w!(lang, SetDriverAgainDevice)),
                    ReinstallFailure::NotStarted => format!("{} {restart}", w!(lang, SetDriverAgainNotStarted)),
                    ReinstallFailure::NoOutput => format!("{} {restart}", w!(lang, SetDriverAgainNoOutput)),
                    ReinstallFailure::OutputOff => w!(lang, SetDriverAgainOutputOff),
                    ReinstallFailure::Busy => w!(lang, SetDriverAgainBusy),
                    ReinstallFailure::Other(log) => {
                        let retry = w!(lang, SetDriverAgainTryAgain);
                        match log {
                            Some(path) => format!("{} {retry}", w!(lang, SetDriverAgainLog, path = path.to_string_lossy().as_ref())),
                            None => retry,
                        }
                    }
                })),
            };
            check_line(ui, found, &title, detail.as_deref(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if needs_setup && Button::standard(&w!(lang, SetOpenDownloadPage)).show(ui).clicked() {
                        port.act(Act::WhatsNew);
                    }
                    if reason.is_some() { offer(ui); }
                });
            });
        }
    }
}
