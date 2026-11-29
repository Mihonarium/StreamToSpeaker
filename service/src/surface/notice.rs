//! The notice line: one line above the links about something in the
//! background, its mark on the icon column, its words on the text column,
//! its link after the words (under them when they leave no room on their
//! last line) and, where it can be put away, its × on the action column.

use super::{
    grid::*,
    links::link,
    panel::{hit, Drawn},
};
use crate::model::panel::NoticeLine;
use crate::ui::{icon::Icon, theme::Theme};
use egui::{text::Galley, vec2, Rect, Sense, Ui, WidgetInfo, WidgetType};
use std::sync::Arc;

/// Between the words and the link that follows them on their line.
const SPACE: f32 = TIGHT;

/// The words, measured once for the height and the paint.
pub(super) struct Layout<'a> {
    n: &'a NoticeLine,
    words: Arc<Galley>,
    /// The link's left edge and the centre of its line, from the part's
    /// top-left corner, and its width.
    link: (f32, f32, f32),
    h: f32,
}

impl<'a> Layout<'a> {
    pub(super) fn new(ui: &Ui, n: &'a NoticeLine, t: &Theme) -> Self {
        // The words end where a row's state ends when a × follows them.
        let end = if n.close.is_some() { END } else { RIGHT };
        let words = wrapped(ui, job(&n.text, t.font(SMALL), t.c.text_secondary), end - TEXT, SMALL_LINE, false);
        let lines = words.rows.len().max(1) as f32;
        let last = words.rows.last().map(|r| r.rect);
        let last_end = last.map_or(0.0, |r| r.right().ceil());
        let w = n.link.as_ref().map_or(0.0, |a| width(ui, &a.label, t.font(SMALL)).min(end - TEXT));
        // At fractional scales the measured rows can drift from the nominal
        // line grid over a paragraph. Align the link to the last painted row.
        let (x, center, height) = if n.link.is_none() || TEXT + last_end + SPACE + w <= end {
            (TEXT + last_end + SPACE, last.map_or(SMALL_LINE / 2.0, |r| r.center().y), lines * SMALL_LINE)
        } else {
            (TEXT, words.size().y + SMALL_LINE / 2.0, (lines + 1.0) * SMALL_LINE)
        };
        Self {
            n,
            words,
            link: (x, NOTE_PAD + center, w),
            h: 2.0 * NOTE_PAD + height,
        }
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
        let words = rect(o, TEXT, NOTE_PAD, self.words.size().x, self.words.size().y);
        let id = ui.id().with("notice-words");
        ui.interact(words, id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, &self.n.text));
        paint(ui, words, self.words.clone());
        let (x, line_y, w) = self.link;
        if let Some(a) = &self.n.link {
            link(ui, line(o, x, x + w, line_y, LINK_HIT), 0.0, a, SMALL, t, out);
        }
        if let Some(a) = &self.n.close {
            let close = hit(ui, square(o + vec2(ACTION, cy), HIT), true);
            out.icon(ui, close, a, Icon::Close, MARK, t.c.text_secondary, t);
        }
    }
}
