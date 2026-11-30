//! *Can't hear it?*: the chain from the apps to the speaker's volume,
//! checked live, stopping at the first broken link with its one action.

use std::sync::Arc;

use egui::Ui;

use crate::model::command::{Command, Open, VolumeOwner};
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
}

impl CantHearView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        Self::for_speaker(port, None)
    }

    pub fn for_speaker(port: Arc<dyn SettingsPort>, target: Option<SpeakerId>) -> Self {
        CantHearView { port, target, visible: false }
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
    let checking = if scene.situation.only_some_apps {
        w!(lang, SetCheckAppsNotOnSpeaker, place = &place, speaker = &name)
    } else {
        w!(lang, SetCheckNotOnSpeaker, place = &place, speaker = &name)
    };
    check_line(ui, Found::Info, &checking, None, |_| ());
    let state = snap.panel.list.rows.iter().find(|r| r.place.speaker().as_ref() == Some(target)).map(|r| &r.state);
    use crate::model::situation::RowState;
    if let Some(n) = scene.situation.note.as_ref().filter(|n| n.shows() && n.cause.speaker() == target) {
        let note = crate::model::notes::note(scene, n);
        check_line(ui, if n.failure() { Found::Bad } else { Found::Good }, &note.title, Some(&note.sentence), |ui| {
            if let Some(a) = note.button {
                if Button::standard(&a.label).max_width(ui.available_width()).show(ui).clicked() { ask(Ask::Command(a.command)); }
            }
        });
    } else if state.is_none() || state == Some(&RowState::NotFound) {
        check_line(ui, Found::Bad, &w!(lang, SpeakerNotFound, speaker = &name), None, |ui| {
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
    } else {
        check_line(ui, Found::Info, &w!(lang, SetCheckSwitchToFollow, speaker = &name), None, |ui| {
            if Button::standard(&w!(lang, SwitchToSpeaker, speaker = &name)).enabled(state.is_some_and(|s| !s.grey())).max_width(ui.available_width()).show(ui).clicked() {
                ask(Ask::Command(Command::Switch { place: crate::model::Place::of_speaker(target), way: None }));
            }
        });
    }
    if matches!(state, None | Some(RowState::NotFound | RowState::NotResponding)) {
        for line in &port.discovery_check().lines { super::missing::network_warning(ui, port, ask, line); }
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
        self.visible = true;
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 8.0;
        if let Some(crate::model::situation::FirstRunStep::Two { speaker, level: Some(level), limit }) = &snap.scene.situation.first_run {
            if self.target.as_ref() == Some(speaker) {
                // The test session reached this speaker. The live playback chain
                // belongs to the current place and cannot diagnose this chime.
                let name = snap.scene.speaker_name(speaker);
                check_line(ui, Found::Good, &w!(lang, FirstChimeSent, speaker = &name), None, |_| ());
                super::first_run::chime_volume(ui, snap, &name, *level, *limit, ask);
                sentence(ui, &w!(lang, SetCheckCantHearRoom, speaker = &name));
                if Button::standard(&w!(lang, PlayTestChime)).show(ui).clicked() {
                    ask(Ask::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::ChimeAgain)));
                }
                return;
            }
        }
        let scene = &snap.scene;
        if let Some(target) = self.target.as_ref().filter(|id| Some(*id) != scene.situation.place_speaker()) {
            check_other_speaker(ui, snap, target, self.port.as_ref(), ask);
            return;
        }
        let c = self.port.playback_check();
        // The speaker the sound is on, for the actions that go to it.
        let id: Option<SpeakerId> = snap.scene.situation.place_speaker().cloned();
        // A test chime is offered where the place can play one.
        let chimes = id.as_ref().filter(|_| scene.situation.away.is_none()).filter(|id| snap.scene.situation.speaker(id).is_some_and(|s| s.can_chime));
        let Some(speaker) = c.speaker.clone() else {
            use crate::model::situation::Doing;
            if matches!(scene.situation.doing, Doing::OutputWontPlay | Doing::NothingToPlayOn) {
                if let Some(output) = snap.panel.place.output.as_ref().filter(|_| scene.situation.doing == Doing::OutputWontPlay) {
                    check_line(ui, Found::Bad, &w!(lang, SetCheckOutputWontPlay, output = output), Some(&w!(lang, SetCheckOutputWontPlayLine)), |ui| {
                        if Button::standard(&w!(lang, OpenWindowsSound)).show(ui).clicked() { ask(Ask::Open(Open::SoundSettings)); }
                    });
                } else {
                    check_line(ui, Found::Bad, &w!(lang, NothingToPlayOn), Some(&w!(lang, SetCheckNothingToPlayOnLine)), |_| ());
                }
                return;
            }
            // Windows kept its own output when a speaker was picked: the
            // panel's note, with the ways out.
            let wanted = snap.scene.situation.standing.iter().find_map(|s| match s {
                Standing::WindowsDidntSwitch { speaker } => Some(speaker.clone()),
                _ => None,
            });
            let Some(wanted) = wanted else {
                check_line(ui, Found::Info, &w!(lang, SetCheckOnPc), Some(&w!(lang, SetCheckOnPcLineView)), |_| ());
                driver_again(ui, self.port.as_ref(), true);
                return;
            };
            let name = snap.scene.speaker_name(&wanted);
            check_line(ui, Found::Info, &w!(lang, SetCheckOnPc), None, |_| ());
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
            driver_again(ui, self.port.as_ref(), false);
            return;
        };
        let speaker = id.as_ref().and_then(|id| scene.speaker(id))
            .filter(|s| s.name == speaker).map_or(speaker, |s| scene.speaker_name(&s.id));
        if let (Some(away), Some(id)) = (scene.situation.away, &id) {
            use crate::model::situation::Away;
            let title = match away {
                Away::NotFound => w!(lang, SpeakerNotFound, speaker = &speaker),
                Away::NotResponding => w!(lang, DidntRespond, speaker = &speaker),
                Away::NoNetwork => w!(lang, NoNetworkConnection),
            };
            let next = if scene.situation.only_some_apps { w!(lang, ChosenAppsWhenStarting, speaker = &speaker) }
                else { w!(lang, MoveWhenSoundStarts, speaker = &speaker) };
            check_line(ui, Found::Bad, &title, Some(&next), |ui| {
                if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &speaker)).max_width(ui.available_width()).show(ui).clicked() {
                    ask(Ask::Command(Command::TryAgain(id.clone())));
                }
            });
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
                    let detail = snap.scene.situation.standing.iter().any(|s| matches!(s, Standing::OnlySomeApps { .. }))
                        .then(|| super::settings_list::open_apps_line(snap)).flatten();
                    check_line(ui, Found::Bad, &quiet, detail.as_deref(), |ui| {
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
                // An app on another output. While the rest goes to the
                // speaker it is a remark, and the check goes on.
                Ok(WindowsSends::AppElsewhere { app, output }) | Err(WindowsSends::AppElsewhere { app, output }) => {
                    all_good = false;
                    // The remark says where the rest goes, so the speaker
                    // isn't taken for silent.
                    let (found, title) = if r.is_ok() {
                        (Found::Warning, w!(lang, SetCheckAppElsewhereRest, app = app, output = output, speaker = &speaker))
                    } else {
                        (Found::Bad, w!(lang, SetCheckAppElsewhere, app = app, output = output, speaker = &speaker))
                    };
                    check_line(ui, found, &title, Some(&w!(lang, SetCheckRestartApp, app = app)), |ui| {
                        // Windows' page of apps and their outputs: an app
                        // that was given an output of its own is set back
                        // there.
                        if Button::standard(&w!(lang, SetCheckSetOutput, app = app)).max_width(ui.max_rect().width()).show(ui).clicked() {
                            ask(Ask::Open(crate::model::command::Open::VolumeMixer));
                        }
                    });
                }
                Ok(_) => check_line(ui, Found::Good, &w!(lang, SetCheckWindows), None, |_| ()),
                Err(WindowsSends::InputLost) => {
                    all_good = false;
                    // The way to hear the sound meanwhile: what plays on
                    // this PC's own output doesn't pass through the app.
                    check_line(ui, Found::Bad, &w!(lang, SetCheckInputLost), Some(&w!(lang, SetCheckInputLostLine, speaker = &speaker)), |ui| {
                        if Button::standard(&w!(lang, SwitchToPc)).show(ui).clicked() {
                            send(ask, Command::Switch { place: crate::model::state::Place::ThisPc, way: None });
                        }
                    });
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
                        _ => check_line(ui, Found::Bad, &w!(lang, SetCheckNotConnected), None, |ui| {
                            if Button::standard(&w!(lang, SetConnect)).show(ui).clicked() {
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
                        if devices::refused(ui, lang, device, t.at, owner, standard) {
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
                Ok(Taking::CantTell) | Err(Taking::CantTell) => {
                    let again = |ui: &mut Ui, ask: &mut dyn FnMut(Ask)| {
                        buttons(ui, |ui| {
                            reconnect(ui, ask);
                            if c.on_short && Button::standard(&w!(lang, SetTrySteady)).show(ui).clicked() {
                                if let Some(id) = &id {
                                    send(ask, Command::UseDelayChoice { speaker: id.clone(), choice: crate::model::facts::DelayChoice::Steady });
                                }
                            }
                        });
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
                    } else {
                        check_line(ui, Found::Unknown, &w!(lang, SetCheckCantTell, speaker = &speaker), Some(&w!(lang, SetCheckCantTellLine)), |ui| again(ui, ask));
                    }
                }
                Ok(_) => {
                    // A device still refused may be part of the speaker
                    // (its sub, a room grouped with it) that stays silent:
                    // said under the step, which holds, so the check goes
                    // on, but nothing is all right yet.
                    if c.turned_away.iter().any(|t| !t.allowed) {
                        all_good = false;
                    }
                    check_line(ui, Found::Good, &w!(lang, SetCheckTaking, speaker = &speaker), None, |ui| {
                        if !c.turned_away.is_empty() {
                            ui.add_space(6.0);
                            turned_away(ui, ask, true);
                        }
                    });
                }
                Err(Taking::NotAsking { .. }) if id.as_ref().is_some_and(SpeakerId::is_music_assistant) => {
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
                Err(Taking::NotAsking { two_ways }) => {
                    all_good = false;
                    // The same speaker by AirPlay: the choice the panel's
                    // own ways make.
                    let airplay = id.as_ref().and_then(|id| Some((id, snap.scene.speaker(id)?.airplay_way()?)));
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
                            if *two_ways && Button::standard(&w!(lang, SwitchByWay, speaker = &speaker, way = &w!(lang, KindAirPlay)))
                                .max_width(ui.max_rect().width()).show(ui).clicked() {
                                match airplay {
                                    Some((id, way)) => send(ask, Command::ChooseWay { speaker: id.clone(), way }),
                                    None => self.port.act(Act::TryAirPlay),
                                }
                            }
                        });
                    });
                }
                Err(Taking::Paused) => {
                    // The panel's note, and its way out.
                    all_good = false;
                    check_line(ui, Found::Bad, &w!(lang, SetCheckPaused, speaker = &speaker), Some(&w!(lang, PausedBySpeaker)), |ui| {
                        buttons(ui, |ui| {
                            if let Some(id) = &id {
                                if Button::standard(&w!(lang, PlayOnSpeaker, speaker = &speaker)).max_width(ui.max_rect().width()).show(ui).clicked() {
                                    send(ask, Command::PlayOnSpeaker(id.clone()));
                                }
                            }
                            if Button::standard(&w!(lang, SwitchToPc)).show(ui).clicked() {
                                send(ask, Command::Switch { place: crate::model::state::Place::ThisPc, way: None });
                            }
                        });

                    });
                }
                Err(Taking::Yes) => {}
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
                    check_line(ui, Found::Bad, &w!(lang, SetCheckZero, speaker = &speaker), None, |ui| {
                        if Button::standard(&w!(lang, SetSetTo, level = 20u8)).show(ui).clicked() {
                            match &id {
                                Some(id) => send(ask, Command::SetVolume { owner: volume_owner(id), level: 20 }),
                                None => self.port.act(Act::SetVolume(20)),
                            }
                        }
                    });
                }
            }
        }
        if all_good && c.volume.is_some() {
            gap(ui);
            let mut text = w!(lang, SetCheckCantHearRoom, speaker = &speaker);
            if c.untested {
                text = format!("{text} {}", w!(lang, SetCheckUntested));
            }
            if c.apple_tv {
                text = format!("{text} {}", w!(lang, SetCheckAppleTv));
            }
            let _ = Para::new(&text).lead(&w!(lang, SetCheckAllGood)).size(size::SECONDARY).tone(Tone::Primary).show(ui);
            buttons(ui, |ui| {
                if let Some(id) = chimes {
                    if Button::standard(&w!(lang, PlayTestChime)).show(ui).clicked() {
                        send(ask, Command::PlayTestSound(id.clone()));
                    }
                }
                if Button::standard(&w!(lang, SetWriteReport)).show(ui).clicked() {
                    super::open_dialog(&self.port, Dialog::Report(ReportDialog::default()), ask);
                }
            });
        }
        gap(ui);
        // That the list stops at a broken step is said only when it did:
        // not at a step the app is still working on, nor after a remark.
        let connecting = matches!(snap.panel.place.state.sign, Sign::Spinner | Sign::SpinnerWarn);
        let broken = matches!(c.playing, Some(Err(_)))
            || matches!(c.windows, Some(Err(WindowsSends::AppElsewhere { .. } | WindowsSends::InputLost)))
            || (matches!(c.connected, Some(Err(()))) && !connecting)
            || matches!(c.taking, Some(Err(Taking::NotAsking { .. } | Taking::Paused)))
            || matches!(c.volume, Some(Err(_)));
        let live = w!(lang, SetCheckLive);
        sentence(ui, &if broken { format!("{live} {}", w!(lang, SetCheckStops)) } else { live });
        driver_again(ui, self.port.as_ref(), false);
    }
}

/// Installing the app's sound driver again, at the end of the check: the
/// last thing to try when the sound still doesn't reach the speaker, also
/// where Windows says the driver is there and works. Before the click the
/// line explains approval and where the sound may play during the install.
/// `on_pc`: the sound plays on this PC and no speaker was picked, so the
/// line speaks of a speaker the person may pick.
fn driver_again(ui: &mut Ui, port: &dyn SettingsPort, on_pc: bool) {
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
            gap(ui);
            sentence(ui, &if on_pc { w!(lang, SetDriverAgainLineOnPc) } else { w!(lang, SetDriverAgainLine) });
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
                    offer(ui);
                });
            });
        }
    }
}
