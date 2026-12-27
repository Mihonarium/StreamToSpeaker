//! The dialogs: small windows of their own, one task each, for what waits
//! on another device or program: codes and passwords a speaker asks for,
//! Music Assistant's code, and the report.
//!
//! No dialog shows an example of a code, password or token people copy
//! from another device: fields start empty, and the TV's drawing has
//! empty slots.

use egui::{Color32, Key, Rect, Sense, Stroke, Ui, Vec2, WidgetInfo, WidgetType};

use crate::model::text::Lang;
use crate::ui::button::Button;
use crate::ui::icon::{paint_spinner, Icon};
use crate::ui::inputs::{Check, TextField};
use crate::ui::look::Look;
use crate::ui::notice::{info_bar, BarKind, InfoBar};
use crate::ui::text::{Mark, Para, Tone};
use crate::ui::theme::{focus_ring, radius, size, Theme};

use super::port::*;
use super::widgets::{body, mono, note, note_links};
use super::words::{self, w};
use super::PageState;

/// A dialog, with what it remembers while open.
#[derive(Debug)]
pub enum Dialog {
    Code(CodeDialog),
    Password(PasswordDialog),
    Sendspin(SendspinDialog),
    MaCode(MaCodeDialog),
    Report(ReportDialog),
    Discard(Box<Dialog>),
}

/// Finishing a task closes it immediately. A request to leave must consult the draft.
enum DialogAction {
    Stay,
    Dismiss,
    Finished,
}

/// The space between a dialog's edge and its contents.
const PAD_X: f32 = 24.0;

impl Dialog {
    /// The dialog the app needs open now, if any (a speaker asks for its
    /// code or password while connecting; Music Assistant is pairing).
    pub fn wanted(port: &dyn SettingsPort) -> Option<Dialog> {
        Some(match port.wanted_dialog()? {
            Wanted::PairingCode(a) => Dialog::Code(CodeDialog { id: a.id, ..Default::default() }),
            Wanted::Password(a) => Dialog::Password(PasswordDialog { id: a.id, name: a.name, asked: true, after: AfterPassword::Connect, ..Default::default() }),
            Wanted::SendspinCode(a) => Dialog::Sendspin(SendspinDialog { id: a.id, ..Default::default() }),
            Wanted::MaCode(_) => Dialog::MaCode(MaCodeDialog::default()),
        })
    }

    /// The window title (the dialog's own title is inside it).
    pub fn window_title(lang: Lang) -> String {
        w!(lang, AppName)
    }

    /// The dialog's size in points.
    pub fn size(&self) -> [f32; 2] {
        match self {
            Dialog::Code(_) => [720.0, 400.0],
            Dialog::Password(_) => [520.0, 320.0],
            Dialog::Sendspin(_) => [560.0, 300.0],
            Dialog::MaCode(_) => [600.0, 340.0],
            Dialog::Report(_) => [840.0, 560.0],
            Dialog::Discard(d) => d.size(),
        }
    }

    /// Draw the dialog into `ctx`, the context of the window opened for
    /// it. False once it should close.
    pub fn show(&mut self, ctx: &egui::Context, port: &dyn SettingsPort) -> bool {
        let t = Theme::of(ctx);
        egui::CentralPanel::default().frame(egui::Frame::none().fill(t.c.surface)).show(ctx, |ui| {
            crate::shell::fit_content(ui, Vec2::new(360.0, 240.0), |ui| self.show_in(ui, port))
        }).inner
    }

    /// Draw the dialog in `ui`, which has the dialog's whole size. False
    /// once it should close (done, cancelled, or no longer needed).
    pub fn show_in(&mut self, ui: &mut Ui, port: &dyn SettingsPort) -> bool {
        let lang = port.lang();
        if let Dialog::Discard(_) = self {
            let mut decision = None;
            frame(ui, |ui| decision = discard_prompt(ui, lang));
            if let Some(discard) = decision {
                let Dialog::Discard(previous) = std::mem::replace(self, Dialog::MaCode(Default::default())) else { unreachable!() };
                *self = *previous;
                if discard { self.cancel(port); return false; }
            }
            return true;
        }
        let action = match self {
            Dialog::Code(d) => d.show(ui, port, lang),
            Dialog::Password(d) => d.show(ui, port, lang),
            Dialog::Sendspin(d) => d.show(ui, port, lang),
            Dialog::MaCode(d) => d.show(ui, port, lang),
            Dialog::Report(d) => d.show(ui, port, lang),
            Dialog::Discard(_) => unreachable!(),
        };
        match action {
            DialogAction::Finished => false,
            DialogAction::Dismiss => !self.request_close(port),
            DialogAction::Stay if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) => !self.request_close(port),
            DialogAction::Stay => true,
        }
    }

    pub(crate) fn request_close(&mut self, port: &dyn SettingsPort) -> bool {
        // Only a report holds typing worth asking about: a code, a
        // password or a token is typed again in seconds.
        let dirty = match self {
            Dialog::Report(d) if d.saving.is_some() => return false,
            Dialog::Report(d) => !d.what.is_empty(),
            Dialog::Discard(_) => return false,
            Dialog::Code(_) | Dialog::Password(_) | Dialog::Sendspin(_) | Dialog::MaCode(_) => false,
        };
        if dirty {
            let previous = std::mem::replace(self, Dialog::MaCode(Default::default()));
            *self = Dialog::Discard(Box::new(previous));
            false
        } else {
            self.cancel(port);
            true
        }
    }

    /// What closing the dialog with its × or Esc does.
    pub(crate) fn cancel(&mut self, port: &dyn SettingsPort) {
        match self {
            Dialog::Discard(d) => d.cancel(port),
            Dialog::Code(d) => port.act(Act::CancelPairing(d.id.clone())),
            Dialog::Password(d) if d.asked => port.act(Act::CancelPassword(d.id.clone())),
            Dialog::Sendspin(d) => port.act(Act::CancelSendspin(d.id.clone())),
            Dialog::MaCode(_) => port.act(Act::CloseMaCode),
            _ => {}
        }
    }
}

/// Draw a dialog's body, padded; returns the footer to draw its buttons
/// in, a band of the card colour along the bottom.
pub(super) fn frame(ui: &mut Ui, body: impl FnOnce(&mut Ui)) -> Ui {
    frame_with_footer(ui, 72.0, body)
}

fn frame_with_footer(ui: &mut Ui, foot_h: f32, body: impl FnOnce(&mut Ui)) -> Ui {
    let t = Theme::of(ui.ctx());
    let full = ui.max_rect();
    let body_rect = Rect::from_min_max(full.min, egui::pos2(full.right(), full.bottom() - foot_h));
    let foot_rect = Rect::from_min_max(egui::pos2(full.left(), full.bottom() - foot_h), full.max);
    ui.allocate_rect(full, Sense::hover());
    let mut b = ui.new_child(egui::UiBuilder::new().max_rect(body_rect.shrink2(Vec2::new(PAD_X, 0.0))).layout(egui::Layout::top_down(egui::Align::Min)));
    b.spacing_mut().scroll.floating = false;
    let scroll = egui::ScrollArea::vertical().auto_shrink([false, false]).show(&mut b, |ui| {
        ui.add_space(20.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        body(ui);
        ui.add_space(12.0);
    });
    #[cfg(test)]
    ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("dialog-body-overflow"), scroll.content_size.y - scroll.inner_rect.height()));
    #[cfg(not(test))]
    let _ = scroll;
    ui.painter().rect_filled(foot_rect, 0.0, t.c.card);
    ui.painter().rect_filled(Rect::from_min_size(foot_rect.min, Vec2::new(foot_rect.width(), 1.0)), 0.0, t.c.divider);
    let mut f =
        ui.new_child(egui::UiBuilder::new().max_rect(foot_rect.shrink2(Vec2::new(PAD_X, 20.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
    f.spacing_mut().item_spacing.x = 8.0;
    f
}

fn title(ui: &mut Ui, text: &str) {
    let t = Theme::of(ui.ctx());
    ui.add(egui::Label::new(egui::RichText::new(text).font(t.strong(size::DIALOG)).color(t.c.text)).wrap());
}

/// Buttons at the right end of the footer, in reading order.
fn at_right<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add).inner
}

fn footer_action(ui: &mut Ui, help: Option<&str>, button: impl FnOnce(&mut Ui) -> bool) -> bool {
    at_right(ui, |ui| {
        let clicked = button(ui);
        if let Some(help) = help {
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| note(ui, help));
        }
        clicked
    })
}

fn button_row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let id = ui.next_auto_id().with("footer-width");
    let width = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(0.0);
    at_right(ui, |ui| {
        let row = ui.allocate_ui_with_layout(Vec2::new(width, crate::ui::theme::space::BUTTON_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center), add);
        let used = row.response.rect.width();
        if (used - width).abs() > 0.5 {
            ui.data_mut(|d| d.insert_temp(id, used));
            ui.ctx().request_discard("measure dialog buttons");
        }
        row.inner
    })
}

/// A dirty editor can leave only after an explicit Discard. Escape keeps the draft.
pub(crate) fn discard_prompt(ui: &mut Ui, lang: Lang) -> Option<bool> {
    title(ui, &w!(lang, SetDiscardTyping));
    ui.push_id("discard-typing", |ui| ui.horizontal(|ui| {
        let keep = Button::standard(&w!(lang, SetKeepEditing)).default_action(true).show(ui);
        if ui.memory(|m| m.focused().is_none()) { keep.request_focus(); }
        if keep.clicked() || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) { Some(false) }
        else if Button::danger(&w!(lang, SetDiscard)).show(ui).clicked() { Some(true) }
        else { None }
    }).inner).inner
}

/// An error bar in a dialog.
fn error(ui: &mut Ui, text: &str) {
    let _ = info_bar(ui, &InfoBar { kind: BarKind::Error, title: None, text, action: None });
}

/// A small caps label over a column (*ON YOUR APPLE TV*).
fn column_label(ui: &mut Ui, text: &str) {
    let t = Theme::of(ui.ctx());
    ui.label(egui::RichText::new(text.to_uppercase()).font(t.strong(size::CAPTION)).color(t.c.text_secondary).extra_letter_spacing(0.8));
}

// -------------------------------------------------------------------------
// A code shown on a TV
// -------------------------------------------------------------------------

/// *Pair with Den TV*: the TV shows a 4-digit code; type it here.
#[derive(Debug, Default)]
pub struct CodeDialog {
    pub id: String,
    typed: String,
    /// The stage last seen, to clear the boxes when a code was wrong.
    last: Option<CodeStage>,
    focus: bool,
}

impl CodeDialog {
    pub fn new(id: &str) -> Self {
        CodeDialog { id: id.into(), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        let ask = match port.wanted_dialog() {
            Some(Wanted::PairingCode(a)) if a.id == self.id => a,
            // Paired (or given up elsewhere): the connection goes on.
            _ => return DialogAction::Finished,
        };
        if self.last != Some(ask.stage) {
            if ask.stage == CodeStage::Wrong || ask.stage == CodeStage::Showing {
                self.typed.clear();
                self.focus = true;
                if ask.stage == CodeStage::Wrong {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
            self.last = Some(ask.stage);
        }
        let mut action = DialogAction::Stay;
        let name = ask.name.clone();
        let advice = if ask.stage == CodeStage::Checking { w!(lang, SetPairMayFinish) } else { w!(lang, SetPairOnce) };
        let compact = ui.available_width() < 560.0;
        let mut foot = frame(ui, |ui| {
            title(ui, &w!(lang, SetPairWith, speaker = &name));
            ui.spacing_mut().item_spacing.x = 24.0;
            let columns = if ui.available_width() < 500.0 { 1 } else { 2 };
            ui.columns(columns, |cols| {
                if columns == 2 {
                    let ui = &mut cols[0];
                    egui::Frame::none().fill(super::widgets::tint(ui)).rounding(radius::CARD).inner_margin(12.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(196.0);
                        column_label(ui, &w!(lang, SetOnYourTv, speaker = &name));
                        ui.add_space(6.0);
                        tv_drawing(ui, ui.available_width().min(160.0));
                        ui.add_space(6.0);
                        if matches!(ask.stage, CodeStage::Showing | CodeStage::Wrong) {
                            body(ui, &w!(lang, SetLookAtTv, speaker = &name));
                        }
                    });
                }
                {
                    let ui = &mut cols[columns - 1];
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if columns == 2 {
                            ui.add_space(8.0);
                            column_label(ui, &w!(lang, SetOnThisPc));
                        }
                        match ask.stage {
                            CodeStage::Starting => busy(ui, &w!(lang, SetAskingForCode, speaker = &name)),
                            CodeStage::Checking => busy(ui, &w!(lang, SetCheckingCode)),
                            CodeStage::NoAnswer => {
                                error(ui, &w!(lang, SetNoAnswerPairing, speaker = &name));
                                if Button::standard(&w!(lang, SetTryAgain)).default_clicked(ui) {
                                    port.act(Act::NewCode(self.id.clone()));
                                }
                            }
                            CodeStage::TimedOut => {
                                error(ui, &w!(lang, SetTimeRanOut));
                                if Button::primary(&w!(lang, SetNewCode)).default_clicked(ui) {
                                    port.act(Act::NewCode(self.id.clone()));
                                }
                            }
                            CodeStage::Showing | CodeStage::Wrong => {
                                if ask.stage == CodeStage::Wrong {
                                    error(ui, &w!(lang, SetCodeWrong, speaker = &name));
                                }
                                body(ui, &w!(lang, SetTypeCode, speaker = &name));
                                if let Some(code) = digit_boxes(ui, &mut self.typed, 4, &mut self.focus, &w!(lang, SetCodeName)) {
                                    port.act(Act::SubmitCode { id: self.id.clone(), code });
                                }
                                let left = ask.seconds_left.map(|s| words::left(lang, s));
                                let line = match left {
                                    Some(l) => w!(lang, SetGoesInBy, left = &l),
                                    None => w!(lang, SetGoesIn),
                                };
                                if note_links(ui, &line, &[&w!(lang, SetNewCode)]).is_some() {
                                    port.act(Act::NewCode(self.id.clone()));
                                }
                            }
                        }
                    });
                }
            });
            if compact { note(ui, &advice); }
        });
        {
            let ui = &mut foot;
            let label = if ask.stage == CodeStage::Checking { w!(lang, SetStopConnecting) } else { w!(lang, SetCancel) };
            // Never the default action: Enter pressed by habit after the
            // fourth digit must not stop the pairing it has just started.
            let clicked = footer_action(ui, (!compact).then_some(advice.as_str()), |ui| Button::standard(&label).show(ui).clicked());
            if clicked {
                action = DialogAction::Dismiss;
            }
        }
        action
    }
}

/// A TV drawn with four empty slots on its screen.
fn tv_drawing(ui: &mut Ui, width: f32) {
    let h = width * 0.6;
    let (r, _) = ui.allocate_exact_size(Vec2::new(width, h), Sense::hover());
    let p = ui.painter();
    let contrast = Theme::of(ui.ctx()).mode.contrast();
    p.rect_filled(r, 8.0, contrast.map_or(Color32::from_gray(0x2a), |c| c.text));
    let screen = r.shrink(6.0);
    p.rect_filled(screen, 5.0, contrast.map_or(Color32::from_gray(0x12), |c| c.window));
    let slot = Vec2::new(width * 0.14, h * 0.32);
    let gap = width * 0.05;
    let total = slot.x * 4.0 + gap * 3.0;
    for i in 0..4 {
        let x = screen.center().x - total / 2.0 + i as f32 * (slot.x + gap);
        let s = Rect::from_min_size(egui::pos2(x, screen.center().y - slot.y / 2.0), slot);
        p.rect_stroke(s, 4.0, Stroke::new(1.5_f32, contrast.map_or(Color32::from_gray(0x8a), |c| c.text)));
    }
}

/// A turning ring and words: something is happening.
fn busy(ui: &mut Ui, text: &str) {
    let t = Theme::of(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        paint_spinner(ui.painter(), r, t.c.accent, ui.input(|i| i.time));
        ui.label(egui::RichText::new(text).font(t.font(size::BODY)).color(t.c.text));
    });
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
}

/// `count` boxes, one digit each, filled as the person types; the code
/// when the last box is filled.
fn digit_boxes(ui: &mut Ui, typed: &mut String, count: usize, focus: &mut bool, name: &str) -> Option<String> {
    let t = Theme::of(ui.ctx());
    let side = 52.0;
    let gap = 12.0;
    let width = count as f32 * side + (count - 1) as f32 * gap;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, side + 6.0), Sense::hover());
    // Give the field the keyboard before TextEdit processes this frame's keys.
    let id = ui.make_persistent_id("pairing-code");
    if std::mem::take(focus) {
        ui.memory_mut(|m| m.request_focus(id));
    }
    if ui.memory(|m| m.has_focus(id)) {
        ui.input_mut(|input| {
            for event in &mut input.events {
                if let egui::Event::Text(text) | egui::Event::Paste(text) = event {
                    text.retain(|c| c.is_ascii_digit());
                }
            }
        });
    }
    let edit = egui::TextEdit::singleline(typed).id(id).char_limit(count).frame(false).desired_width(width);
    let resp = crate::ui::inside(ui, rect, |ui| {
        ui.set_opacity(0.0);
        ui.add_sized(rect.size(), edit)
    });
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::TextEdit, true, name));
    typed.retain(|c| c.is_ascii_digit());
    let now = ui.input(|i| i.time);
    let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
    let mut range = state.cursor.char_range().unwrap_or_default();
    // The visible digits are spaced farther apart than the invisible text.
    let slot = |pos: egui::Pos2| (((pos.x - rect.left() + gap / 2.0) / (side + gap)).floor() as usize).min(typed.len());
    if resp.is_pointer_button_down_on() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let end = egui::text::CCursor::new(slot(pos));
            let anchor = ui.input(|i| i.pointer.press_origin()).map_or(end, |p| egui::text::CCursor::new(slot(p)));
            range = egui::text::CCursorRange::two(anchor, end);
            state.cursor.set_char_range(Some(range));
            state.store(ui.ctx(), id);
        }
    }
    let [start, end] = range.sorted();
    let selected = start.index..end.index;
    let restart_blink = resp.changed() || resp.gained_focus() || ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { pressed: true, .. })));
    let last_edit = ui.data_mut(|d| {
        let time = d.get_temp_mut_or_insert_with(id.with("caret"), || now);
        if restart_blink { *time = now; }
        *time
    });
    let p = ui.painter();
    let digits: Vec<char> = typed.chars().collect();
    let digit_font = t.strong(24.0);
    for i in 0..count {
        let b = Rect::from_min_size(egui::pos2(rect.left() + i as f32 * (side + gap), rect.top()), Vec2::new(side, side));
        if resp.has_focus() && digits.len() < count && i == range.primary.index.min(digits.len()) {
            p.add(crate::ui::delay::field_shapes(b, Look { enabled: true, focused: true, ..Default::default() }, &t));
            focus_ring(p, b, radius::CONTROL, true, &t);
            let digit = p.layout_no_wrap("0".into(), digit_font.clone(), t.c.text);
            let x = if i < digits.len() { b.center().x - digit.size().x / 2.0 - 2.0 } else { b.center().x };
            let caret = Rect::from_center_size(egui::pos2(x, b.center().y), Vec2::new(0.0, digit.mesh_bounds.height()));
            egui::text_selection::visuals::paint_text_cursor(ui, p, caret, now - last_edit);
        } else {
            p.rect_filled(b, radius::CONTROL, t.c.control);
            p.rect_stroke(b.shrink(0.5), radius::CONTROL, Stroke::new(1.0_f32, t.c.control_border));
            p.rect_filled(Rect::from_min_max(egui::pos2(b.left(), b.bottom() - 1.0), b.max), 0.0, t.c.control_strong);
        }
        if let Some(c) = digits.get(i) {
            let g = p.layout_no_wrap(c.to_string(), digit_font.clone(), t.c.text);
            let pos = b.center() - g.size() / 2.0;
            if resp.has_focus() && selected.contains(&i) {
                p.rect_filled(Rect::from_min_size(pos, g.size()), 0.0, ui.visuals().selection.bg_fill);
                p.galley_with_override_text_color(pos, g, t.mode.contrast().map_or(t.c.on_accent, |c| c.highlight_text));
            } else {
                p.galley(pos, g, t.c.text);
            }
        }
    }
    if digits.len() == count {
        let code: String = digits.iter().collect();
        typed.clear();
        return Some(code);
    }
    None
}

// -------------------------------------------------------------------------
// An AirPlay password
// -------------------------------------------------------------------------

/// *Password for Office*.
#[derive(Debug, Default)]
pub struct PasswordDialog {
    pub id: String,
    pub(crate) wrong: bool,
    name: String,
    /// The speaker asked while connecting (rather than *Change* on its
    /// page).
    asked: bool,
    /// What submitting the password does on the page that opened the dialog.
    pub(crate) after: AfterPassword,
    typed: String,
    shown: bool,
    focus_done: bool,
}

impl PasswordDialog {
    /// *Change* on a speaker's page: the password is kept for next time.
    pub fn change(id: &str, name: &str) -> Self {
        PasswordDialog { id: id.into(), name: name.into(), ..Default::default() }
    }

    /// *Enter password…* where a speaker needs its password: *Connect*
    /// connects with it.
    pub fn to_connect(id: &str, name: &str) -> Self {
        PasswordDialog { id: id.into(), name: name.into(), after: AfterPassword::Connect, ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        let ask = match port.wanted_dialog() {
            Some(Wanted::Password(a)) if a.id == self.id => Some(a),
            _ if self.asked => return DialogAction::Finished,
            _ => None,
        };
        let wrong = ask.as_ref().map_or(self.wrong, |a| a.wrong);
        let once = ask.as_ref().map_or_else(|| port.password_once(&self.id), |a| a.once);
        let name = ask.as_ref().map_or(self.name.clone(), |a| a.name.clone());
        let mut action = DialogAction::Stay;
        let mut submit = false;
        let mut foot = frame(ui, |ui| {
            title(ui, &w!(lang, SetPasswordFor, speaker = &name));
            body(ui, &if ask.is_some() || !matches!(self.after, AfterPassword::Save) { w!(lang, SetAsksPassword, speaker = &name) }
                else { w!(lang, SetChangePasswordLine, speaker = &name) });
            if wrong {
                error(ui, &w!(lang, SetPasswordWrong));
            }
            ui.horizontal(|ui| {
                let show_label = if self.shown { w!(lang, SetHide) } else { w!(lang, SetShow) };
                let field_w = ui.available_width() - 60.0;
                let r = TextField::new(&mut self.typed, &w!(lang, SetPasswordTitle)).password(!self.shown).width(field_w).show(ui);
                if !self.focus_done {
                    r.request_focus();
                    self.focus_done = true;
                }
                if crate::ui::inputs::submitted(&r) && !self.typed.is_empty() {
                    submit = true;
                }
                if Button::link(&show_label).show(ui).clicked() {
                    self.shown = !self.shown;
                }
            });
            note(ui, &if once { w!(lang, SetPasswordOnce) } else { w!(lang, SetPasswordKept) });
        });
        {
            let ui = &mut foot;
            button_row(ui, |ui| {
                let label = match self.after {
                    AfterPassword::Save => w!(lang, SetSavePassword),
                    AfterPassword::Connect => w!(lang, SetConnect),
                    AfterPassword::Chime(_) if once => w!(lang, PlayTestChime),
                    AfterPassword::Chime(_) => w!(lang, SetSaveAndChime),
                };
                if Button::primary(&label).enabled(!self.typed.is_empty()).default_clicked(ui) {
                    submit = true;
                }
                if Button::standard(&w!(lang, SetCancel)).show(ui).clicked() {
                    action = DialogAction::Dismiss;
                }
            });
        }
        if submit {
            port.act(Act::SubmitPassword { id: self.id.clone(), password: std::mem::take(&mut self.typed), after: self.after.clone() });
            // Asked while connecting: stays open until the speaker says
            // whether it worked. From the page: done.
            if !self.asked {
                action = DialogAction::Finished;
            }
        }
        action
    }
}

// -------------------------------------------------------------------------
// A Sendspin speaker's code
// -------------------------------------------------------------------------

/// *Pair with Desk Speaker*: a code the speaker shows or says, or its
/// token.
#[derive(Debug, Default)]
pub struct SendspinDialog {
    pub id: String,
    typed: String,
    /// Typing the token instead of a code.
    token: bool,
    other_input: String,
    focus_done: bool,
}

impl SendspinDialog {
    pub fn new(id: &str) -> Self {
        SendspinDialog { id: id.into(), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        let ask = match port.wanted_dialog() {
            Some(Wanted::SendspinCode(a)) if a.id == self.id => a,
            _ => return DialogAction::Finished,
        };
        use crate::sendspin_app::PairPromptKind;
        let token = self.token || ask.kind == PairPromptKind::TokenOnly;
        let name = ask.name.clone();
        let mut action = DialogAction::Stay;
        let mut submit = false;
        let mut foot = frame(ui, |ui| {
            title(ui, &w!(lang, SetPairWith, speaker = &name));
            if ask.identity_changed {
                let _ = info_bar(ui, &InfoBar { kind: BarKind::Warning, title: None, text: &w!(lang, SetIdentityChanged, speaker = &name), action: None });
            } else if ask.lost {
                marked_line(ui, Mark::Info, &w!(lang, SetSendspinForgot, speaker = &name));
            }
            if ask.wrong {
                error(ui, &w!(lang, SetSendspinWrong));
            }
            let instruction = match ask.kind {
                _ if token => w!(lang, SetPasteToken, speaker = &name),
                PairPromptKind::StaticCodeOrToken => w!(lang, SetPrintedCode, speaker = &name),
                PairPromptKind::LiveCode => w!(lang, SetSpeakerShowsCode, speaker = &name),
                PairPromptKind::TokenOnly => w!(lang, SetPasteToken, speaker = &name),
            };
            body(ui, &instruction);
            let field = if token { w!(lang, SetTokenName) } else { w!(lang, SetCodeName) };
            let r = TextField::new(&mut self.typed, &field).show(ui);
            if !self.focus_done {
                r.request_focus();
                self.focus_done = true;
            }
            if crate::ui::inputs::submitted(&r) && !self.typed.trim().is_empty() {
                submit = true;
            }
            ui.horizontal(|ui| {
                if let Some(s) = ask.seconds_left.filter(|_| !token) {
                    note(ui, &words::left(lang, s));
                }
                if ask.kind != PairPromptKind::TokenOnly {
                    at_right(ui, |ui| {
                        let label = if token { w!(lang, SetUseCodeInstead) } else { w!(lang, SetNoCodeToken) };
                        if Button::link(&label).show(ui).clicked() {
                            self.token = !self.token;
                            std::mem::swap(&mut self.typed, &mut self.other_input);
                            self.focus_done = false;
                        }
                    });
                }
            });
        });
        {
            let ui = &mut foot;
            button_row(ui, |ui| {
                if Button::primary(&w!(lang, SetPair)).enabled(!self.typed.trim().is_empty()).default_clicked(ui) {
                    submit = true;
                }
                if Button::standard(&w!(lang, SetCancel)).show(ui).clicked() {
                    action = DialogAction::Dismiss;
                }
            });
        }
        if submit {
            port.act(Act::SubmitSendspin { id: self.id.clone(), code: self.typed.trim().to_string() });
            self.typed.clear();
        }
        action
    }
}

fn marked_line(ui: &mut Ui, mark: Mark, text: &str) {
    let _ = Para::new(text).mark(mark).size(size::SECONDARY).tone(Tone::Primary).show(ui);
}

// -------------------------------------------------------------------------
// Music Assistant's code
// -------------------------------------------------------------------------

/// *Pair this PC with Music Assistant*: the code to type there. Closes by
/// itself when pairing finishes.
#[derive(Debug, Default)]
pub struct MaCodeDialog {
    st: PageState,
}

impl MaCodeDialog {
    fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        let show = match port.wanted_dialog() {
            Some(Wanted::MaCode(s)) => s,
            _ => return DialogAction::Finished,
        };
        let mut action = DialogAction::Stay;
        let compact = ui.available_width() < 560.0;
        let mut foot = frame(ui, |ui| {
            title(ui, &w!(lang, SetMaPairTitle));
            ui.spacing_mut().item_spacing.x = 24.0;
            let columns = if ui.available_width() < 500.0 { 1 } else { 2 };
            ui.columns(columns, |cols| {
                {
                    let ui = &mut cols[0];
                    ui.vertical(|ui| {
                        if columns == 2 { column_label(ui, &w!(lang, SetInMa)); }
                        body(ui, &w!(lang, SetMaPairAsked, server = &show.server));
                    });
                }
                {
                    let ui = &mut cols[columns - 1];
                    ui.vertical(|ui| {
                        if columns == 2 { column_label(ui, &w!(lang, SetOnThisPc)); }
                        super::widgets::code(ui, &show.code, 34.0);
                        super::widgets::copy_button(ui, &mut self.st, "ma-code", &w!(lang, SetCopyCode), &w!(lang, SetCopied), &show.code);
                        let waiting = match show.seconds_left {
                            Some(s) => w!(lang, SetWaitingForMaLeft, left = &words::left(lang, s)),
                            None => w!(lang, SetWaitingForMa),
                        };
                        busy(ui, &waiting);
                    });
                }
            });
            if compact { note(ui, &w!(lang, SetClosesItself)); }
        });
        {
            let ui = &mut foot;
            let note = (!compact).then(|| w!(lang, SetClosesItself));
            if footer_action(ui, note.as_deref(), |ui| Button::standard(&w!(lang, Close)).default_clicked(ui)) {
                action = DialogAction::Dismiss;
            }
        }
        action
    }
}

// -------------------------------------------------------------------------
// The report
// -------------------------------------------------------------------------

/// *Report a problem*: what happened, what the report includes, a preview
/// of the exact text, and where it goes.
#[derive(Debug, Default)]
pub struct ReportDialog {
    what: String,
    pub(super) parts: Option<ReportParts>,
    speaker: Option<String>,
    /// The reviewed snapshot, shared by preview, copy, save and issue creation.
    made: Option<(ReportParts, String)>,
    /// The last thing done with it, said under the preview.
    pub(super) done: Option<(Mark, String)>,
    pub(super) saving: Option<crossbeam_channel::Receiver<ReportSave>>,
    reveal_result: bool,
}

impl ReportDialog {
    pub fn for_speaker(id: Option<&crate::model::SpeakerId>) -> Self {
        Self { speaker: id.map(|id| id.as_str().to_owned()), ..Self::default() }
    }

    /// With *What happened?* already typed (for pictures).
    pub fn with_text(what: &str) -> Self {
        ReportDialog { what: what.into(), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        if let Some(save) = &self.saving {
            let result = match save.try_recv() {
                Ok(result) => Some(result),
                Err(crossbeam_channel::TryRecvError::Disconnected) => Some(ReportSave::Failed),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.done = match result {
                    ReportSave::Saved(file) => Some((Mark::Done, w!(lang, SetReportSaved, file = &file))),
                    ReportSave::Failed => Some((Mark::Warning, w!(lang, SetReportSaveFailed))),
                    ReportSave::Cancelled => None,
                };
                self.saving = None;
                self.reveal_result = self.done.is_some();
            } else {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
        if self.saving.is_some() {
            return crate::ui::enabled_ui(ui, false, |ui| self.form(ui, port, lang));
        }
        self.form(ui, port, lang)
    }

    fn form(&mut self, ui: &mut Ui, port: &dyn SettingsPort, lang: Lang) -> DialogAction {
        self.parts.get_or_insert_with(ReportParts::default);
        let mut text = String::new();
        let mut action = DialogAction::Stay;
        let t = Theme::of(ui.ctx());
        let narrow = ui.available_width() < 580.0;
        // Which details about devices the report includes is in view when
        // the form opens, wherever its buttons are: where the window is too
        // short for the option that says it, the footer says it, over the
        // buttons. What the last pass found, and the height of that line.
        let devices_id = egui::Id::new("report-device-details");
        let (below, line_h): (bool, f32) = ui.data(|d| d.get_temp(devices_id)).unwrap_or((false, 0.0));
        let devices = (below && self.parts.is_some_and(|p| p.speakers)).then(|| w!(lang, SetReportSpeakersIncluded));
        let foot_h = if narrow { 120.0 } else { 72.0 };
        let room = ui.max_rect().height() - foot_h;
        let line_room = if devices.is_some() { line_h + ui.spacing().item_spacing.y } else { 0.0 };
        let mut option_bottom = 0.0;
        let mut foot = frame_with_footer(ui, foot_h + line_room, |ui| {
            let form_top = ui.min_rect().top();
            title(ui, &w!(lang, SetReportProblem));
            body(ui, &w!(lang, SetWhatHappened));
            let edit = egui::TextEdit::multiline(&mut self.what).desired_rows(2).desired_width(f32::INFINITY).font(t.font(size::BODY));
            let r = ui.add(crate::ui::inputs::text_edit(edit, true));
            if r.changed() { self.done = None; }
            r.widget_info(|| WidgetInfo::labeled(WidgetType::TextEdit, true, w!(lang, SetWhatHappened)));
            ui.spacing_mut().item_spacing.x = 24.0;
            let columns = if ui.available_width() < 500.0 { 1 } else { 2 };
            ui.columns(columns, |cols| {
                {
                    let ui = &mut cols[0];
                    ui.vertical(|ui| {
                        body(ui, &w!(lang, SetReportIncludes));
                        let p = self.parts.as_mut().unwrap();
                        if let Some(on) = Check::new(p.diagnostics, &w!(lang, SetReportDiagnostics)).description(&w!(lang, SetReportDiagnosticsLine)).show(ui) {
                            p.diagnostics = on;
                        }
                        if let Some(on) = Check::new(p.speakers, &w!(lang, SetReportSpeakers)).show(ui) {
                            p.speakers = on;
                        }
                        option_bottom = ui.min_rect().bottom() - form_top;
                        if let Some(on) = Check::new(p.versions, &w!(lang, SetReportVersions)).show(ui) {
                            p.versions = on;
                        }
                        if let Some(on) = Check::new(p.log && p.speakers, &w!(lang, SetReportLog)).enabled(p.speakers).description(&if p.speakers { w!(lang, SetReportLogLine) } else { w!(lang, SetReportLogNeedsSpeakers, option = &w!(lang, SetReportSpeakers)) }).show(ui) {
                            p.log = on;
                        }
                    });
                }
                {
                    let included = self.parts.unwrap();
                    let ui = &mut cols[columns - 1];
                    ui.horizontal_wrapped(|ui| {
                        body(ui, &w!(lang, SetPreview));
                        if Button::standard(&w!(lang, SetRefreshReport)).small().show(ui).clicked() {
                            self.made = None;
                            self.done = None;
                        }
                    });
                    if self.made.as_ref().is_none_or(|(parts, _)| *parts != included) {
                        if self.made.is_some() { self.done = None; }
                        self.made = Some((included, port.report_for(included, self.speaker.as_deref())));
                    }
                    text = self.made.as_ref().unwrap().1.clone();
                    if !self.what.trim().is_empty() {
                        text = format!("{}\n\n{text}", self.what.trim());
                    }
                    ui.vertical(|ui| {
                        egui::Frame::none().fill(t.c.card).stroke(t.card_stroke()).rounding(radius::CARD).inner_margin(10.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical().max_height(190.0).auto_shrink([false, true]).show(ui, |ui| mono(ui, &text));
                        });
                    });
                }
            });
            note(ui, &w!(lang, SetNothingSent));
            if let Some((mark, text)) = &self.done {
                marked_line(ui, *mark, text);
                if std::mem::take(&mut self.reveal_result) { ui.scroll_to_cursor(Some(egui::Align::BOTTOM)); }
            }
        });
        {
            let ui = &mut foot;
            let enabled = self.saving.is_none();
            let copy_save = |ui: &mut Ui, report: &mut Self| {
                if Button::primary(&w!(lang, SetCopyReport)).icon(Icon::Copy).enabled(enabled).default_clicked(ui) {
                    ui.ctx().copy_text(text.clone());
                    report.reveal_result = true;
                    report.done = Some((Mark::Done, w!(lang, SetReportCopied)));
                }
                if Button::standard(&w!(lang, SetSaveReport)).enabled(enabled).show(ui).clicked() {
                    report.done = None;
                    report.saving = Some(port.save_report(&text));
                    ui.ctx().request_repaint();
                }
            };
            let mut issue_cancel = |ui: &mut Ui, report: &mut Self| {
                if Button::standard(&w!(lang, SetOpenIssue)).icon(Icon::External).enabled(enabled).show(ui).clicked() {
                    ui.ctx().copy_text(text.clone());
                    report.reveal_result = true;
                    report.done = Some(match port.open_report_issue() {
                        Ok(()) => (Mark::Done, w!(lang, SetIssueOpened)),
                        Err(address) => (Mark::Warning, w!(lang, SetIssueNotOpened, address = &address)),
                    });
                }
                if Button::standard(&w!(lang, SetCancel)).enabled(enabled).show(ui).clicked() {
                    action = DialogAction::Dismiss;
                }
            };
            let mut drawn_h = line_h;
            if narrow || devices.is_some() {
                ui.vertical(|ui| {
                    if let Some(line) = &devices {
                        note(ui, line);
                        drawn_h = ui.min_rect().height();
                    }
                    if narrow {
                        button_row(ui, |ui| issue_cancel(ui, self));
                        button_row(ui, |ui| copy_save(ui, self));
                    } else {
                        button_row(ui, |ui| {
                            copy_save(ui, self);
                            issue_cancel(ui, self);
                        });
                    }
                });
            } else {
                button_row(ui, |ui| {
                    copy_save(ui, self);
                    issue_cancel(ui, self);
                });
            }
            // The option's place is measured from the form's top, so that
            // scrolling changes nothing here, and against the room the form
            // has without the footer's line, so that the line can't decide
            // about itself.
            let now = (option_bottom > room + 0.5, drawn_h);
            if now.0 != below || (now.1 - line_h).abs() > 0.5 {
                ui.data_mut(|d| d.insert_temp(devices_id, now));
                ui.ctx().request_discard("the report's line about device details");
                // The line's place and then its height each take a pass:
                // where this frame has none left, the next one follows at
                // once, so that a footer measured too short isn't left on
                // screen.
                ui.ctx().request_repaint();
            }
        }
        action
    }
}
