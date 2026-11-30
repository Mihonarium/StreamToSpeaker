//! The notice line: one line above the links about something in the
//! background, its mark on the icon column, its words on the text column,
//! its link after the words (under them when they leave no room on their
//! last line) and, where it can be put away, its × on the action column.

use super::{
    grid::*,
    links::draw_link,
    panel::{hit, Drawn},
};
use crate::model::{panel::{Act, NoticeLine}, Command};
use crate::ui::{icon::Icon, theme::Theme};
use egui::{text::Galley, vec2, Rect, Sense, Ui, WidgetInfo, WidgetType};
use std::sync::Arc;

/// Between the words and the link that follows them on their line.
const SPACE: f32 = TIGHT;

/// The words, measured once for the height and the paint.
pub(super) struct Layout<'a> {
    n: &'a NoticeLine,
    words: Arc<Galley>,
    text_x: f32,
    /// The link's left edge and the centre of its line, from the part's
    /// top-left corner, and its width.
    link: (f32, f32, f32),
    others: Vec<(f32, f32, f32)>,
    h: f32,
}

impl<'a> Layout<'a> {
    pub(super) fn new(ui: &Ui, n: &'a NoticeLine, t: &Theme) -> Self {
        let end = if n.close.is_some() { END } else { RIGHT };
        let measure = |width| wrapped(ui, job(&n.text, t.font(SMALL), t.c.text_secondary), width, SMALL_LINE, false);
        let mut text_x = TEXT;
        let mut words = measure(end - text_x);
        if n.close.is_some() && words.rows.len() >= 3 {
            // A long explanation can use the space between the mark and the
            // close button when that saves a whole line. Links keep their gutter.
            let left = ICON + RADIO / 2.0 + TIGHT;
            let wider = measure(ACTION - HIT / 2.0 - left);
            if wider.rows.len() < words.rows.len() {
                text_x = left;
                words = wider;
            }
        }
        let lines = words.rows.len().max(1) as f32;
        let last = words.rows.last().map(|r| r.rect);
        let last_end = last.map_or(0.0, |r| r.right().ceil());
        let w = n.link.as_ref().map_or(0.0, |a| width(ui, &a.label, t.font(SMALL)).min(end - TEXT));
        // At fractional scales the measured rows can drift from the nominal
        // line grid over a paragraph. Align the link to the last painted row.
        // Keep the Settings sentence on its own line, with all four
        // choices together underneath it regardless of font rounding.
        let playing = n.link.as_ref().is_some_and(|a| matches!(a.command,
            Command::Listening { action: crate::model::command::ListeningAction::Stop, .. }));
        let (x, center, height) = if n.link.is_none() || (!playing && text_x + last_end + SPACE + w <= end) {
            (text_x + last_end + SPACE, last.map_or(SMALL_LINE / 2.0, |r| r.center().y), lines * SMALL_LINE)
        } else {
            (TEXT, words.size().y + SMALL_LINE / 2.0, (lines + 1.0) * SMALL_LINE)
        };
        let mut others = Vec::new();
        let mut right = x + w;
        let mut y = center;
        let mut height = height;
        for a in &n.other_links {
            let w = width(ui, &a.label, t.font(SMALL)).min(end - LEFT);
            if right + GAP + w > end {
                // A long action on its own row can also use the icon column.
                right = if w > end - TEXT { LEFT } else { TEXT };
                y += SMALL_LINE + TIGHT;
                height += SMALL_LINE + TIGHT;
            } else { right += GAP; }
            others.push((right, NOTE_PAD + y, w));
            right += w;
        }
        Self {
            n, others,
            words, text_x,
            link: (x, NOTE_PAD + center, w),
            h: 2.0 * NOTE_PAD + height,
        }
    }

    pub(super) fn warning(&self) -> bool {
        use crate::model::command::NoticeKind::*;
        matches!(self.n.kind, RestartPending | AdapterOff | RefusedInGroup | SettingsSave | SettingsLoad | MissedPopup)
    }

    pub(super) fn height(&self) -> f32 {
        self.h
    }

    pub(super) fn draw(&self, ui: &mut Ui, r: Rect, t: &Theme, out: &mut Drawn) {
        let o = r.min;
        let cy = NOTE_PAD + SMALL_LINE / 2.0;
        if let Some(m) = self.n.mark {
            mark(ui, m, o + vec2(ICON, cy), RADIO, t);
        }
        // The words, which a screen reader reads as they are shown.
        let words = rect(o, self.text_x, NOTE_PAD, self.words.size().x, self.words.size().y);
        let id = ui.id().with("notice-words");
        ui.interact(words, id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, &self.n.text));
        paint(ui, words, self.words.clone());
        let (x, line_y, w) = self.link;
        let action_hit = |ui: &mut Ui, area: Rect, act: &Act| {
            match &act.command {
                Command::Listening { session, address, action } => {
                    ui.interact(area, ui.make_persistent_id(("listening", session, address, action)), Sense::click())
                }
                _ => hit(ui, area, true),
            }
        };
        if let Some(a) = &self.n.link {
            let area = line(o, x, x + w, line_y, LINK_HIT);
            let response = action_hit(ui, area, a);
            draw_link(ui, response, area, a, SMALL, t, out);
        }
        for (a, &(x,y,w)) in self.n.other_links.iter().zip(&self.others) {
            let area = line(o, x, x + w, y, SMALL_LINE);
            let response = action_hit(ui, area, a);
            draw_link(ui, response, area, a, SMALL, t, out);
        }
        if let Some(a) = &self.n.close {
            let close = action_hit(ui, square(o + vec2(ACTION, cy), HIT), a);
            out.icon(ui, close, a, Icon::Close, MARK, t.c.text_secondary, t);
        }
    }
}
