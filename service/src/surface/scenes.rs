//! Pictures of the flyout as it opens from the notification area.
use super::{
    grid::*,
    panel::{name, show, PanelUi},
};
use crate::{
    model::{
        panel::{panel, About, DelayHead, Panel},
        samples,
    },
    ui::{
        look::Force,
        preview::{Scene, Stage},
        theme::Theme,
    },
};
use egui::{vec2, Rect, Sense, Ui};
const SIZE: [f32; 2] = [WIDTH + 2.0 * (MARGIN + RULE), 0.0];
/// The room the panel by the clock gets (the work area less the gaps above
/// and below it) on 1920 × 1080 at 100 % and on 1366 × 768 at 125 %, each
/// with a 48-pixel taskbar.
const LARGE_DISPLAY: f32 = 1006.0;
const SMALL_DISPLAY: f32 = 540.0;
/// The long lists open on a display that leaves the panel 640 points, as
/// a panel opens: scrolled to the place, the focus ring not yet shown.
fn draw(ui: &mut Ui, stage: &mut Stage, sample: &str, forced: Option<(Target, Force)>) {
    let p = panel(&samples::named(sample));
    let mut state = PanelUi::default();
    let long = sample.starts_with("many-speakers") || sample.starts_with("thirty-");
    if long {
        state.focus_place();
        crate::ui::look::set_focus_visible(ui.ctx(), false);
    }
    let drawn = framed(ui, &p, &mut state, if long { 640.0 } else { f32::INFINITY });
    if let Some((target, force)) = forced {
        let name = target.name(&p);
        let r = drawn.controls.iter().find(|c| c.name == name).expect("visible preview target").rect;
        match force {
            Force::Hover => stage.hover_named(r, name),
            Force::Press => stage.press_named(r, name),
            Force::Focus => stage.focus_named(r, name),
        }
    }
}
/// The panel in its frame, as tall as `cap` allows.
fn framed(ui: &mut Ui, p: &Panel, state: &mut PanelUi, cap: f32) -> super::panel::Drawn {
    let t = Theme::of(ui.ctx());
    let origin = ui.cursor().min;
    let frame = rect(
        origin,
        MARGIN + RULE,
        MARGIN + RULE,
        WIDTH,
        ui.available_height(),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(frame)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    let frame = egui::Frame::none()
        .fill(t.c.surface)
        .stroke(t.card_stroke())
        .rounding(GAP)
        .shadow(t.shadow())
        .show(&mut child, |u| show(u, p, state, cap));
    ui.allocate_rect(
        Rect::from_min_max(
            origin,
            frame.response.rect.max + vec2(MARGIN + RULE, MARGIN + RULE),
        ),
        Sense::hover(),
    );
    frame.inner
}
/// The panel as it opens with `sample` on a display that leaves it `cap`
/// points: scrolled to the place, the focus ring not yet shown.
fn case(ui: &mut Ui, sample: &str, cap: f32) {
    let mut state = PanelUi::default();
    state.focus_place();
    crate::ui::look::set_focus_visible(ui.ctx(), false);
    framed(ui, &panel(&samples::named(sample)), &mut state, cap);
}
/// A click on the row of `name` (the samples' `slug`) among thirty speakers
/// on the small display, frame by frame: each pass of the picture is the
/// next frame of the panel, with the pointer on that row from the second
/// on. Step 1: the pointer on the row; 2: the frame after the click, while
/// the app connects; 3: once that speaker plays. The arrow is where the
/// pointer is.
fn click(ui: &mut Ui, stage: &mut Stage, name: &str, slug: &str, step: u8) {
    let id = egui::Id::new(("click", slug, step));
    let pass = stage.pass();
    let mut state: PanelUi = ui.ctx().data(|d| d.get_temp(id.with("state"))).unwrap_or_else(|| {
        let mut s = PanelUi::default();
        s.focus_place();
        s
    });
    crate::ui::look::set_focus_visible(ui.ctx(), false);
    let pointer = ui.ctx().data(|d| d.get_temp::<Option<egui::Pos2>>(id.with("pointer"))).flatten();
    let sample = match (step, pass) {
        (1, _) | (_, 0) => "thirty-speakers".to_string(),
        (3, 2..) => format!("thirty-speakers-on-{slug}"),
        _ => format!("thirty-speakers-connecting-{slug}"),
    };
    let p = panel(&samples::named(&sample));
    if step > 1 && pass == 1 {
        // The click, as the panel takes it from the row.
        if let Some(row) = p.list.rows.iter().find(|r| r.name == name) {
            state.switched(row.place.clone(), pointer);
        }
    }
    let drawn = framed(ui, &p, &mut state, SMALL_DISPLAY);
    // Where the row is as the panel opens; a row out of view can't be
    // clicked there, and the picture has no pointer.
    if pass == 0 {
        let at = drawn.controls.iter().find(|c| c.name == name).map(|c| egui::pos2(c.rect.left() + 2.0 * TEXT + 20.0, c.rect.center().y));
        ui.ctx().data_mut(|d| d.insert_temp(id.with("pointer"), at));
    }
    if let Some(at) = ui.ctx().data(|d| d.get_temp::<Option<egui::Pos2>>(id.with("pointer"))).flatten() {
        stage.point_at(at);
        arrow(ui, at);
    }
    ui.ctx().data_mut(|d| d.insert_temp(id.with("state"), state));
}
/// The pointer as Windows draws it, its tip at `at`.
fn arrow(ui: &Ui, at: egui::Pos2) {
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("pointer")));
    let pts = |list: &[(f32, f32)]| list.iter().map(|(x, y)| at + vec2(*x, *y)).collect::<Vec<_>>();
    let head = pts(&[(0.0, 0.0), (0.0, 16.0), (11.3, 11.8)]);
    let tail = pts(&[(3.6, 12.6), (6.6, 19.0), (9.0, 18.0), (6.2, 11.9)]);
    let outline = pts(&[(0.0, 0.0), (0.0, 16.0), (3.6, 12.6), (6.6, 19.0), (9.0, 18.0), (6.2, 11.9), (11.3, 11.8)]);
    for part in [head, tail] {
        p.add(egui::Shape::convex_polygon(part, egui::Color32::WHITE, egui::Stroke::NONE));
    }
    p.add(egui::Shape::closed_line(outline, egui::Stroke::new(1.0_f32, egui::Color32::BLACK)));
}
macro_rules! pictures {
    ($($name:literal),* $(,)?) => {
        vec![$(Scene {
            name: concat!("flyout-", $name),
            size: SIZE,
            draw: |ui, stage| draw(ui, stage, $name, None),
        }),*]
    };
}
#[derive(Clone, Copy)]
enum Target {
    Office,
    Kitchen,
    Gear,
    Amount,
    Way,
    Link,
    NoteButton,
    Close,
    NoticeLink,
    NoticeClose,
}
impl Target {
    fn name(self, p: &Panel) -> &str {
        match self {
            Self::Office => &p.list.rows.last().unwrap().spoken,
            Self::Kitchen => &p.list.rows.iter().find(|r| r.marked).unwrap().spoken,
            Self::Gear => &p.list.rows.last().unwrap().gear.label,
            Self::Link => name(&p.links[1]),
            Self::Amount | Self::Way => {
                let About::Delay(d) = &p.about else {
                    unreachable!()
                };
                if matches!(self, Self::Amount) {
                    return name(&d.rows[0].small);
                }
                let DelayHead::Ways { lines, .. } = &d.head else {
                    unreachable!()
                };
                &lines[1].spoken
            }
            Self::NoteButton | Self::Close => {
                let About::Note(n) = &p.about else {
                    unreachable!()
                };
                name(
                    if matches!(self, Self::Close) {
                        n.close.as_ref()
                    } else {
                        n.button.as_ref()
                    }
                    .unwrap(),
                )
            }
            Self::NoticeLink => name(p.notice.as_ref().unwrap().link.as_ref().unwrap()),
            Self::NoticeClose => &p.notice.as_ref().unwrap().close.as_ref().unwrap().label,
        }
    }
}

macro_rules! looks {
    ($($name:literal => ($target:ident, $force:ident)),* $(,)?) => {
        [$(Scene {
            name:concat!("flyout-look-",$name),size:SIZE,
            draw:|ui,stage| {
                let target=Target::$target;
                let sample=match target {
                    Target::NoteButton|Target::Close => "pc-kitchen-stopped-responding",
                    Target::NoticeLink => "notice-update",
                    Target::NoticeClose => "notice-updated",
                    _ => "kitchen-playing",
                };
                draw(ui,stage,sample,Some((target,Force::$force)));
            }
        }),*]
    }
}
/// One picture per sample and per forced control look.
pub fn scenes() -> Vec<Scene> {
    let mut all = samples::with_sample_names!(pictures);
    macro_rules! apps {
        ($($name:literal),*) => { [$(Scene {
            name: $name, size: SIZE, draw: |ui, stage| draw(ui, stage, $name, None),
        }),*] };
    }
    all.extend(samples::with_sample_names!(apps_panel, apps));
    all.extend(looks! {
        "row-pointed"=>(Office,Hover),
        "row-pressed"=>(Office,Press),
        "marked-row-pointed"=>(Kitchen,Hover),
        "gear-pointed"=>(Gear,Hover),
        "amount-pointed"=>(Amount,Hover),
        "amount-pressed"=>(Amount,Press),
        "way-pointed"=>(Way,Hover),
        "link-pointed"=>(Link,Hover),
        "note-button-pointed"=>(NoteButton,Hover),
        "close-pointed"=>(Close,Hover),
        "notice-link-pointed"=>(NoticeLink,Hover),
        "notice-close-pointed"=>(NoticeClose,Hover),
        "focus-row"=>(Office,Focus),
        "focus-amount"=>(Amount,Focus),
        "focus-link"=>(Link,Focus),
        "focus-gear"=>(Gear,Focus),
        "focus-notice-close"=>(NoticeClose,Focus),
    });
    macro_rules! cases {
        ($($name:literal => ($sample:literal, $cap:expr)),* $(,)?) => {
            [$(Scene { name: concat!("case-flyout-", $name), size: SIZE, draw: |ui, _| case(ui, $sample, $cap) }),*]
        };
    }
    all.extend(cases! {
        "6-pc-small" => ("six-speakers", SMALL_DISPLAY),
        "6-office-small" => ("six-speakers-on-office", SMALL_DISPLAY),
        "12-pc-large" => ("twelve-speakers", LARGE_DISPLAY),
        "12-office-large" => ("twelve-speakers-on-office", LARGE_DISPLAY),
        "12-pc-small" => ("twelve-speakers", SMALL_DISPLAY),
        "12-office-small" => ("twelve-speakers-on-office", SMALL_DISPLAY),
        "30-pc-large" => ("thirty-speakers", LARGE_DISPLAY),
        "30-room-15-large" => ("thirty-speakers-on-room-15", LARGE_DISPLAY),
        "30-pc-small" => ("thirty-speakers", SMALL_DISPLAY),
        "30-room-15-small" => ("thirty-speakers-on-room-15", SMALL_DISPLAY),
        "30-pc-small-notice" => ("thirty-speakers-notice", SMALL_DISPLAY),
        "30-room-15-small-notice" => ("thirty-speakers-on-room-15-notice", SMALL_DISPLAY),
    });
    all.extend([
        Scene { name: "case-click-kitchen-1-pointing", size: SIZE, draw: |ui, st| click(ui, st, "Kitchen", "kitchen", 1) },
        Scene { name: "case-click-kitchen-2-connecting", size: SIZE, draw: |ui, st| click(ui, st, "Kitchen", "kitchen", 2) },
        Scene { name: "case-click-kitchen-3-playing", size: SIZE, draw: |ui, st| click(ui, st, "Kitchen", "kitchen", 3) },
        Scene { name: "case-click-room-7-1-pointing", size: SIZE, draw: |ui, st| click(ui, st, "Room 7", "room-7", 1) },
        Scene { name: "case-click-room-7-2-connecting", size: SIZE, draw: |ui, st| click(ui, st, "Room 7", "room-7", 2) },
        Scene { name: "case-click-room-7-3-playing", size: SIZE, draw: |ui, st| click(ui, st, "Room 7", "room-7", 3) },
    ]);
    all
}
