//! The listening check lives only as long as this visible part of the speaker page.
use egui::{Event, Key, PointerButton, Ui};
use std::time::{Duration, Instant};

use super::parts::{buttons, page_button, page_link, plain, sentence};
use crate::airplay::record::Heard;
use crate::delay::check::{Check, TICKS};
use crate::model::facts::{DelayFrom, Progress, SpeakerDelay};
use crate::model::panel::delay_figure;
use crate::model::situation::{Doing, WayChoice};
use crate::model::{Command, Open, Snapshot, SpeakerId};
use crate::settings::{port::SettingsPort, words::w};
use crate::shell::Ask;

#[derive(Default)]
pub(super) enum Phase {
    #[default]
    Closed,
    Before,
    Listening(Check),
    Result(u32),
    Uneven,
    Silent,
}

#[derive(Default)]
pub(super) struct DelayCheck {
    pub phase: Phase,
    scope: Option<(u64, WayChoice, i32)>,
    pointer_down: Option<Instant>,
}

impl DelayCheck {
    pub fn page_input(&mut self, ui: &Ui) {
        let Phase::Listening(run) = &mut self.phase else { return };
        let now = Instant::now();
        ui.input_mut(|input| {
            self.pointer_down = input.pointer.primary_pressed().then_some(now);
            input.events.retain(|event| match event {
                Event::Key {
                    key: Key::Space,
                    pressed,
                    repeat,
                    ..
                } => {
                    if *pressed && !repeat {
                        run.tap(now);
                    }
                    false
                }
                Event::Text(text) if text == " " => false,
                _ => true,
            });
        });
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        id: &SpeakerId,
        name: &str,
        port: &dyn SettingsPort,
        ask: &mut dyn FnMut(Ask),
    ) {
        let scene = &snap.scene;
        let lang = snap.lang;
        let Some(speaker) = scene.speaker(id).filter(|_| {
            scene.situation.place_speaker() == Some(id)
                && scene.connection != 0
                && (!id.is_music_assistant() || scene.situation.speaker(id).is_some_and(|s| s.can_chime))
                && scene.situation.picking.is_none()
                && scene.progress == Progress::Settled
                && matches!(scene.situation.doing, Doing::Playing | Doing::NothingPlaying)
        }) else {
            *self = Self::default();
            return;
        };
        let selected = speaker.ways.iter().find(|w| w.way == speaker.way);
        let scope = (scene.connection, speaker.way, selected.map_or(0, |w| w.delay.change_ms));
        if self.scope.replace(scope).is_some_and(|old| old != scope) {
            self.phase = Phase::Closed;
        }
        let title = w!(lang, SetCheckDelay);
        if matches!(self.phase, Phase::Closed) {
            if page_link(&title).show(ui).clicked() {
                self.phase = Phase::Before;
            }
            return;
        }
        crate::settings::widgets::strong(ui, &title, crate::ui::theme::size::BODY);
        let mut start = false;
        let mut close = false;
        match &mut self.phase {
            Phase::Before => {
                sentence(ui, &w!(lang, SetCheckDelayIntro, speaker = name));
                buttons(ui, |ui| {
                    start = page_button(&w!(lang, SetStartTicks)).show(ui).clicked();
                    close = page_link(&w!(lang, Close)).show(ui).clicked();
                });
            }
            Phase::Listening(run) => {
                let now = Instant::now();
                sentence(ui, &w!(lang, SetTapAlong));
                let button = ui.add_sized([ui.available_width(), 52.0], egui::Button::new(w!(lang, SetTap)));

                let accessible = button.clicked() && !button.clicked_by(PointerButton::Primary);
                if let Some(at) = self.pointer_down.take().filter(|_| button.contains_pointer()) {
                    run.tap(at);
                } else if accessible {
                    run.tap(now);
                }
                plain(
                    ui,
                    &w!(lang, SetTapCount, count = run.taps.len().min(TICKS), total = TICKS),
                );
                let silent = buttons(ui, |ui| {
                    let silent = page_button(&w!(lang, SetNoTicks)).show(ui).clicked();
                    close = page_link(&w!(lang, Close)).show(ui).clicked();
                    silent
                });
                if silent {
                    let current = port.finish_delay_check(run, Some(Heard::Silent), None);
                    if current && speaker.way == WayChoice::AirPlayShort && speaker.offers(WayChoice::AirPlaySteady) {
                        self.phase = Phase::Silent;
                    } else {
                        close = true;
                        if current {
                            ask(Ask::Open(Open::CantHear(Some(id.clone()))));
                        }
                    }
                } else if !close {
                    if let Some(result) = run.result(now) {
                        let heard = (!run.taps.is_empty()).then_some(Heard::Plays);
                        let ms = result.ok();
                        self.phase = if port.finish_delay_check(run, heard, ms) {
                            ms.map_or(Phase::Uneven, Phase::Result)
                        } else {
                            Phase::Closed
                        };
                    } else {
                        ui.ctx().request_repaint_after(Duration::from_millis(50));
                    }
                }
            }
            Phase::Result(ms) => {
                let delay = SpeakerDelay {
                    from: DelayFrom::Measured(*ms),
                    ..SpeakerDelay::asked(0)
                };
                plain(
                    ui,
                    &w!(
                        lang,
                        SetTappedResult,
                        speaker = name,
                        delay = &delay_figure(lang, delay)
                    ),
                );
                close = page_link(&w!(lang, Close)).show(ui).clicked();
            }
            Phase::Uneven => {
                sentence(ui, &w!(lang, SetTapsUneven));
                buttons(ui, |ui| {
                    start = page_button(&w!(lang, SetRetryTicks)).show(ui).clicked();
                    close = page_link(&w!(lang, Close)).show(ui).clicked();
                });
            }
            Phase::Silent => {
                sentence(ui, &w!(lang, SetNoTicksBuffered, speaker = name));
                buttons(ui, |ui| {
                    if page_button(&w!(lang, BackToBuffered)).show(ui).clicked() {
                        ask(Ask::Command(Command::ChooseWay {
                            speaker: id.clone(),
                            way: WayChoice::AirPlaySteady,
                        }));
                        close = true;
                    }
                    close |= page_link(&w!(lang, Close)).show(ui).clicked();
                });
            }
            Phase::Closed => unreachable!(),
        }
        if close {
            self.phase = Phase::Closed;
        } else if start {
            self.phase = port
                .start_delay_check(scene.connection, speaker.way)
                .map_or(Phase::Closed, Phase::Listening);
        }
    }
}
