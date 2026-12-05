use super::{
    grid::*,
    links::{draw_link, link},
    panel::{Drawn, PanelUi},
};
use crate::{
    model::{
        panel::{Act, ListPart, Mark, OutputRow, PcRow, Row, RowIcon},
        Command,
    },
    ui::{
        icon::Icon,
        look::look_as,
        theme::{focus_ring, Theme},
    },
};
use egui::{vec2, Id, Key, Pos2, Rect, Response, Sense, Ui, WidgetInfo, WidgetType};

pub(super) fn height(ui: &Ui, list: &ListPart) -> f32 {
    2.0 * TIGHT + ROW + under_pc(ui, list).sum::<f32>()
}

/// The heights of what scrolls under This PC's row, in order.
fn under_pc<'a>(ui: &'a Ui, list: &'a ListPart) -> impl Iterator<Item = f32> + 'a {
    let outputs = list.this_pc.outputs.iter().map(|_| SHORT_ROW);
    let rows = list.rows.iter().map(|row| Entry::Speaker(row).height(ui));
    outputs.chain(rows).chain(list.search.iter().map(|_| SHORT_ROW))
}

pub(super) fn selected_position(ui: &Ui, list: &ListPart) -> (f32, f32) {
    let Some(index) = list.rows.iter().position(|r| r.marked) else { return (0.0, ROW) };
    (ROW + under_pc(ui, list).take(list.this_pc.outputs.len() + index).sum::<f32>(),
        Entry::Speaker(&list.rows[index]).height(ui))
}

/// The least the list part takes where it scrolls: This PC and two rows
/// and a half under it.
pub(super) fn least() -> f32 {
    ROW + MIN_SCROLL + 2.0 * TIGHT
}

/// The least the list part keeps beside the notice line: This PC and three
/// rows. Where that doesn't fit, the notice line waits.
pub(super) fn least_beside_a_notice() -> f32 {
    2.0 * TIGHT + 4.0 * ROW
}

/// The list part's height in `room`: all of it where it fits; otherwise
/// This PC and as many whole rows under it as fit, so that where the list
/// scrolls it opens on no row cut in half.
pub(super) fn fit(ui: &Ui, list: &ListPart, room: f32) -> f32 {
    let full = height(ui, list);
    if full <= room {
        return full;
    }
    let pinned = 2.0 * TIGHT + ROW;
    let heights: Vec<_> = under_pc(ui, list).collect();
    let selected = list.rows.iter().position(|r| r.marked).map(|i| i + list.this_pc.outputs.len());
    let start = opening_row(&heights, selected, room - pinned);
    let mut used = pinned;
    for h in &heights[start..] {
        if used + h > room { break; }
        used += h;
    }
    used
}
fn icon(kind: RowIcon) -> Icon {
    match kind {
        RowIcon::Pc => Icon::Laptop,
        RowIcon::Headphones => Icon::Headphones,
        RowIcon::Display => Icon::Monitor,
        RowIcon::Speaker => Icon::Speaker,
        RowIcon::Group => Icon::Group,
        RowIcon::HomePodPair => Icon::Pair,
        RowIcon::Tv => Icon::Tv,
        RowIcon::MusicAssistant => Icon::Hub,
    }
}
/// The list always has a This PC row. Checked PC outputs aren't places.
#[derive(Clone, Copy)]
enum Entry<'a> {
    Pc(&'a PcRow),
    Output(&'a OutputRow),
    Speaker(&'a Row),
}

impl Entry<'_> {
    fn id(self, list: Id) -> Id {
        match self {
            Self::Pc(_) => list.with("pc"),
            Self::Speaker(r) => list.with(("speaker", &r.place)),
            Self::Output(o) => match &o.command {
                Command::SwitchOutput(id) => list.with(("output", id)),
                _ => list.with(("output", &o.name)),
            },
        }
    }
    fn name(&self) -> &str {
        match self {
            Self::Pc(r) => &r.name,
            Self::Output(r) => &r.name,
            Self::Speaker(r) => &r.name,
        }
    }
    fn height(&self, ui: &Ui) -> f32 {
        match self {
            Self::Output(_) => SHORT_ROW,
            Self::Speaker(r) => PlaceRow::from(*r).height(ui),
            _ => ROW,
        }
    }
    fn marked(&self) -> bool {
        match self {
            Self::Pc(r) => r.marked,
            Self::Speaker(r) => r.marked,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Keyboard {
    last: Option<Id>,
    focus_place: bool,
    /// Scroll the list to the place's row.
    pub(super) reveal: bool,
    prefix: String,
    /// How far the rows under This PC were scrolled in the last frame.
    offset: f32,
}
impl Default for Keyboard {
    fn default() -> Self {
        Self { last: None, focus_place: false, reveal: true, prefix: String::new(), offset: 0.0 }
    }
}

impl Keyboard {
    pub(super) fn focus_place(&mut self) {
        self.focus_place = true;
        self.reveal = true;
        self.prefix.clear();
    }

    fn tab_row(&mut self, ui: &Ui, entries: &[Entry<'_>]) -> Id {
        let list = ui.id();
        let marked = entries
            .iter()
            .find(|r| r.marked())
            .unwrap_or(&entries[0])
            .id(list);
        // Roving Tab focus normally makes only one row focusable. A direct
        // assistive focus request makes its destination that row for this pass.
        if let Some(id) = ui.input(|i| entries.iter().map(|e| e.id(list))
            .find(|&id| i.accesskit_action_requests(id, egui::accesskit::Action::Focus).next().is_some())) {
            self.focus_place = false;
            self.last = Some(id);
            ui.memory_mut(|m| m.request_focus(id));
            return id;
        }
        if std::mem::take(&mut self.focus_place) {
            self.last = Some(marked);
            ui.memory_mut(|m| m.request_focus(marked));
        }
        let focused = ui.memory(|m| m.focused());
        let Some(i) = entries.iter().position(|r| Some(r.id(list)) == focused) else {
            self.prefix.clear();
            return self
                .last
                .filter(|id| entries.iter().any(|r| r.id(list) == *id))
                .unwrap_or(marked);
        };
        let mut to = i;
        ui.input_mut(|input| {
            let mut consume_space = false;
            let space_text = input.events.iter().any(|e| matches!(e, egui::Event::Text(s) if s.contains(' ')));
            for event in &input.events {
                let text = match event {
                    egui::Event::Key { key: Key::Space, pressed: true, .. } if !space_text => " ",
                    egui::Event::Text(text) => text.as_str(),
                    egui::Event::Key { key, pressed: true, .. } => {
                        // A pause is still part of the same name. Only an explicit
                        // navigation or activation starts a fresh prefix.
                        if matches!(key, Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End | Key::Enter | Key::Tab | Key::Escape) {
                            self.prefix.clear();
                        }
                        match key {
                            Key::ArrowUp => to = to.saturating_sub(1),
                            Key::ArrowDown => to = (to + 1).min(entries.len() - 1),
                            Key::Home => to = 0,
                            Key::End => to = entries.len() - 1,
                            _ => {}
                        }
                        continue;
                    }
                    _ => continue,
                };
                for ch in text.chars().filter(|ch| !ch.is_control()) {
                    if ch == ' ' {
                        if self.prefix.is_empty() { continue; }
                        consume_space = true;
                    }
                    let letter = ch.to_lowercase().to_string();
                    if self.prefix == letter { self.prefix.clear(); }
                    let start = to + usize::from(self.prefix.is_empty());
                    self.prefix.push_str(&letter);
                    if let Some(j) = (start..start + entries.len()).map(|j| j % entries.len())
                        .find(|&j| entries[j].name().to_lowercase().starts_with(&self.prefix)) {
                        to = j;
                    }
                }
            }
            if consume_space { input.consume_key(egui::Modifiers::NONE, Key::Space); }
        });
        let id = entries[to].id(list);
        if i != to {
            ui.memory_mut(|m| m.request_focus(id));
        }
        self.last = Some(id);
        id
    }
}

#[derive(Clone, Copy)]
struct RowFocus {
    id: Id,
    tab: bool,
}
impl RowFocus {
    fn hit(self, ui: &Ui, r: Rect, click: bool) -> Response {
        let resp = ui.interact(
            r,
            self.id,
            Sense {
                click,
                drag: false,
                focusable: self.tab,
            },
        );
        // Narrator can move focus directly to any row in this roving-tab list.
        ui.ctx().accesskit_node_builder(resp.id, |node| node.add_action(egui::accesskit::Action::Focus));
        if resp.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    resp.id,
                    egui::EventFilter {
                        vertical_arrows: true,
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                )
            });
            // egui installs the filter once the widget had focus on the previous pass.
            if resp.gained_focus() {
                ui.ctx()
                    .request_discard("install the row's arrow-key filter");
            }
        }
        resp
    }
    fn action(self, ui: &Ui, r: Rect, suffix: &str) -> Response {
        ui.interact(
            r,
            self.id.with(suffix),
            Sense {
                focusable: self.tab,
                ..Sense::click()
            },
        )
    }
}

struct Item<'a> {
    label: &'a str,
    spoken: &'a str,
    tooltip: Option<&'a str>,
    marked: bool,
    command: Option<&'a Command>,
}
impl Item<'_> {
    fn plate(&self, ui: &mut Ui, r: Rect, focus: RowFocus, t: &Theme, out: &mut Drawn) -> Response {
        let active = self.command.is_some();
        let resp = focus.hit(ui, r, active);
        resp.widget_info(|| {
            WidgetInfo::selected(
                WidgetType::SelectableLabel,
                active || self.marked,
                self.marked,
                self.spoken,
            )
        });
        let l = look_as(ui, &resp, self.spoken);
        let r = ui.painter().round_rect_to_pixels(r);
        if self.marked {
            ui.painter().rect_filled(r, ROUND, t.c.selected);
        }
        if (active || self.marked) && l.hovered {
            t.hover_plate(ui.painter(), r, ROUND, active && l.pressed);
        }
        if self.marked {
            ui.painter().rect_filled(
                ui.painter().round_rect_to_pixels(Rect::from_min_size(
                    egui::pos2(r.left(), r.center().y - RADIO / 2.0),
                    vec2(BAR, RADIO),
                )),
                BAR / 2.0,
                t.c.accent,
            );
        }
        if l.focused {
            focus_ring(ui.painter(), r, ROUND, false, t);
        }
        out.record(ui, &resp, self.spoken, active, self.command);
        resp
    }
}
struct PlaceRow<'a> {
    item: Item<'a>,
    kind: RowIcon,
    grey: bool,
    text: Option<&'a str>,
    mark: Option<Mark>,
    link: Option<&'a Act>,
    action: Option<(&'a Act, Icon)>,
}
impl<'a> From<&'a Row> for PlaceRow<'a> {
    fn from(r: &'a Row) -> Self {
        Self {
            item: Item {
                label: &r.name,
                spoken: &r.spoken,
                tooltip: r.tooltip.as_deref(),
                marked: r.marked,
                command: r.command.as_ref(),
            },
            kind: r.icon,
            grey: r.grey,
            text: r.text.as_deref(),
            mark: r.mark,
            link: r.link.as_ref(),
            action: Some((&r.gear, Icon::Gear)),
        }
    }
}
impl<'a> From<&'a PcRow> for PlaceRow<'a> {
    fn from(r: &'a PcRow) -> Self {
        Self {
            item: Item {
                label: &r.name,
                spoken: &r.spoken,
                tooltip: r.tooltip.as_deref(),
                marked: r.marked,
                command: r.command.as_ref(),
            },
            kind: RowIcon::Pc,
            grey: !r.marked && r.command.is_none(),
            text: (!r.marked || r.outputs.is_empty()).then_some(&r.output),
            mark: None,
            link: None,
            action: None,
        }
    }
}
fn plate(origin: Pos2, h: f32) -> Rect {
    rect(origin, INSET, NEAR, EDGE - INSET, h - 2.0 * NEAR)
}
impl PlaceRow<'_> {
    fn height(&self, ui: &Ui) -> f32 {
        if self.text.is_none() || matches!(self.kind, RowIcon::Pc | RowIcon::Display | RowIcon::Headphones) {
            return ROW;
        }
        let t = Theme::of(ui.ctx());
        let status = self.text.map_or(0.0, |s| width(ui, s, t.font(CAPTION)))
            + self.mark.map_or(0.0, |_| MARK + TIGHT)
            + self.link.map_or(0.0, |a| width(ui, &a.label, t.font(CAPTION)) + TIGHT);
        let font = if self.item.marked { t.strong(BODY) } else { t.font(BODY) };
        if width(ui, self.item.label, font) > END - TEXT - status - GUTTER {
            crate::ui::theme::space::ROW_HEIGHT
        } else { ROW }
    }

    fn draw(self, ui: &mut Ui, origin: Pos2, focus: RowFocus, t: &Theme, out: &mut Drawn) {
        let h = self.height(ui);
        let row = self.item.plate(ui, plate(origin, h), focus, t, out);
        let cy = h / 2.0;
        icon(self.kind).paint_flyout(
            ui.painter(),
            square(origin + vec2(ICON, cy), GLYPH),
            if self.grey {
                t.c.text_disabled
            } else {
                t.c.text
            },
        );
        let link_w = self
            .link
            .map_or(0.0, |a| width(ui, &a.label, t.font(CAPTION)));
        let mark_w = self.mark.map_or(0.0, |_| {
            MARK + if self.text.is_some() || self.link.is_some() {
                TIGHT
            } else {
                0.0
            }
        });
        let stacked = h > ROW;
        let text_end = END
            - link_w
            - if self.link.is_some() && self.text.is_some() {
                TIGHT
            } else {
                0.0
            };
        let text = self.text.map(|s| {
            one(
                ui,
                job(s, t.font(CAPTION), t.c.text_secondary),
                text_end - TEXT - if stacked { mark_w } else { NAME_MIN + GUTTER + mark_w },
            )
        });
        let text_w = text.as_ref().map_or(0.0, |g| g.size().x.ceil());
        let state_start = if stacked { TEXT } else { text_end - text_w - mark_w };
        let status_y = if stacked { cy + 10.0 } else { cy };
        let name_end = if !stacked && state_start < END {
            state_start - GUTTER
        } else {
            // Without status text, the name can use the space up to the gear slot.
            ACTION - HIT / 2.0
        };
        let name_box = line(origin, TEXT, name_end, if stacked { cy - 10.0 } else { cy }, BODY_LINE);
        let font = if self.item.marked { t.strong(BODY) } else { t.font(BODY) };
        let color = if self.grey && t.mode.contrast().is_some() { t.c.text_disabled } else if self.grey { t.c.text_secondary } else { t.c.text };
        let name = speaker_name(ui, self.item.label, font, color, name_box.width());
        if let Some(tip) = self.item.tooltip {
            row.on_hover_text(tip);
        } else if name.text() != self.item.label {
            row.on_hover_text(self.item.label);
        }
        paint(ui, name_box, name);
        if let Some(m) = self.mark {
            mark(ui, m, origin + vec2(state_start + MARK / 2.0, status_y), MARK, t);
        }
        if let Some(g) = text {
            paint(
                ui,
                line(origin, state_start + mark_w, state_start + mark_w + text_w, status_y, CAP_LINE),
                g,
            );
        }
        if let Some(a) = self.link {
            let x = if stacked { state_start + mark_w + text_w + TIGHT } else { END - link_w };
            let words = line(origin, x, x + link_w, status_y, LINK_HIT);
            draw_link(
                ui,
                focus.action(ui, words, "link"),
                words,
                a,
                CAPTION,
                t,
                out,
            );
        }
        if let Some((a, glyph)) = self.action {
            let gear = glyph == Icon::Gear;
            out.icon(
                ui,
                focus.action(ui, square(origin + vec2(ACTION, cy), HIT), "action"),
                a,
                glyph,
                if gear { GEAR } else { MARK },
                t.c.text_secondary,
                t,
            );
        }
    }
}
fn rows(
    ui: &mut Ui,
    origin: Pos2,
    entries: &[Entry<'_>],
    list_id: Id,
    tab: Id,
    search: Option<&crate::model::panel::SearchLine>,
    t: &Theme,
    out: &mut Drawn,
) {
    let heights: Vec<_> = entries.iter().map(|e| e.height(ui)).collect();
    let mut y = origin.y;
    // Stable row IDs also distinguish two gears with the same spoken name.
    let mut next = |h: f32, draw: &mut dyn FnMut(&mut Ui, Pos2)| {
        let o = egui::pos2(origin.x, y.round());
        let r = Rect::from_min_size(o, vec2(WIDTH, h));
        let mut u = ui.new_child(egui::UiBuilder::new().max_rect(r));
        // Register offscreen actions too: Tab can focus one and scroll it into view.
        draw(&mut u, o);
        y += h;
    };
    for (entry, height) in entries.iter().zip(heights) {
        let id = entry.id(list_id);
        let focus = RowFocus { id, tab: id == tab };
        match entry {
            Entry::Pc(_) => unreachable!("This PC is pinned above the scroll area"),
            Entry::Speaker(row) => next(height, &mut |u, o| {
                PlaceRow::from(*row).draw(u, o, focus, t, out)
            }),
            Entry::Output(row) => next(SHORT_ROW, &mut |ui, o| {
                let r = plate(o, SHORT_ROW);
                let resp = focus.hit(ui, r, row.available);
                resp.widget_info(|| {
                    WidgetInfo::selected(WidgetType::SelectableLabel, row.available, row.marked, &row.spoken)
                });
                let l = look_as(ui, &resp, &row.spoken);
                let r = ui.painter().round_rect_to_pixels(r);
                if l.hovered {
                    t.hover_plate(ui.painter(), r, ROUND, l.pressed);
                }
                if l.focused {
                    focus_ring(ui.painter(), r, ROUND, false, t);
                }
                if row.marked {
                    Icon::Check.paint(
                        ui.painter(),
                        square(o + vec2(ICON, SHORT_ROW / 2.0), MARK),
                        t.c.accent,
                    );
                }
                label(
                    ui,
                    line(o, TEXT, RIGHT, SHORT_ROW / 2.0, SMALL_LINE),
                    &row.name,
                    t.font(SMALL),
                    t.c.text,
                );
                out.record(ui, &resp, &row.spoken, row.available, Some(&row.command));
                resp.on_hover_text(&row.tooltip);
            }),
        }
    }
    if let Some(s) = search {
        next(SHORT_ROW, &mut |u, o| {
            search_line(u, o, s, t, out);
        });
    }
}
fn search_line(u: &mut Ui, o: Pos2, s: &crate::model::panel::SearchLine, t: &Theme, out: &mut Drawn) {
    let cy = SHORT_ROW / 2.0;
    if s.spinner {
        spinner(u, o + vec2(ICON, cy), t.c.accent);
    }
    let w = s
        .link
        .as_ref()
        .map_or(0.0, |a| width(u, &a.label, t.font(CAPTION)) + TIGHT);
    let used = label(
        u,
        line(o, TEXT, RIGHT - w, cy, CAP_LINE),
        &s.text,
        t.font(CAPTION),
        t.c.text_secondary,
    );
    if let Some(a) = &s.link {
        let x = TEXT + used + TIGHT;
        link(
            u,
            line(o, x, x + w - TIGHT, cy, LINK_HIT),
            0.0,
            a,
            CAPTION,
            t,
            out,
        );
    }
}

/// The welcome page has the panel's rows and keyboard navigation, with
/// each available row acting as a chime button.
#[derive(Default)]
pub(crate) struct ChimePicker {
    keyboard: Keyboard,
    held: Vec<Row>,
    search: Option<crate::model::panel::SearchLine>,
    aim: super::panel::Aim,
    area: Option<Rect>,
}

impl ChimePicker {
    pub(crate) fn is_empty(&self) -> bool { self.held.is_empty() }

    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        snap: &crate::model::Snapshot,
        intro: impl FnOnce(&mut Ui, Option<&str>),
        mut question: impl FnMut(&mut Ui, &crate::model::SpeakerId) -> Option<Command>,
    ) -> Vec<Command> {
        use crate::model::command::FirstRunAction;
        let scene = &snap.scene;
        let theme = Theme::of(ui.ctx());
        let mut rows = snap.panel.list.rows.clone();
        for row in &mut rows {
            let id = row.place.speaker().expect("speaker list row");
            row.marked = false;
            row.command = (!row.grey).then(|| Command::FirstRunAction(FirstRunAction::Chime(id.clone())));
            if scene.situation.picking.as_ref().is_some_and(|p| p.can_cancel && p.speaker == id) {
                row.link = Some(crate::model::panel::cancel_connecting(snap.lang, &row.name));
            }
        }
        let aimed = self.area.is_some_and(|r| ui.input(|i| i.pointer.hover_pos().is_some_and(|p| r.contains(p)) ||
            (i.pointer.any_down() || i.pointer.any_released()) && i.pointer.press_origin().is_some_and(|p| r.contains(p))));
        let hold = self.aim.frame(ui, aimed);
        let search = crate::model::panel::first_run_search(scene);
        let refresh = aimed && !hold && (self.held != rows || self.search != search);
        if !hold { self.search = search; }
        if hold {
            rows = self.held.iter().map(|old| rows.iter().find(|r| r.place == old.place).cloned()
                .unwrap_or_else(|| {
                    let mut missing = Row { command: None, grey: true, ..old.clone() };
                    missing.link = missing.link.filter(|a| a.command != Command::CancelSwitch);
                    missing
                })).collect();
        }
        self.held.clone_from(&rows);
        let instruction = crate::model::panel::welcome_directions(scene, &mut rows);
        intro(ui, instruction.as_deref());
        let top = ui.cursor().min;
        let entries: Vec<_> = rows.iter().map(Entry::Speaker).collect();
        let mut out = Drawn { cancel_link_visible: false, commands: Vec::new(), controls: Vec::new(), parts: [Rect::NOTHING; 5], natural_height: 0.0 };
        if let Some(failure) = scene.situation.pick_failed.as_ref().filter(|p|
            p.by == crate::model::situation::SwitchBy::FirstRun && scene.speaker(&p.speaker).is_none()) {
            out.commands.extend(question(ui, &failure.speaker));
        }
        // Discovery can populate an empty picker after the person has already
        // tabbed to a link. Leave that deliberate focus where it is.
        if scene.situation.confirm_in_panel.is_none() && self.keyboard.last.is_none()
            && (self.area.is_none() || ui.memory(|m| m.focused().is_none())) {
            if let Some(first) = rows.iter().position(|r| r.command.is_some()) {
                ui.memory_mut(|m| m.request_focus(entries[first].id(ui.id())));
                crate::ui::look::set_focus_visible(ui.ctx(), true);
            }
        }
        let tab = (!rows.is_empty()).then(|| self.keyboard.tab_row(ui, &entries));

        for (row, entry) in rows.iter().zip(entries) {
            let Some(speaker_id) = row.place.speaker() else { continue };
            let id = entry.id(ui.id());
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), entry.height(ui)), Sense::hover());
            let mut place = PlaceRow::from(row);
            place.action = None;
            place.draw(ui, r.min - vec2(LEFT, 0.0), RowFocus { id, tab: Some(id) == tab }, &theme, &mut out);
            if matches!(scene.situation.confirm_in_panel.as_ref().map(|q| &q.what), Some(crate::model::situation::Confirm::ChimeBusy { speaker: target, .. }) if target == &speaker_id)
                || scene.situation.pick_failed.as_ref().is_some_and(|p| p.by == crate::model::situation::SwitchBy::FirstRun && p.speaker == speaker_id) {
                out.commands.extend(question(ui, &speaker_id));
            }
        }
        if let Some(search) = &self.search {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), SHORT_ROW), Sense::hover());
            search_line(ui, r.min - vec2(LEFT, 0.0), &search, &theme, &mut out);
        }
        self.area = Some(Rect::from_min_max(top, egui::pos2(ui.max_rect().right(), ui.cursor().top())));
        self.aim.finish(ui, &mut out, refresh, false);
        out.cancel_on_escape(ui);
        out.commands
    }
}

/// Where the list scrolls to so that the row of `place` stays whole above
/// the list's lower edge, after that edge moved up by `grew` points while
/// the list was scrolled to `offset`: the least scroll that does it. `None`
/// where that row stays in view anyway, or wasn't in view before.
fn keep_offset(ui: &Ui, entries: &[Entry<'_>], place: &crate::model::state::Place, offset: f32, viewport: f32, grew: f32) -> Option<f32> {
    let mut top = 0.0;
    for e in entries {
        let bottom = top + e.height(ui);
        if matches!(e, Entry::Speaker(r) if r.place == *place) {
            let was_in_view = top >= offset - 0.5 && top < offset + viewport + grew;
            return (was_in_view && bottom > offset + viewport + 0.5).then_some(bottom - viewport);
        }
        top = bottom;
    }
    None
}

/// Where the list opens scrolled to so that the place's row is in view,
/// with the row after it: from the top of a row, so that no row is cut in
/// half at either edge of `viewport` points. `None` while it is in view
/// unscrolled.
fn reveal_offset(ui: &Ui, entries: &[Entry<'_>], viewport: f32) -> Option<f32> {
    let heights: Vec<_> = entries.iter().map(|e| e.height(ui)).collect();
    let start = opening_row(&heights, entries.iter().position(Entry::marked), viewport);
    Some(heights[..start].iter().sum())
}

fn opening_row(heights: &[f32], selected: Option<usize>, viewport: f32) -> usize {
    let Some(i) = selected else { return 0 };
    let mut start = i;
    let mut used: f32 = heights[i..].iter().take(2).sum();
    while start > 0 && used + heights[start - 1] <= viewport + 0.5 {
        start -= 1;
        used += heights[start];
    }
    start
}

/// The list part in `r`. `keep`: a row to keep in view, the list's lower
/// edge having just moved up by that many points.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw(
    ui: &mut Ui,
    r: Rect,
    list: &ListPart,
    state: &mut PanelUi,
    reveal: bool,
    keep: Option<&(crate::model::state::Place, f32)>,
    t: &Theme,
    out: &mut Drawn,
) {
    let list_id = ui.id();
    let mut entries = vec![Entry::Pc(&list.this_pc)];
    entries.extend(list.this_pc.outputs.iter().map(Entry::Output));
    entries.extend(list.rows.iter().map(Entry::Speaker));
    let tab = state.keyboard.tab_row(ui, &entries);
    let pc_id = entries[0].id(list_id);
    PlaceRow::from(&list.this_pc).draw(
        ui,
        r.min + vec2(0.0, TIGHT),
        RowFocus {
            id: pc_id,
            tab: pc_id == tab,
        },
        t,
        out,
    );
    let content_h = height(ui, list) - ROW - 2.0 * TIGHT;
    let viewport = rect(
        r.min,
        0.0,
        TIGHT + ROW,
        WIDTH,
        r.height() - ROW - 2.0 * TIGHT,
    );
    if content_h <= viewport.height() {
        state.keyboard.offset = 0.0;
        rows(
            ui,
            viewport.min,
            &entries[1..],
            list_id,
            tab,
            list.search.as_ref(),
            t,
            out,
        );
        return;
    }
    let mut scroll = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(viewport)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    scroll.set_clip_rect(ui.clip_rect().intersect(viewport));
    let mut area = egui::ScrollArea::vertical()
        .id_salt("speaker-scroll")
        .max_height(viewport.height())
        .auto_shrink([false, false])
        .drag_to_scroll(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
    if reveal {
        area = area.vertical_scroll_offset(reveal_offset(ui, &entries[1..], viewport.height()).unwrap_or(0.0));
    } else if let Some(to) = keep.and_then(|(place, grew)| {
        keep_offset(ui, &entries[1..], place, state.keyboard.offset, viewport.height(), *grew)
    }) {
        area = area.vertical_scroll_offset(to);
    }
    let area = area.show_viewport(&mut scroll, |u, visible| {
        // The pan gesture and scrollbar leave keyboard focus on the row.
        let pan = u.interact(
            viewport,
            u.id().with("pan"),
            Sense {
                focusable: false,
                ..Sense::drag()
            },
        );
        if pan.dragged() {
            u.scroll_with_delta_animation(
                pan.drag_delta(),
                egui::style::ScrollAnimation::none(),
            );
        }
        let (body, _) = u.allocate_exact_size(vec2(WIDTH, content_h), Sense::hover());
        rows(
            u,
            body.min,
            &entries[1..],
            list_id,
            tab,
            list.search.as_ref(),
            t,
            out,
        );
        scroll_bar(u, viewport, content_h, visible.top(), t);
    });
    // A soft shadow under This PC's row while rows are scrolled under it,
    // and at the list's end, against the part under it, while more rows
    // are below.
    let offset = area.state.offset.y;
    state.keyboard.offset = offset;
    if t.mode.contrast().is_some() { return; }
    for i in 0..TIGHT as u8 {
        let alpha = 0.08 * (1.0 - f32::from(i) / TIGHT);
        let line = |y: f32| {
            ui.painter().rect_filled(
                ui.painter().round_rect_to_pixels(rect(r.min, 0.0, y, WIDTH, RULE)),
                0.0,
                crate::ui::theme::translucent(0, alpha),
            );
        };
        if offset > 0.0 {
            line(TIGHT + ROW + f32::from(i));
        }
        if offset + viewport.height() < content_h - 0.5 {
            line(r.height() - RULE - f32::from(i));
        }
    }
}

/// The thumb travels entirely in the outer gutter; wheel and keyboard scrolls
/// use the same ScrollArea offset as dragging it.
fn scroll_bar(ui: &mut Ui, viewport: Rect, content: f32, offset: f32, t: &Theme) {
    let h = viewport.height();
    let thumb_h = (h * h / content).round().max(BAR).min(h - RULE);
    let ratio = (h - thumb_h) / (content - h);
    let track = rect(viewport.min, WIDTH - GAP, 0.0, GAP, h);
    let response = ui.interact(track, ui.id().with("scroll-thumb"), Sense {
        focusable: false, ..Sense::click_and_drag()
    });
    let active = response.dragged() || ui.input(|i| i.pointer.hover_pos().is_some_and(|p| track.contains(p)));
    let w = if active { TIGHT } else { BAR };
    let thumb = rect(track.min, (GAP - w) / 2.0, offset * ratio, w, thumb_h);
    ui.painter().rect_filled(ui.painter().round_rect_to_pixels(thumb), w / 2.0, t.faded(t.c.control_strong, 0.45));
    let delta = if response.dragged() {
        response.drag_delta().y
    } else if let Some(p) = response
        .interact_pointer_pos()
        .filter(|p| response.clicked() && !thumb.y_range().contains(p.y))
    {
        (p.y - thumb.center().y).signum() * h * ratio
    } else {
        return;
    };
    ui.scroll_with_delta_animation(
        vec2(0.0, -delta / ratio),
        egui::style::ScrollAnimation::none(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_outputs_and_104_points_open_on_two_whole_speakers() {
        use crate::model::{panel, samples};
        let list = panel::panel(&samples::named("many-speakers-far")).list;
        let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let pinned = 2.0 * TIGHT + ROW;
                let view = fit(ui, &list, pinned + 104.0) - pinned;
                assert_eq!(list.this_pc.outputs.len(), 2);
                assert_eq!(view, 2.0 * ROW);
                let rows: Vec<_> = list.this_pc.outputs.iter().map(Entry::Output)
                    .chain(list.rows.iter().map(Entry::Speaker)).collect();
                let selected = rows.iter().position(Entry::marked).unwrap();
                let offset = reveal_offset(ui, &rows, view).unwrap();
                let top: f32 = rows[..selected].iter().map(|e| e.height(ui)).sum();
                let bottom: f32 = rows[..selected + 2].iter().map(|e| e.height(ui)).sum();
                assert_eq!((offset, offset + view), (top, bottom));
            });
        });
    }
}
