//! The speaker page edits the delay shown for the selected way.
use crate::model::{command::DelayStep, facts::SpeakerDelay, text::Lang};
use crate::settings::words::w;
use crate::ui::{button::{Button, IconButton}, icon::Icon, inputs::TextField, theme::{size, Theme}};
use egui::{text::{CCursor, CCursorRange}, Key, Modifiers, Ui};

pub(super) struct ExactDelay {
    digits: String,
    initial_ms: i64,
    corrected: Option<u32>,
    select_on_open: bool,
}

impl ExactDelay {
    pub fn new(delay: SpeakerDelay) -> Self {
        let initial_ms = delay.total_ms();
        Self { digits: initial_ms.to_string(), initial_ms, corrected: None, select_on_open: true }
    }

    pub(super) fn show_nearest(&mut self, nearest: u32) {
        self.corrected = Some(nearest);
        self.digits = nearest.to_string();
    }

    pub fn has_edit(&self) -> bool {
        self.digits.parse::<i64>().ok() != Some(self.initial_ms)
    }

    /// Returns whether to close and the change to send, if any.
    pub fn show(&mut self, ui: &mut Ui, lang: Lang, speaker: &str, way: &crate::model::scene::WaySeen) -> (bool, Option<DelayStep>) {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return (true, None);
        }
        let (min, max) = way.bounds();
        let result = ui.horizontal(|ui| {
            let label = w!(lang, DelayLabel);
            let theme = Theme::of(ui.ctx());
            let font = theme.font(size::BODY);
            ui.label(egui::RichText::new(&label).font(font.clone()).color(theme.c.text));
            let field = TextField::new(&mut self.digits, &label).width(72.0).show(ui);
            if self.select_on_open {
                field.request_focus();
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
                    let end = CCursor::new(self.digits.len());
                    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), end)));
                    state.store(ui.ctx(), field.id);
                }
                self.select_on_open = false;
            }
            ui.label(egui::RichText::new(w!(lang, MsUnit)).font(font).color(theme.c.text));
            let value = self.digits.trim().parse::<i64>().ok();
            if field.changed() { self.corrected = None; }
            let allowed = value.filter(|ms| (i64::from(min)..=i64::from(max)).contains(ms));
            let set = Button::standard(&w!(lang, SetDelayValue)).text_size(size::BODY)
                .enabled(allowed.is_some()).show(ui).clicked();
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let close = IconButton::new(Icon::Close, &w!(lang, Close)).show(ui).clicked();
            let step = allowed.filter(|_| set || enter).map(|ms| {
                let change = ms.saturating_sub(i64::from(way.delay.own_ms)).clamp(i32::MIN.into(), i32::MAX.into());
                DelayStep::SetTotal(change as i32)
            });
            if let Some(ms) = value.filter(|_| allowed.is_none() && field.lost_focus()) {
                let nearest = ms.clamp(min.into(), max.into()) as u32;
                self.show_nearest(nearest);
            }
            (close || step.is_some(), step)
        }).inner;
        let outside = self.digits.trim().parse::<i64>().ok().filter(|ms| !(i64::from(min)..=i64::from(max)).contains(ms));
        let nearest = outside.map(|ms| ms.clamp(min.into(), max.into()) as u32).or(self.corrected);
        let theme = Theme::of(ui.ctx());
        if let Some(ms) = nearest {
            let detail = if ms == min { crate::model::panel::lower_limit(lang, speaker, way) }
                else { w!(lang, SetNearestDelay, speaker = speaker, ms = ms) };
            ui.label(egui::RichText::new(detail).color(theme.c.amber));
        }
        ui.label(egui::RichText::new(w!(lang, SetDelayRange, speaker = speaker, min = min, max = max)).color(theme.c.text_secondary));
        result
    }
}
