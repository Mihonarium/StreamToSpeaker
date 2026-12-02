//! A taskbar corner and the two places Windows can put the tray icon.
use egui::{vec2, Align2, Pos2, Rect, Sense, Stroke, Ui};
#[cfg(any(windows, test))]
use super::placement::PxRect;
use crate::ui::{icon::{paint_mark, Icon}, theme::Theme};
use crate::model::text::{t, Lang};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Location {
    Taskbar,
    Overflow,
    #[default]
    Both,
}

impl Location {
    #[cfg(any(windows, test))]
    pub fn from_rects(icon: PxRect, taskbar: PxRect, monitor: PxRect) -> Self {
        let inside = |outer: PxRect, r: PxRect| outer.contains(r.left, r.top) && outer.contains(r.right - 1, r.bottom - 1);
        if icon.width() <= 0 || icon.height() <= 0 || taskbar.width() <= 0 || taskbar.height() <= 0
            || !inside(monitor, icon) || !inside(monitor, taskbar) {
            return Self::Both;
        }
        if inside(taskbar, icon) { Self::Taskbar }
        else if icon.right <= taskbar.left || icon.left >= taskbar.right || icon.bottom <= taskbar.top || icon.top >= taskbar.bottom {
            Self::Overflow
        } else { Self::Both }
    }

    pub fn set(self, ctx: &egui::Context) {
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("tray-location"), self));
    }

    fn get(ui: &Ui) -> Self {
        ui.ctx().data(|d| d.get_temp(egui::Id::new("tray-location"))).unwrap_or_default()
    }
}

pub(crate) fn sentence(ui: &Ui, lang: Lang) -> String {
    match Location::get(ui) {
        Location::Both => t!(lang, IconByClock),
        Location::Overflow => t!(lang, IconInOverflow),
        Location::Taskbar => t!(lang, IconOnTaskbar),
    }
}

pub(crate) const SIZE: egui::Vec2 = vec2(132.0, 56.0);

pub(crate) fn show(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(SIZE, Sense::hover());
    paint(ui, r.min);
}

pub(crate) fn paint(ui: &Ui, origin: Pos2) {
    let theme = Theme::of(ui.ctx());
    let c = &theme.c;
    let p = ui.painter();
    let point = |x, y| origin + vec2(x, y);
    let rect = |x, y, w, h| Rect::from_min_size(point(x, y), vec2(w, h));
    let box_at = |r, fill| p.rect(r, 4.0, fill, Stroke::new(1.0_f32, c.divider));
    box_at(rect(0.5, 29.5, 131.0, 26.0), c.surface);
    let location = Location::get(ui);
    let mark = |x, y| {
        let r = rect(x, y, 22.0, 22.0);
        p.rect_stroke(r, 4.0, Stroke::new(1.5_f32, c.accent));
        paint_mark(p, r.shrink(2.0), c.text, c.accent, false);
    };
    Icon::ChevronUp.paint(p, rect(12.0, 32.0, 20.0, 20.0), c.text);
    if location != Location::Taskbar {
        box_at(rect(1.0, 0.5, 41.0, 27.0), c.surface);
        mark(11.0, 3.0);
    }
    if location != Location::Overflow { mark(44.0, 31.5); }
    p.text(point(122.0, 42.5), Align2::RIGHT_CENTER, "10:24", theme.font(13.0), c.text);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_guide_marks_each_possible_place_in_both_themes_and_at_each_display_scale() {
        use crate::ui::{preview, theme::Mode};
        let fonts = crate::fonts::definitions(&[], &mut |_| None).0;
        for mode in [Mode::Light, Mode::Dark] {
            let accent = Theme::new(mode).c.accent.to_array();
            for scale in [1.0, 1.25, 1.5, 2.0, 2.5, 3.0] {
                for scene in super::super::scenes::scenes().into_iter().filter(|s| s.name.starts_with("tray-location-")) {
                    let pic = preview::render(&scene, &fonts, preview::Settings { mode, scale, time: 0.25 }).unwrap();
                    let marked = |left: f32, top: f32| {
                        let x0 = ((12.0 + left) * scale) as usize;
                        let y0 = ((12.0 + top) * scale) as usize;
                        (y0..y0 + (22.0 * scale) as usize).any(|y| {
                            (x0..x0 + (22.0 * scale) as usize).any(|x| {
                                let i = 4 * (y * pic.width as usize + x);
                                pic.rgba[i..i + 4] == accent
                            })
                        })
                    };
                    assert_eq!(marked(44.0, 31.5), scene.name != "tray-location-under-arrow", "{}", scene.name);
                    assert_eq!(marked(11.0, 3.0), scene.name != "tray-location-on-taskbar", "{}", scene.name);
                }
            }
        }
    }

    #[test]
    fn only_a_reported_icon_inside_a_known_window_marks_one_location() {
        let bar = PxRect::new(-400, 900, 800, 950);
        let monitor = PxRect::new(-400, 0, 800, 950);
        for (icon, expected) in [
            (PxRect::new(640, 911, 660, 931), Location::Taskbar),
            (PxRect::new(650, 731, 670, 751), Location::Overflow),
            (PxRect::new(610, 891, 630, 911), Location::Both),
            (PxRect::new(-32000, -32000, -31980, -31980), Location::Both)] {
            assert_eq!(Location::from_rects(icon, bar, monitor), expected);
        }
    }
}
