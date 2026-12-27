//! Paint a model panel at the cursor. Only the list changes height under a cap.
pub use super::grid::WIDTH;
use super::{about, grid::*, links, list, notice, place};
use crate::model::{
    panel::{Act, ListPart, NoticeLine, Panel},
    state::Place,
    Command, VolumeOwner,
};
use crate::ui::{
    button::Button,
    icon::Icon,
    inside,
    look::look_as_exact,
    theme::{focus_ring, Theme},
};
use egui::{vec2, Color32, Pos2, Rect, Response, Sense, Ui, WidgetInfo, WidgetType};

/// Presentation state retained by the open panel.
#[derive(Clone, Debug, Default)]
pub struct PanelUi {
    pub(super) keyboard: list::Keyboard,
    /// Last volume requested while waiting for the model to acknowledge it.
    pub(super) pending: Option<(VolumeOwner, u8)>,
    pub(super) notice: Held,
    pub(super) zone: Zone,
    rows: HeldRows,
    aim: Aim,
    /// Where the panel was in the last frame; `None` before it is drawn.
    area: Option<Rect>,
    donation_reported: bool,
}

impl PanelUi {
    /// As the panel opens: on the next frame, focus the current place (or
    /// This PC when none is marked) and scroll the list to it, and take the
    /// notice line, the rows and the part about the place as they are.
    pub fn focus_place(&mut self) {
        self.keyboard.focus_place();
        self.area = None;
        self.aim = Aim::default();
        self.donation_reported = false;
        self.zone = Zone::default();
        self.rows = HeldRows::default();
        self.notice = Held::default();
    }

    pub(crate) fn reveal_place(&mut self) { self.keyboard.reveal = true; }

    pub(crate) fn report_donation(&mut self, ui: &Ui, out: &mut Drawn) {
        let showing = !self.notice.blank && self.notice.line.as_ref().is_some_and(|n| n.kind == crate::model::command::NoticeKind::Donation)
            && out.parts[3].is_positive() && ui.clip_rect().contains(out.parts[3].center());
        if ui.ctx().will_discard() { return; }
        if showing && !self.donation_reported { out.commands.push(Command::DonationShown); }
        self.donation_reported = showing;
    }

    /// The person switched to the speaker at `to` from this panel, with the
    /// pointer at `at`: see [`Zone`].
    pub(crate) fn switched(&mut self, to: Place, at: Option<Pos2>) {
        self.zone.clicked = Some(Clicked { place: to, at });
    }

    /// Whether the pointer is on the panel as it was last drawn.
    fn aimed_at(&self, pointer: Option<Pos2>) -> bool {
        self.area.zip(pointer).is_some_and(|(area, p)| area.contains(p))
    }
}

/// Hold layout changes during a press and for one second after pointer movement.
/// When the layout catches up, a control that moved under the pointer waits
/// for deliberate movement before accepting a pointer action.
#[derive(Clone, Debug, Default)]
pub(super) struct Aim {
    screen_position: Option<Pos2>,
    layout_moved: bool,
    origin: Pos2,
    moved: f64,
    guarded: Option<Pos2>,
    target: Option<Command>,
}

impl Aim {
    pub(super) fn frame(&mut self, ui: &Ui, inside: bool) -> bool {
        let (origin, pointer, time, pressed) = ui.input(|i| (
            i.viewport().inner_rect.map_or(Pos2::ZERO, |r| r.min), i.pointer.hover_pos(), i.time,
            i.pointer.any_down() || i.pointer.any_released()));
        let pos = pointer.map(|p| p + origin.to_vec2());
        self.layout_moved = inside && origin != self.origin && self.screen_position == pos;
        self.origin = origin;
        if pos != self.screen_position {
            self.screen_position = pos;
            self.moved = time;
        }
        if !inside || self.guarded.zip(pos).is_some_and(|(a,b)| a.distance(b) > 3.0) {
            self.guarded = None;
        }
        let remaining = self.moved + 1.0 - time;
        if inside && remaining > 0.0 {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(remaining));
        }
        inside && (pressed || remaining > 0.0)
    }

    pub(super) fn finish(&mut self, ui: &Ui, out: &mut Drawn, refresh: bool, notice_changed: bool) {
        let target = ui.input(|i| i.pointer.hover_pos()).and_then(|pos| out.controls.iter().rev()
            .find(|c| c.rect.contains(pos)).and_then(|c| c.command.clone()));
        if notice_changed || (refresh || self.layout_moved) && target != self.target {
            self.guarded = self.screen_position;
        }
        self.target = target;
        if self.guarded.is_some() && ui.input(|i| i.pointer.any_down() || i.pointer.any_released()) {
            out.commands.clear();
        }
    }
}

/// A notice keeps its space while someone aims. The answer to a notice
/// action appears immediately, with its new action protected against a double click.
#[derive(Clone, Debug, Default)]
pub(super) struct Held {
    line: Option<NoticeLine>,
    /// Its place is kept, empty.
    blank: bool,
    /// The person clicked a link of the line, since the pointer came onto
    /// the panel.
    answering: bool,
    /// Where the pointer was at that click, until it moves.
    clicked_at: Option<Pos2>,
}

impl Held {
    /// What it holds after a frame in which the model has `now`, the
    /// pointer on the panel or not.
    fn next(&self, now: Option<&NoticeLine>, aimed_at: bool) -> (Option<NoticeLine>, bool) {
        match (&self.line, now) {
            _ if !aimed_at => (now.cloned(), false),
            (Some(held), Some(now)) if held == now && !self.blank => (Some(held.clone()), false),
            (Some(held), Some(now)) if self.answering && !self.blank && held.kind == now.kind => (Some(now.clone()), false),
            (Some(held), _) => (Some(held.clone()), true),
            (None, _) => (None, false),
        }
    }

    fn follow(&mut self, now: Option<&NoticeLine>, aimed_at: bool) {
        (self.line, self.blank) = self.next(now, aimed_at);
    }

    /// Where the pointer is in this frame, on the panel or not.
    fn pointer(&mut self, at: Option<Pos2>, aimed_at: bool) {
        if !aimed_at {
            (self.answering, self.clicked_at) = (false, None);
        }
        // Once the pointer moves, what is under it takes clicks again.
        if self.clicked_at.zip(at).is_some_and(|(clicked, p)| clicked.distance(p) > 3.0) {
            self.clicked_at = None;
        }
    }

    /// A link of the line was used: clicked with the pointer at `at`, or
    /// with a key (`None`).
    fn clicked(&mut self, at: Option<Pos2>) {
        (self.answering, self.clicked_at) = (true, at);
    }

    /// The line's × was used.
    fn closed(&mut self) {
        (self.answering, self.clicked_at) = (false, None);
    }
}

/// The part about the place where the list can't show every row (the
/// panel at the display's limit, or a window shorter than the panel): it is
/// as tall as what it shows, so that the list has every point nothing else
/// needs. Where every row fits, it keeps one height in every state instead,
/// so that nothing moves when the place changes or a note comes.
///
/// While the list scrolls, it never gives room back while the pointer is on
/// the panel: a row would come in under the pointer. It opens to its full
/// height at once when the person switches to a speaker from the panel,
/// for what that brings (the line while the app connects, then the delay
/// controls or a note), so that the layout moves once, as the answer to the
/// click, and not again seconds later. The row clicked stays where it is,
/// or, where the part would cover it, is lifted just above it; what comes
/// under the pointer there doesn't take a click until the pointer moves
/// (the second click of a double-click lands on nothing).
#[derive(Clone, Debug, Default)]
pub(super) struct Zone {
    /// Its height in the last frame; 0 before it was drawn.
    held: f32,
    /// The person switched to a speaker from this panel, since the pointer
    /// came onto it.
    clicked: Option<Clicked>,
}

#[derive(Clone, Debug)]
pub(super) struct Clicked {
    place: Place,
    /// Where the pointer was at the click, until it moves.
    at: Option<Pos2>,
}

/// List order stays fixed while aiming. A row whose speaker disappeared
/// loses its switch command immediately.
#[derive(Clone, Debug, Default)]
struct HeldRows(Option<ListPart>);

impl HeldRows {
    fn follow(&mut self, now: &ListPart, aimed_at: bool, pressing: bool) {
        let Some(held) = self.0.as_mut().filter(|_| aimed_at) else {
            self.0 = Some(now.clone());
            return;
        };
        for old in &mut held.rows {
            match now.rows.iter().find(|row| row.place == old.place) {
                Some(row) if !pressing => *old = row.clone(),
                Some(row) if !row.grey => {}
                _ => {
                    old.command = None;
                    old.grey = true;
                    old.marked = false;
                }
            }
        }
        for old in &mut held.this_pc.outputs {
            if let Some(row) = now.this_pc.outputs.iter().find(|row| row.command == old.command) {
                if !pressing { *old = row.clone(); }
            } else {
                old.available = false;
                old.marked = false;
            }
        }
        if !pressing {
            let outputs = std::mem::take(&mut held.this_pc.outputs);
            held.this_pc = crate::model::panel::PcRow { outputs, ..now.this_pc.clone() };
            held.search.clone_from(&now.search);
        }
    }
}

fn pointer_holds(ui: &Ui, state: &PanelUi) -> bool {
    ui.input(|i| state.aimed_at(i.pointer.hover_pos()) ||
        (i.pointer.primary_down() || i.pointer.primary_released()) && state.aimed_at(i.pointer.press_origin()))
}

fn pointer(ui: &Ui) -> Option<Pos2> {
    ui.input(|i| i.pointer.hover_pos())
}

/// An action in reading order. Its rectangle is clipped to the visible list.
#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    pub rect: Rect,
    pub name: String,
    /// Disabled actions and the slider have no fixed command.
    pub command: Option<Command>,
    pub enabled: bool,
}
/// The commands, measured sections and visible hit targets of this frame.
pub struct Drawn {
    pub commands: Vec<Command>,
    pub natural_height: f32,
    /// Place, list, detail, notice line (nothing without one) and footer,
    /// in the coordinates of the window.
    pub parts: [Rect; 5],
    pub controls: Vec<Control>,
    pub(super) cancel_link_visible: bool,
}
pub(super) fn name(a: &Act) -> &str {
    a.spoken.as_deref().unwrap_or(&a.label)
}
impl Drawn {
    // Resolve the shortcut after pointer guards, once all visible links are known.
    pub(super) fn cancel_on_escape(&mut self, ui: &Ui) {
        if self.cancel_link_visible && ui.input_mut(|i| i.focused && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            && !self.commands.contains(&Command::CancelSwitch)
        {
            self.commands.push(Command::CancelSwitch);
        }
    }

    pub(super) fn record(
        &mut self,
        ui: &Ui,
        r: &Response,
        name: &str,
        enabled: bool,
        command: Option<&Command>,
    ) {
        if r.gained_focus() && !ui.clip_rect().contains_rect(r.rect) {
            r.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
        }
        let rect = r.rect.intersect(ui.clip_rect());
        if rect.is_positive() {
            self.controls.push(Control {
                rect,
                name: name.into(),
                enabled,
                command: command.filter(|_| enabled).cloned(),
            });
        }
        if enabled && r.clicked() {
            self.commands.extend(command.cloned());
        }
    }
    pub(super) fn button(&mut self, ui: &mut Ui, r: Rect, a: &Act, enabled: bool, small: bool) {
        let text_room = r.width();
        let r = ui.painter().round_rect_to_pixels(r);
        let mut b = Button::standard(&a.label)
            .target(&a.command)
            .width(r.width())
            .max_width(text_room)
            .enabled(enabled)
            .accessible_name(name(a));
        b = if small {
            b.small().grid_padding(INSET)
        } else {
            b.text_size(BODY).grid_padding(GUTTER)
        };
        let resp = inside(ui, r, |u| b.show(u));
        self.record(ui, &resp, name(a), enabled, Some(&a.command));
    }
    pub(super) fn icon(
        &mut self,
        ui: &mut Ui,
        resp: Response,
        a: &Act,
        glyph: Icon,
        side: f32,
        ink: Color32,
        t: &Theme,
    ) {
        let r = ui.painter().round_rect_to_pixels(resp.rect);
        resp.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, &a.label));
        let l = look_as_exact(ui, &resp, &a.label);
        if l.hovered || l.pressed {
            t.hover_plate(ui.painter(), r, ROUND, l.pressed);
        }
        let glyph_rect = square(r.center(), side);
        if glyph == Icon::Gear {
            Icon::paint_cog(
                ui.painter(),
                glyph_rect,
                if l.hovered || l.pressed { t.c.text } else { ink },
            );
        } else {
            glyph.paint(ui.painter(), glyph_rect, ink);
        }
        if l.focused {
            focus_ring(ui.painter(), r, ROUND, true, t);
        }
        self.record(ui, &resp, &a.label, true, Some(&a.command));
        resp.on_hover_text(&a.label);
    }
}
pub(super) fn hit(ui: &mut Ui, r: Rect, enabled: bool) -> Response {
    let id = ui.next_auto_id();
    ui.skip_ahead_auto_ids(1);
    ui.interact(
        r,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    )
}

/// The panel at full height and with its list scrolled down to its minimum.
pub fn heights(ui: &Ui, panel: &Panel, state: &PanelUi) -> (f32, f32) {
    let t = Theme::of(ui.ctx());
    let aimed_at = pointer_holds(ui, state);
    let hold = state.aim.clone().frame(ui, aimed_at);
    let (line, _) = state.notice.next(panel.notice.as_ref(), hold);
    let mut rows = state.rows.clone();
    rows.follow(&panel.list, hold, ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released()));
    let list = rows.0.as_ref().unwrap_or(&panel.list);
    let notice = line.as_ref().map(|n| notice::Layout::new(ui, n, &t));
    let plan = plan(ui, list, &about::Layout::new(ui, &panel.about, &t), notice.as_ref(), state, aimed_at, f32::INFINITY);
    (plan.natural, plan.minimum)
}

/// How the panel shares its height in a frame.
struct Plan {
    /// The part about the place, the list part, and whether the notice
    /// line shows.
    zone: f32,
    list: f32,
    notice: bool,
    /// The panel with every row, and with its list at the least it takes.
    natural: f32,
    minimum: f32,
}

/// Where every row fits in `max_height` with each part at its one height,
/// the panel is that tall. Otherwise it takes all of `max_height`: the part
/// about the place is as tall as it needs (see [`Zone`]); the notice line
/// shows where it leaves the list This PC and three rows, and otherwise
/// waits until there is room (a short window, a small display); the list
/// gets the rest in whole rows, and what is left over goes to the part
/// about the place.
fn plan(
    ui: &Ui,
    list: &ListPart,
    detail: &about::Layout<'_>,
    notice: Option<&notice::Layout<'_>>,
    state: &PanelUi,
    aimed_at: bool,
    max_height: f32,
) -> Plan {
    let full_list = list::height(ui, list);
    let line = notice.map_or(0.0, |n| n.height() + RULE);
    let natural = PLACE + detail.height() + line + FOOT + 3.0 * RULE + full_list;
    let busy = list.rows.iter().any(|r| r.state == crate::model::situation::RowState::Connecting);
    let clicked = aimed_at && state.zone.clicked.is_some();
    let wants = if busy || clicked { detail.height() } else { detail.content_height() };
    let need = if aimed_at { wants.max(state.zone.held) } else { wants };
    let bare = PLACE + need + FOOT + 3.0 * RULE;
    let warning = notice.is_some_and(|n| n.warning());
    let minimum = bare + full_list.min(list::least()) + if warning { line } else { 0.0 };
    if natural <= max_height + 0.5 {
        return Plan { zone: detail.height(), list: full_list, notice: notice.is_some(), natural, minimum };
    }
    let shows = warning || notice.is_some() && max_height - bare - line >= list::least_beside_a_notice().min(full_list);
    let fixed = bare + if shows { line } else { 0.0 };
    let room = (max_height - fixed).floor().max(list::least());
    let shown = list::fit(ui, list, room);
    Plan { zone: need + (room - shown).max(0.0), list: shown, notice: shows, natural, minimum }
}

/// Draw the same delay rows inside a page that already supplies the side margins.
pub(crate) fn page_delay(ui: &mut Ui, about: &crate::model::panel::About) -> Vec<Command> {
    let theme = Theme::of(ui.ctx());
    let layout = about::Layout::new(ui, about, &theme);
    let (inner, _) = ui.allocate_exact_size(vec2(ui.available_width(), layout.content_height()), Sense::hover());
    let mut out = Drawn { cancel_link_visible: false, commands: Vec::new(), controls: Vec::new(), parts: [Rect::NOTHING; 5], natural_height: inner.height() };
    layout.draw(ui, inner.expand2(vec2(LEFT, 0.0)), &theme, &mut out);
    out.commands
}

/// One scroll for the whole short window. Set the opening offset before
/// laying out its rows, so successive sizing passes reveal the same place.
pub(crate) fn page_scroll(ui: &Ui, panel: &Panel, state: &mut PanelUi, height: f32) -> egui::ScrollArea {
    let area = egui::ScrollArea::vertical().id_salt("whole-panel").max_height(height)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
    if !std::mem::take(&mut state.keyboard.reveal) { return area; }
    let (y, row_height) = list::selected_position(ui, &panel.list);
    let top = PLACE + RULE + TIGHT + y;
    let offset = if top + row_height <= height { 0.0 } else { top - (height - row_height).max(0.0) / 2.0 };
    area.vertical_scroll_offset(offset)
}

/// Draw at the cursor. Only the speaker list scrolls under a height limit:
/// where it scrolls, it shows whole rows, and what is left over goes to the
/// part about the place (see [`plan`]).
pub fn show(ui: &mut Ui, panel: &Panel, state: &mut PanelUi, max_height: f32) -> Drawn {
    let t = Theme::of(ui.ctx());
    let pointer = pointer(ui);
    let aimed_at = pointer_holds(ui, state);
    if !aimed_at {
        state.zone.clicked = None;
    }
    if let Some(c) = state.zone.clicked.as_mut() {
        // Once the pointer moves, what is under it takes clicks again.
        if c.at.zip(pointer).is_some_and(|(at, p)| at.distance(p) > 3.0) {
            c.at = None;
        }
    }
    let still = state.zone.clicked.as_ref().is_some_and(|c| c.at.is_some());
    let pressing = ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released());
    // Whether what is used in this frame is used with the pointer, and not
    // with a key or through Windows' accessibility interface.
    let by_pointer = ui.input(|i| i.pointer.any_click());
    let keep_press = aimed_at && pressing && state.notice.line.as_ref().is_some_and(|n|
        n.kind != crate::model::command::NoticeKind::Donation || Some(n) == panel.notice.as_ref());
    state.notice.pointer(pointer, aimed_at);
    let hold = state.aim.frame(ui, aimed_at);
    let previous_notice = (state.notice.line.clone(), state.notice.blank);
    if !keep_press {
        state.notice.follow(panel.notice.as_ref(), hold);
    }
    let refresh = aimed_at && !hold && state.rows.0.as_ref() != Some(&panel.list);
    state.rows.follow(&panel.list, hold, pressing);
    let list = state.rows.0.clone().unwrap_or_else(|| panel.list.clone());
    let detail = about::Layout::new(ui, &panel.about, &t);
    let line = state.notice.line.clone();
    let notice = line.as_ref().map(|n| notice::Layout::new(ui, n, &t));
    let plan = plan(ui, &list, &detail, notice.as_ref(), state, aimed_at, max_height);
    let notice = notice.filter(|_| plan.notice);
    // Where the part about the place grew, the list's lower edge moved up:
    // the row just clicked, or the place's, stays whole above it.
    let grew = if state.area.is_some() { plan.zone - state.zone.held } else { 0.0 };
    let keep = state
        .zone
        .clicked
        .as_ref()
        .map(|c| c.place.clone())
        .or_else(|| list.rows.iter().find(|r| r.marked).map(|r| r.place.clone()))
        .filter(|_| grew > 0.5)
        .map(|place| (place, grew));
    state.zone.held = plan.zone;
    // The list scrolls to the place when the panel opens, once its height
    // is known (a panel by the clock is first measured without a limit).
    let reveal = max_height.is_finite() && std::mem::take(&mut state.keyboard.reveal);
    let mut heights = vec![(0, PLACE), (1, plan.list), (2, plan.zone)];
    heights.extend(notice.as_ref().map(|n| (3, n.height())));
    heights.push((4, FOOT));
    let total: f32 = heights.iter().map(|(_, h)| h).sum::<f32>() + RULE * (heights.len() - 1) as f32;
    let (outer, _) = ui.allocate_exact_size(vec2(WIDTH, total), Sense::hover());
    state.area = Some(outer);
    let mut out = Drawn {
        commands: vec![],
        cancel_link_visible: false,
        natural_height: plan.natural,
        parts: [Rect::NOTHING; 5],
        controls: vec![],
    };
    let mut y = 0.0;
    let last = heights.len() - 1;
    for (n, (i, h)) in heights.into_iter().enumerate() {
        let r = rect(outer.min, 0.0, y, WIDTH, h);
        let mut part = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("flyout", i))
                .max_rect(r)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        let (r, _) = part.allocate_exact_size(r.size(), Sense::hover());
        out.parts[i] = r;
        let mut corners = egui::Rounding::ZERO;
        if n == 0 {
            corners.nw = GAP;
            corners.ne = GAP;
        }
        if n == last {
            corners.sw = GAP;
            corners.se = GAP;
        }
        part.painter().rect_filled(
            part.painter().round_rect_to_pixels(r),
            corners,
            if i < 2 { t.c.surface } else { t.c.chrome },
        );
        match i {
            0 => place::draw(&mut part, r, &panel.place, state, &t, &mut out),
            1 => list::draw(&mut part, r, &list, state, reveal, keep.as_ref(), &t, &mut out),
            2 => {
                let before = out.commands.len();
                detail.draw(&mut part, r, &t, &mut out);
                if still && by_pointer {
                    out.commands.truncate(before);
                }
            }
            3 => {
                if let Some(n) = notice.as_ref().filter(|_| !state.notice.blank) {
                    let before = out.commands.len();
                    n.draw(&mut part, r, &t, &mut out);
                    if state.notice.clicked_at.is_some() && by_pointer {
                        out.commands.truncate(before);
                    }
                    if line.as_ref() != panel.notice.as_ref() {
                        // The line shown is no longer the model's (a press
                        // held it): only what names its own target is sent.
                        let mut stale = out.commands.split_off(before);
                        stale.retain(|c| matches!(c, Command::HideUpdate(_) | Command::Listening { .. } | Command::Open(_)));
                        out.commands.extend(stale);
                    }
                    let close = line.as_ref().and_then(|l| l.close.as_ref()).map(|a| &a.command);
                    let sent = &out.commands[before..];
                    if sent.iter().any(|c| Some(c) == close || matches!(c, Command::HideUpdate(_))) {
                        state.notice.closed();
                    } else if !sent.is_empty() {
                        state.notice.clicked(pointer.filter(|_| by_pointer));
                    }
                }
            }
            _ => links::footer(&mut part, r, &panel.links, &t, &mut out),
        }
        y += h;
        if n < last {
            ui.painter().rect_filled(
                ui.painter()
                    .round_rect_to_pixels(rect(outer.min, 0.0, y, WIDTH, RULE)),
                0.0,
                t.c.divider,
            );
            y += RULE;
        }
    }
    let notice_changed = aimed_at && (!hold || state.notice.answering)
        && previous_notice != (state.notice.line.clone(), state.notice.blank);
    state.aim.finish(ui, &mut out, refresh, notice_changed);
    out.cancel_on_escape(ui);
    for c in &out.commands {
        let to = match c {
            Command::Switch { place: p @ (Place::Speaker(_) | Place::MusicAssistant), .. } => Some(p.clone()),
            Command::TryAgain(id) => Some(Place::of_speaker(id)),
            _ => None,
        };
        if let Some(to) = to {
            state.switched(to, pointer);
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{model::samples, ui::{preview, theme::Mode}};

    fn frames(ctx: &egui::Context) -> impl FnMut(&Panel, Vec<egui::Event>) -> Drawn + '_ {
        let mut state = PanelUi::default();
        let mut time = 0.0;
        move |panel, events| {
            time += 0.05;
            let mut input = preview::input(vec2(WIDTH, 900.0), 1.0, time);
            input.events = events;
            let mut drawn = None;
            let mut commands = Vec::new();
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    let mut out = show(ui, panel, &mut state, 900.0);
                    commands.append(&mut out.commands);
                    drawn = Some(out);
                });
            });
            let mut out = drawn.unwrap();
            out.commands = commands;
            out
        }
    }

    /// Press the named control, publish the next panel while the button is
    /// down, then release at the same point. Keep commands from every frame.
    pub(crate) fn click_across_update(before: &Panel, control: &str, update: impl FnOnce() -> Panel) -> Vec<Command> {
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let mut draw = frames(&ctx);
        let pos = draw(before, vec![]).controls.iter().find(|c| c.name == control && c.enabled).unwrap().rect.center();
        let button = |pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        };
        draw(before, vec![egui::Event::PointerMoved(pos)]);
        let mut commands = draw(before, vec![button(true)]).commands;
        let after = update();
        commands.extend(draw(&after, vec![]).commands);
        commands.extend(draw(&after, vec![button(false)]).commands);
        commands
    }

    // Keep the same panel and pointer history across frames, just as the window does.
    fn painted_panel(height: f32) -> impl FnMut(&Panel, Vec<egui::Event>) -> (Drawn, Vec<egui::epaint::TextShape>) {
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let mut state = PanelUi::default();
        let mut time = 0.0;
        move |panel, events| {
            time += 0.05;
            let mut input = preview::input(vec2(WIDTH, height), 1.25, time);
            input.events = events;
            let mut drawn = None;
            let mut commands = Vec::new();
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    let mut d = show(ui, panel, &mut state, height);
                    commands.append(&mut d.commands);
                    drawn = Some(d);
                });
            });
            let labels = out.shapes.into_iter().filter_map(|s| match s.shape {
                egui::Shape::Text(t) if s.clip_rect.contains(t.pos + t.galley.size() / 2.0) => Some(t),
                _ => None,
            }).collect();
            let mut drawn = drawn.unwrap();
            drawn.commands = commands;
            (drawn, labels)
        }
    }

    #[test]
    fn room_seven_stays_under_the_pointer_while_it_connects() {
        let panel = crate::model::panel::panel(&samples::named("thirty-speakers"));
        let connecting = crate::model::panel::panel(&samples::named("thirty-speakers-connecting-room-7"));
        let room = panel.list.rows.iter().find(|r| r.name == "Room 7").unwrap();
        let mut frame = painted_panel(540.0);
        let (before, _) = frame(&panel, vec![]);
        let row = before.controls.iter().find(|c| c.name == room.spoken).unwrap().rect;
        assert!(before.parts[1].contains_rect(row));
        let pos = row.center();
        let press = |pressed| egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        };
        frame(&panel, vec![egui::Event::PointerMoved(pos)]);
        frame(&panel, vec![press(true)]);
        assert_eq!(frame(&panel, vec![press(false)]).0.commands, [room.command.clone().unwrap()]);
        let spoken = &connecting.list.rows.iter().find(|r| r.place == room.place).unwrap().spoken;
        let (after, _) = frame(&connecting, vec![]);
        let row = after.controls.iter().find(|c| &c.name == spoken).unwrap().rect;
        assert!(row.contains(pos), "Room 7 moved from pointer y={:.0} to row centre y={:.0}", pos.y, row.center().y);
    }

    /// The panel at `height` in `mode`, once it has settled: what was drawn,
    /// and the list's scroll bar where it has one (the one filled shape in
    /// the list's outer gutter) with its colour.
    fn list_scroll_bar(panel: &Panel, height: f32, mode: Mode, scale: f32) -> (Drawn, Option<(Rect, Color32)>) {
        fn rects(shape: &egui::Shape, out: &mut Vec<(Rect, Color32)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| rects(s, out)),
                egui::Shape::Rect(r) => out.push((r.rect, r.fill)),
                _ => {}
            }
        }
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, mode);
        let mut state = PanelUi::default();
        let mut last = None;
        for pass in 0..3 {
            let mut drawn = None;
            let out = ctx.run(preview::input(vec2(WIDTH, height), scale, f64::from(pass) * 0.05), |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| drawn = Some(show(ui, panel, &mut state, height)));
            });
            let drawn = drawn.unwrap();
            let list = drawn.parts[1];
            let gutter = Rect::from_min_max(egui::pos2(list.right() - GAP, list.top()), list.max).expand(0.5);
            let mut filled = Vec::new();
            for s in &out.shapes { rects(&s.shape, &mut filled); }
            let bar = filled.into_iter().find(|(r, fill)| fill.a() > 0 && gutter.contains_rect(*r));
            last = Some((drawn, bar));
        }
        last.unwrap()
    }

    // The check asked for words that tell twelve speakers from thirty. The
    // rule is that the list shows that it scrolls, by its scroll bar: this
    // is that.
    #[test]
    fn a_short_list_view_distinguishes_twelve_speakers_from_thirty_by_its_scroll_bar() {
        let view = |sample| {
            let panel = crate::model::panel::panel(&samples::named(sample));
            let (drawn, bar) = list_scroll_bar(&panel, 532.0, Mode::Light, 1.25);
            let visible_rooms = panel.list.rows.iter().filter(|r| drawn.controls.iter().any(|c|
                c.name == r.spoken && drawn.parts[1].contains_rect(c.rect) && c.rect.height() > 30.0)).count();
            (visible_rooms, bar.unwrap_or_else(|| panic!("{sample}: the list shows no scroll bar")).0.height())
        };
        let (first, twelve) = view("twelve-speakers");
        let (second, thirty) = view("thirty-speakers");
        assert!(first < 12 && second < 30);
        assert!(twelve > thirty * 1.5, "{first} of 12 and {second} of 30 speakers show the same scroll bar: {twelve} and {thirty} points long");
    }

    /// The rule: a list that holds more rows than fit shows that it
    /// scrolls, by the scroll bar in its outer gutter: in each theme, at
    /// each height and scale, in a colour that isn't the list's own, and as
    /// long as the share of the rows in view. A list that fits has none.
    /// Every speaker has its row, in the order the app lists them: none is
    /// folded away.
    #[test]
    fn a_list_with_more_rows_than_fit_shows_its_scroll_bar_and_keeps_every_row() {
        for mode in [Mode::Light, Mode::Dark, Mode::Contrast(preview::CONTRAST)] {
            let surface = Theme::new(mode).c.surface;
            for (sample, height, scrolls) in [
                ("six-speakers", 900.0, false), ("kitchen-playing", 900.0, false), ("twelve-speakers", 1000.0, false),
                ("twelve-speakers", 532.0, true), ("twelve-speakers-on-office", 532.0, true), ("many-speakers", 640.0, true),
                ("many-speakers-far", 640.0, true), ("thirty-speakers", 900.0, true), ("thirty-speakers", 532.0, true),
                ("thirty-speakers-on-room-15", 532.0, true), ("thirty-speakers-notice", 532.0, true), ("thirty-speakers", 300.0, true),
            ] {
                let scene = samples::named(sample);
                let panel = crate::model::panel::panel(&scene);
                let listed: Vec<_> = panel.list.rows.iter().map(|r| r.place.clone()).collect();
                let every: Vec<_> = scene.ordered_speakers().into_iter().map(|s| Place::of_speaker(&s.id)).collect();
                assert_eq!(listed, every, "{sample}: a speaker has no row, or the rows are out of their order");
                for scale in [1.0, 1.25, 2.0] {
                    let what = format!("{sample} at {height} points, scale {scale}, {mode:?}");
                    let (drawn, bar) = list_scroll_bar(&panel, height, mode, scale);
                    let list = drawn.parts[1];
                    let rows_in_view = panel.list.rows.iter().filter(|r| drawn.controls.iter().any(|c| c.name == r.spoken && list.contains_rect(c.rect))).count();
                    assert_eq!(rows_in_view < panel.list.rows.len(), scrolls, "{what}: {rows_in_view} rows in view");
                    assert_eq!(bar.is_some(), scrolls, "{what}: {bar:?}");
                    let Some((bar, colour)) = bar else { continue };
                    assert!(colour != surface && bar.width() >= BAR - 0.5, "{what}: {bar:?} in {colour:?}");
                    // As long as the share of the rows in view (the row of
                    // this PC and its outputs stays above the rows that scroll).
                    let share = rows_in_view as f32 / panel.list.rows.len() as f32;
                    let scrolled = list.height() - ROW - 2.0 * TIGHT;
                    assert!(bar.height() < scrolled && (bar.height() / scrolled - share).abs() < 0.12, "{what}: {bar:?} for {rows_in_view} of {} rows", panel.list.rows.len());
                }
            }
        }
    }

    #[test]
    fn muting_a_speaker_never_mutes_the_pc_after_fallback() {
        let panel = crate::model::panel::panel(&samples::named("kitchen-playing"));
        let owner = VolumeOwner::Speaker(samples::kitchen());
        assert_eq!(click_across_update(&panel, "Mute Kitchen", || panel.clone()),
            [Command::SetMuted { owner, muted: true }]);
        let commands = click_across_update(&panel, "Mute Kitchen", || {
            crate::model::panel::panel(&samples::named("pc-kitchen-stopped-responding"))
        });
        assert!(!commands.iter().any(|c| matches!(c, Command::SetMuted { owner: VolumeOwner::PcOutput(_), .. })),
            "Mute Kitchen retargeted after fallback: {commands:?}");
    }

    #[test]
    fn a_mute_press_requires_the_same_output_and_an_answer_the_same_question() {
        let mut p = crate::model::panel::panel(&samples::named("kitchen-playing"));
        let owners = [VolumeOwner::Speaker(samples::kitchen()), VolumeOwner::Speaker(crate::model::SpeakerId::new("bedroom")),
            VolumeOwner::PcOutput(crate::model::PcOutputId::new("speakers")), VolumeOwner::PcOutput(crate::model::PcOutputId::new("headphones")),
            VolumeOwner::MusicAssistant];
        for (i, owner) in owners.iter().enumerate() {
            p.place.volume.as_mut().unwrap().owner = Some(owner.clone());
            let mut next = p.clone();
            next.place.volume.as_mut().unwrap().owner = Some(owners[(i + 1) % owners.len()].clone());
            assert!(click_across_update(&p, "Mute Kitchen", || next).is_empty(), "{owner:?}");
            assert_eq!(click_across_update(&p, "Mute Kitchen", || p.clone()), [Command::SetMuted { owner: owner.clone(), muted: true }]);
        }
        for sample in ["question", "pc-welcome-busy", "pc-welcome-confirm-switch"] {
            let mut scene = samples::named(sample);
            let before = crate::model::panel::panel(&scene);
            let crate::model::panel::About::Question(q) = &before.about else { panic!("{sample}") };
            scene.situation.confirm_in_panel.as_mut().unwrap().seq += 1;
            for answer in [&q.yes, &q.no] {
                assert!(click_across_update(&before, &answer.label, || crate::model::panel::panel(&scene)).is_empty());
                assert_eq!(click_across_update(&before, &answer.label, || before.clone()), [answer.command.clone()]);
            }
        }
    }

    #[test]
    fn consecutive_down_presses_keep_adjusting_the_speaker_volume() {
        let panel = crate::model::panel::panel(&samples::named("kitchen-playing"));
        let volume = panel.place.volume.as_ref().unwrap();
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let mut draw = frames(&ctx);
        let key = |key| [true, false].map(|pressed| egui::Event::Key {
            key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
        }).to_vec();
        draw(&panel, vec![]);
        for _ in 0..2 {
            draw(&panel, key(egui::Key::Tab));
            draw(&panel, vec![]);
        }
        for step in 1..=2 {
            let commands = draw(&panel, key(egui::Key::ArrowDown)).commands;
            let after = draw(&panel, vec![]);
            let focused = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id));
            let name = focused.and_then(|r| after.controls.iter().find(|c| c.rect == r.rect)).map(|c| c.name.as_str());
            let level = volume.level - step;
            assert_eq!(commands, [Command::SetVolume { owner: volume.owner.clone().unwrap(), level }],
                "Down press {step} should set Kitchen volume to {level}, got {commands:?} with focus on {name:?}");
        }
    }

    #[test]
    fn a_donation_waiting_under_the_pointer_does_not_use_its_month() {
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let due = crate::model::panel::panel(&samples::named("notice-donation"));
        let mut before = due.clone();
        before.notice = None;
        let mut state = PanelUi::default();
        for (i, (panel, event, displayed)) in [
            (&before, None, false),
            (&before, Some(egui::Event::PointerMoved(egui::pos2(20.0, 20.0))), false),
            (&due, None, false),
            (&due, Some(egui::Event::PointerGone), true),
            (&due, None, false),
        ].into_iter().enumerate() {
            let mut input = preview::input(vec2(WIDTH, 1500.0), 1.0, i as f64 * 0.1);
            input.events.extend(event);
            let mut commands = Vec::new();
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    let mut out = show(ui, panel, &mut state, 1500.0);
                    state.report_donation(ui, &mut out);
                    commands.extend(out.commands);
                });
            });
            assert_eq!(commands.contains(&Command::DonationShown), displayed, "frame {i}");
        }
    }
}
