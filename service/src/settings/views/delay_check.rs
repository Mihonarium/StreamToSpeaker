//! The listening check lives only as long as this visible part of the speaker page.
use egui::{pos2, vec2, Event, Key, Rect, Sense, Stroke, Ui};
use std::time::{Duration, Instant};

use super::parts::{buttons, page_button, page_link, plain, sentence, slider_line};
use crate::airplay::record::Heard;
use crate::delay::check::{ball, Check, Measurement, PICTURE_LAG, TICK_INTERVAL};
use crate::model::facts::{DelayFrom, Progress, SpeakerDelay};
use crate::model::panel::delay_figure;
use crate::model::situation::{Doing, WayChoice};
use crate::model::text::{Lang, Number};
use crate::model::{Command, Open, Snapshot, SpeakerId};
use crate::settings::{port::SettingsPort, words::w};
use crate::shell::Ask;
use crate::ui::theme::Theme;

#[derive(Default)]
pub(super) enum Phase {
    #[default]
    Closed,
    Before,
    Listening(Check),
    Result(Measurement),
    Silent,
}

#[derive(Default)]
pub(super) struct DelayCheck {
    pub phase: Phase,
    scope: Option<(u64, WayChoice, i32)>,
    /// Preview scenes freeze the same clock used to draw a live frame.
    pub(super) preview_now: Option<Instant>,
}

impl DelayCheck {
    pub fn page_input(&mut self, ui: &Ui) {
        let Phase::Listening(run) = &mut self.phase else {
            return;
        };
        let now = Instant::now();
        ui.input_mut(|input| {
            input.events.retain(|event| {
                if let Event::Key {
                    key: key @ (Key::ArrowLeft | Key::ArrowRight),
                    modifiers,
                    pressed: true,
                    ..
                } = event
                {
                    if !modifiers.alt && !modifiers.command && !modifiers.ctrl {
                        let step = if modifiers.shift { 100 } else { 10 };
                        let ms = run
                            .delay_ms()
                            .saturating_add_signed(if *key == Key::ArrowLeft {
                                -step
                            } else {
                                step
                            });
                        run.set_delay(ms, now);
                        return false;
                    }
                }
                true
            })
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
                && (!id.is_music_assistant()
                    || scene.situation.speaker(id).is_some_and(|s| s.can_chime))
                && scene.situation.picking.is_none()
                && scene.progress == Progress::Settled
                && matches!(
                    scene.situation.doing,
                    Doing::Playing | Doing::NothingPlaying
                )
        }) else {
            *self = Self::default();
            return;
        };
        let selected = speaker.ways.iter().find(|w| w.way == speaker.way);
        let scope = (
            scene.connection,
            speaker.way,
            selected.map_or(0, |w| w.delay.change_ms),
        );
        if self.scope.replace(scope).is_some_and(|old| old != scope) {
            self.phase = Phase::Closed;
        }
        let now = self.preview_now.unwrap_or_else(Instant::now);
        match &self.phase {
            Phase::Listening(run) if !run.audio.lock().unwrap().playing(now) => {
                self.phase = Phase::Closed
            }
            Phase::Result(m)
                if selected.is_some_and(|w| {
                    m.adjusted(None, w.delay.own_ms, w.delay.floor_ms, w.delay.change_ms)
                        .is_none()
                }) =>
            {
                self.phase = Phase::Closed
            }
            _ => {}
        }
        let title = w!(lang, SetCheckDelay);
        if matches!(self.phase, Phase::Silent) && super::parts::use_this_pc(ui, snap, ask) {
            self.phase = Phase::Closed;
            return;
        }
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
                ui.ctx().request_repaint();
                sentence(ui, &w!(lang, SetMatchTicks));
                sentence(ui, &w!(lang, SetHigherTick, count = run.period));
                let (lane, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::hover());
                controls(ui, lang, run, now);
                draw_lane(ui, lane, run, now);
                let (done, silent) = buttons(ui, |ui| {
                    let done = page_button(&w!(lang, Done)).show(ui).clicked();
                    let silent = page_button(&w!(lang, SetNoTicks)).show(ui).clicked();
                    close = page_link(&w!(lang, Close)).show(ui).clicked();
                    (done, silent)
                });
                if done {
                    self.phase = if port.finish_delay_check(run, Heard::Plays) {
                        Phase::Result(Measurement {
                            setting: run.setting,
                            ms: run.delay_ms(),
                        })
                    } else {
                        Phase::Closed
                    };
                } else if silent {
                    let current = port.finish_delay_check(run, Heard::Silent);
                    if current
                        && speaker.way == WayChoice::AirPlayShort
                        && speaker.offers(WayChoice::AirPlaySteady)
                    {
                        self.phase = Phase::Silent;
                    } else {
                        close = true;
                        if current {
                            ask(Ask::Open(Open::CantHear(Some(id.clone()))));
                        }
                    }
                }
            }
            Phase::Result(result) => {
                let delay = SpeakerDelay {
                    from: DelayFrom::Measured(result.ms),
                    ..SpeakerDelay::asked(0)
                };
                plain(
                    ui,
                    &w!(
                        lang,
                        SetMatchedResult,
                        speaker = name,
                        delay = &delay_figure(lang, delay)
                    ),
                );
                close = page_link(&w!(lang, Close)).show(ui).clicked();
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
            let shown_ms = selected.map_or(0, |w| match w.delay.from {
                DelayFrom::Measured(ms) => ms,
                _ => w.delay.total_ms() as u32,
            });
            self.phase = port
                .start_delay_check(scene.connection, speaker.way, shown_ms)
                .map_or(Phase::Closed, Phase::Listening);
        }
    }
}

fn controls(ui: &mut Ui, lang: Lang, run: &mut Check, now: Instant) {
    let label = w!(lang, DelayLabel);
    let shown = w!(
        lang,
        Seconds,
        seconds = &crate::model::panel::hundredths_seconds(lang, run.delay_ms())
    );
    if let Some(seconds) = slider_line(
        ui,
        &label,
        &shown,
        run.delay_ms() as f32 / 1000.0,
        0.0..=run.max_ms as f32 / 1000.0,
        0.01,
        &label,
    ) {
        run.set_delay((seconds * 1000.0).round() as u32, now);
    }
    egui::Grid::new("delay-check-steps")
        .min_col_width(0.0)
        .spacing(vec2(8.0, 4.0))
        .show(ui, |ui| {
            for shorter in [true, false] {
                let (question, direction) = if shorter {
                    (w!(lang, SetTickBefore), w!(lang, SetShorter))
                } else {
                    (w!(lang, SetTickAfter), w!(lang, SetLonger))
                };
                ui.label(egui::RichText::new(question).color(Theme::of(ui.ctx()).c.text_secondary));
                ui.label(&direction);
                for ms in [10, 100] {
                    let amount = w!(
                        lang,
                        Seconds,
                        seconds = Number {
                            value: ms.into(),
                            scale: 3
                        }
                    );
                    let next = run
                        .delay_ms()
                        .saturating_add_signed(if shorter { -ms } else { ms })
                        .min(run.max_ms);
                    if page_button(&amount)
                        .small()
                        .accessible_name(w!(
                            lang,
                            SetCheckStep,
                            direction = &direction,
                            amount = &amount
                        ))
                        .enabled(next != run.delay_ms())
                        .show(ui)
                        .clicked()
                    {
                        run.set_delay(next, now);
                    }
                }
                ui.end_row();
            }
        });
    sentence(ui, &w!(lang, SetMatchKeys));
}

fn draw_lane(ui: &Ui, lane: Rect, run: &Check, now: Instant) {
    let first = run.audio.lock().unwrap().first_tick();
    let frame = first.map(|at| {
        ball(
            now,
            at,
            TICK_INTERVAL,
            Duration::from_millis(run.delay_ms().into()),
            PICTURE_LAG,
        )
    });
    let lit = run.high(frame.as_ref().and_then(|f| f.crossing));
    let colors = Theme::of(ui.ctx()).c;
    let p = ui.painter();
    p.rect_filled(lane, 5.0, colors.chrome);
    let center = lane.center();
    let track = lane.shrink(14.0);
    p.line_segment(
        [pos2(track.left(), center.y), pos2(track.right(), center.y)],
        Stroke::new(1.0_f32, colors.track),
    );
    let (size, ink) = if lit {
        (vec2(8.0, 46.0), colors.accent)
    } else {
        (vec2(2.0, 34.0), colors.text_secondary)
    };
    p.rect_filled(Rect::from_center_size(center, size), 1.0, ink);
    let x = center.x + frame.map_or(-1.0, |f| f.x) * track.width() / 2.0;
    p.circle(
        pos2(x, center.y),
        8.0,
        colors.accent,
        Stroke::new(1.5_f32, colors.surface),
    );
}
