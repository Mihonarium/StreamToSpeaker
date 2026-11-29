//! The expandable group at the end of Settings.

use egui::{Rect, Sense, Ui, Vec2, WidgetInfo, WidgetType};

use super::parts::{drop_line, gap, page_button, page_link, plain, sentence, sentence_links, switch_line};
use crate::model::text::Lang;
use crate::settings::port::{Act, AdvancedSettings, CarriedOver, SettingsPort, CATCH_UP_DEFAULT, SILENCE_PACE_DEFAULT};
use crate::settings::words::w;
use crate::ui::icon::Icon;
use crate::ui::look::look_as;
use crate::ui::theme::{focus_ring, radius, size, space, Theme};

#[derive(Default)]
pub(super) struct AdvancedGroup {
    pub(super) open: bool,
    pub(super) counters_open: bool,
    undo: Option<AdvancedSettings>,
}

impl AdvancedGroup {
    pub(super) fn reset(&mut self, port: &dyn SettingsPort, before: AdvancedSettings) {
        port.act(Act::Advanced(before.defaults()));
        self.undo = Some(before);
    }

    pub(super) fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort) {
        let lang = port.lang();
        let values = port.advanced();
        let count = values.changed_count();
        if self.undo.is_some_and(|before| values != before.defaults()) {
            self.undo = None;
        }
        self.header(ui, lang, count);
        if !self.open { return; }

        sentence(ui, &w!(lang, SetAdvancedIntro));
        if let Some(before) = self.undo {
            if sentence_links(ui, &w!(lang, SetAdvancedResetDone), &[&w!(lang, ListeningUndo)]).is_some() {
                port.act(Act::Advanced(before));
                self.undo = None;
            }
        } else if count > 0 {
            if sentence_links(ui, &w!(lang, SetAdvancedDifferences, n = count), &[&w!(lang, SetAdvancedReset)]).is_some() {
                self.reset(port, values);
            }
        }

        let mut edit = AdvancedSettings::default();
        if let Some(on) = values.at_once {
            let choices = [w!(lang, SetGradually), w!(lang, SetAtOnce)];
            let note = changed_note(lang, w!(lang, SetApplyLine), on.then_some(choices[0].as_str()));
            gap(ui);
            if let Some(i) = drop_line(ui, "apply-delay", &w!(lang, SetApply), Some(&note), &[&choices[0], &choices[1]], usize::from(on)) {
                edit.at_once = Some(i == 1);
            }
        }
        edit.realtime = switch(ui, lang, values.realtime, w!(lang, SetForceRealtime), w!(lang, SetForceRealtimeLine));
        edit.mfi = switch(ui, lang, values.mfi, w!(lang, SetMfi), w!(lang, SetMfiLine));
        edit.uncompressed_alac = switch(ui, lang, values.uncompressed_alac, w!(lang, SetAlac), w!(lang, SetAlacLine));

        if values.catch_up_frames.is_some() || values.drift_ppm.is_some() || values.silence_pace_ms.is_some() {
            gap(ui);
            plain(ui, &w!(lang, SetUntilQuit));
            sentence(ui, &w!(lang, SetThisRun));
        }
        if let Some(n) = values.catch_up_frames {
            edit.catch_up_frames = number_line(ui, lang, w!(lang, SetCatchUp), w!(lang, SetCatchUpLine),
                n.into(), CATCH_UP_DEFAULT.into(), &[1, 2, 4, 8, 16, 32], |n| w!(lang, SetFrames, count = n)).map(|v| v as u32);
        }
        if let Some(n) = values.drift_ppm {
            edit.drift_ppm = number_line(ui, lang, w!(lang, SetDrift), w!(lang, SetDriftLine),
                n.into(), 0, &[-200, -100, -50, -20, 0, 20, 50, 100, 200], |n| {
                    let signed = match n.cmp(&0) {
                        std::cmp::Ordering::Less => format!("−{}", n.unsigned_abs()),
                        std::cmp::Ordering::Greater => format!("+{n}"),
                        std::cmp::Ordering::Equal => n.to_string(),
                    };
                    w!(lang, SetPpm, ppm = &signed)
                }).map(|v| v as i32);
        }
        if let Some(n) = values.silence_pace_ms {
            edit.silence_pace_ms = number_line(ui, lang, w!(lang, SetPacing), w!(lang, SetPacingLine),
                n.into(), SILENCE_PACE_DEFAULT.into(), &[5, 8, 10, 12, 15, 20], |n| w!(lang, SetMs, ms = n)).map(|v| v as u32);
        }
        if edit != AdvancedSettings::default() {
            port.act(Act::Advanced(edit));
        }
        if let Some(c) = port.carried_over() { carried_over(ui, port, &c); }
        if let Some(counters) = port.live_counters() {
            gap(ui);
            let label = if self.counters_open { w!(lang, SetHideCounters) } else { w!(lang, SetShowCounters) };
            if page_link(&label).show(ui).clicked() { self.counters_open = !self.counters_open; }
            if self.counters_open {
                let text = counters.iter().map(|(k, val)| format!("{k}: {val}")).collect::<Vec<_>>().join("\n");
                crate::settings::widgets::mono(ui, &text);
            }
        }
    }

    fn header(&mut self, ui: &mut Ui, lang: Lang, count: usize) {
        let t = Theme::of(ui.ctx());
        let width = ui.available_width();
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = width - 28.0;
        job.append(&w!(lang, SetAdvanced), 0.0, egui::TextFormat::simple(t.strong(size::BODY), t.c.text));
        if count > 0 {
            job.append(&format!(" {}", w!(lang, SetAdvancedCount, n = count)), 0.0, egui::TextFormat::simple(t.font(size::BODY), t.c.text_secondary));
        }
        let g = ui.fonts(|f| f.layout_job(job));
        let (r, resp) = ui.allocate_exact_size(Vec2::new(width, (g.size().y + 8.0).max(space::BUTTON_HEIGHT)), Sense::click());
        if resp.clicked() { self.open = !self.open; }
        resp.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, g.text()));
        ui.ctx().accesskit_node_builder(resp.id, |node| node.set_expanded(self.open));
        let look = look_as(ui, &resp, g.text());
        let p = ui.painter();
        // The words start at the page's left edge and the chevron ends at
        // its right edge, where every other row's words and controls do; the
        // hover and focus marks reach a little past both.
        let mark = r.expand2(Vec2::new(6.0, 0.0));
        if look.hovered { p.rect_filled(mark, radius::CONTROL, t.c.hover); }
        p.galley(egui::pos2(r.left(), r.center().y - g.size().y / 2.0), g, t.c.text);
        let icon = if self.open { Icon::ChevronUp } else { Icon::ChevronDown };
        icon.paint(p, Rect::from_center_size(egui::pos2(r.right() - 8.0, r.center().y), Vec2::splat(16.0)), t.c.text_secondary);
        if look.focused { focus_ring(p, mark, radius::CONTROL, true, &t); }
    }
}

fn switch(ui: &mut Ui, lang: Lang, current: Option<bool>, label: String, mut note: String) -> Option<bool> {
    let on = current?;
    gap(ui);
    let edit = switch_line(ui, &label, on);
    if on { note = format!("{note} {}", w!(lang, SetChangedDefaultOff)); }
    crate::settings::widgets::note(ui, &note);
    edit
}

fn changed_note(lang: Lang, note: String, default: Option<&str>) -> String {
    match default {
        Some(default) => format!("{note} {}", w!(lang, SetChangedDefault, default = default)),
        None => note,
    }
}

fn number_line(ui: &mut Ui, lang: Lang, label: String, note: String, current: i64, default: i64, presets: &[i64],
               format: impl Fn(i64) -> String) -> Option<i64> {
    let mut values = presets.to_vec();
    let chosen = values.binary_search(&current).unwrap_or_else(|i| {
        values.insert(i, current);
        i
    });
    let labels: Vec<_> = values.iter().copied().map(&format).collect();
    let refs: Vec<_> = labels.iter().map(String::as_str).collect();
    let note = changed_note(lang, note, (current != default).then(|| format(default)).as_deref());
    gap(ui);
    drop_line(ui, &label, &label, Some(&note), &refs, chosen).map(|i| values[i])
}

fn carried_over(ui: &mut Ui, port: &dyn SettingsPort, c: &CarriedOver) {
    let lang = port.lang();
    gap(ui);
    plain(ui, &w!(lang, SetCarriedTitle));
    if let Some(ms) = c.airplay_ms { sentence(ui, &w!(lang, SetCarriedAirPlay, ms = ms)); }
    if let Some(ms) = c.homepod_ms { sentence(ui, &w!(lang, SetCarriedHomePod, ms = ms)); }
    if c.homepod_buffered { sentence(ui, &w!(lang, SetCarriedBuffered)); }
    let line = if c.speakers.is_empty() { w!(lang, SetCarriedNoneKnown) } else { w!(lang, SetCarriedSpeakers, speakers = &c.speakers.join(", ")) };
    sentence(ui, &line);
    if page_button(&w!(lang, SetCarriedReset)).show(ui).clicked() {
        port.act(Act::ResetCarriedOver);
    }
}
