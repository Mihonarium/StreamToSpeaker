//! The ordinary window. Its client area holds either the shared panel and
//! its tray hint, or a page. The flyout has no navigation state.
use egui::{pos2, vec2, Rect, Sense, Ui, Vec2, ViewportBuilder, ViewportCommand};

use super::page::{show_view, ViewState};
use super::panel_window::PanelWindow;
use super::placement::{monitor_for, Monitor, PxRect};
use super::{Ask, ViewContent};
use crate::settings::views::FirstRunPage;
use crate::model::command::FirstRunAction;
use crate::model::situation::{FirstRunStep, Situation};
use crate::model::{Command, Open, Snapshot};
use crate::surface::{grid, panel};
use crate::ui::theme::Theme;

pub const WIDTH: f32 = panel::WIDTH;
pub const TITLE_HEIGHT: f32 = 32.0;
pub(super) const MIN_HEIGHT: f32 = grid::PLACE + 3.0 * grid::RULE + grid::ABOUT + grid::FOOT
    + grid::ROW + grid::MIN_SCROLL + 2.0 * grid::TIGHT;
pub type OpenView = (Box<dyn ViewContent>, ViewState);

/// Only the ordinary window owns pages. A hand-off from the tray closes
/// the flyout even when the destination window already exists.
#[derive(Default)]
pub struct Windows {
    pub flyout: Option<PanelWindow>,
    pub main: Option<MainWindow>,
}

pub fn activation(first_frame: bool, opts: super::ShellOptions, second_launch: bool) -> bool {
    second_launch || first_frame && opts.effective().open_at_start
}

impl Windows {
    pub fn open(&mut self, create: impl FnOnce() -> MainWindow) -> &mut MainWindow {
        self.flyout = None;
        self.main.get_or_insert_with(create)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn close(&mut self, memory: &mut super::views::ViewMemory<OpenView>, now: f64, first_run: bool) -> bool {
        let Some(mut window) = self.main.take() else { return false };
        if let Some((page, _)) = window.pages.last_mut() { page.hidden(); }
        if first_run && !window.has_draft() { memory.forget(); } else { memory.closed(window.pages, now); }
        true
    }
}

/// The tray icon opens the window, not the flyout: where there is no tray,
/// during the welcome, and while a test chime of the welcome waits for the
/// window (`welcome_waits`). The flyout's rows would move the PC's sound;
/// the window shows the welcome where it stood.
pub fn tray_opens_window(tray: bool, first_run: Option<&FirstRunStep>, welcome_waits: bool) -> bool {
    !tray || first_run.is_some() || welcome_waits
}

/// The welcome came on since the frame before (`was` is what that frame
/// saw of it). A new welcome takes the window, which opens on it. One that
/// is back for a test chime left unanswered (`waited`) came with the
/// window the person opened: it takes nothing from them.
pub fn welcome_takes_window(was: Option<bool>, waited: bool, now: bool) -> bool {
    was == Some(false) && now && !waited
}

/// What closing the window tells the app. With a tray, that the window
/// closed and nothing else: this ends an open welcome and keeps a test
/// chime nobody answered, which no close chosen in the welcome does.
/// Without a tray the app quits, the welcome closed first.
pub fn close_commands(tray: bool, first_run: bool) -> impl Iterator<Item = Command> {
    (first_run && !tray).then_some(Command::FirstRunAction(FirstRunAction::Close)).into_iter()
        .chain([if tray { Command::WindowClosed } else { Command::Quit }])
}

pub fn foreground_commands() -> [ViewportCommand; 2] {
    [ViewportCommand::Minimized(false), ViewportCommand::Focus]
}

pub struct MainWindow {
    pub panel: panel::PanelUi,
    pub pages: Vec<OpenView>,
    pub(crate) welcome: Option<(FirstRunPage, ViewState)>,
    /// The situation this window saw last said a test chime of the welcome
    /// waits for the window.
    welcome_waited: bool,
    opening_control: Option<(f64, egui::Id)>,
    restore_focus: Option<egui::Id>,
    pub geometry: Geometry,
    /// Windows says it is minimized.
    pub minimized: bool,
}

impl MainWindow {
    pub fn new(chosen: Option<f32>, monitor: Option<Monitor>) -> Self {
        let mut panel = panel::PanelUi::default();
        panel.focus_place();
        Self {
            panel,
            pages: Vec::new(),
            welcome: None,
            welcome_waited: false,
            opening_control: None,
            restore_focus: None,
            geometry: Geometry::new(chosen, monitor),
            minimized: false,
        }
    }

    /// The panel is in view here: the window isn't minimized and holds no
    /// page.
    pub fn shows_panel(&self) -> bool {
        self.pages.is_empty() && self.welcome.is_none() && !self.minimized
    }

    /// The welcome is the window's root while it runs. A new welcome takes
    /// the window. One that is back for a test chime left unanswered goes
    /// under the pages that are open: the page the person opened the
    /// window for stays, and *Back* shows the welcome.
    pub(crate) fn sync_first_run(&mut self, situation: &Situation) {
        let resumed = std::mem::replace(&mut self.welcome_waited, situation.welcome_waits);
        match (&mut self.welcome, situation.first_run.as_ref()) {
            (Some((page, _)), Some(step)) if page.same_page(step) => page.step = step.clone(),
            (_, Some(step)) => {
                if !resumed || self.welcome.is_some() { self.home(); }
                self.welcome = Some((FirstRunPage::new(step.clone()), ViewState::default()));
            }
            (Some(_), None) => {
                self.home();
                self.welcome = None;
            }
            (None, None) => {}
        }
    }

    fn has_draft(&self) -> bool {
        self.pages.iter().any(|(view, _)| view.holds_unused_text())
    }

    pub fn home(&mut self) {
        if !self.has_draft() {
            self.restore_focus = self.pages.first().and_then(|(_, state)| state.opener);
            self.pages.clear();
            if self.restore_focus.is_none() { self.panel.focus_place(); }
        }
    }

    pub fn page(&mut self, view: Box<dyn ViewContent>, push: bool) {
        if let Some((current, _)) = self.pages.last_mut() { current.hidden(); }
        let mut state = ViewState::opened();
        state.opener = self.opening_control.take().map(|(_, id)| id);
        if !push && !self.pages.is_empty() && !self.has_draft() {
            state.opener = self.pages.first().and_then(|(_, root)| root.opener);
            self.pages.clear();
        }
        self.restore_focus = None;
        self.pages.push((view, state));
    }

    pub fn back(&mut self) {
        self.restore_focus = self.pages.pop().and_then(|(_, state)| state.opener);
        if self.pages.is_empty() && self.restore_focus.is_none() {
            self.panel.focus_place();
        }
    }

    pub fn natural_height(&self, ui: &Ui, snap: &Snapshot, tray: bool) -> f32 {
        panel::heights(ui, &snap.panel, &self.panel).0
            + if tray {
                snap.window.strip.as_deref().map_or(0.0, |words| Strip::new(ui, words, snap.lang).height())
            } else {
                0.0
            }
    }

    /// Draw exactly the same client area into a native viewport or a gallery scene.
    pub fn draw(&mut self, ui: &mut Ui, snap: &Snapshot, tray: bool, height: f32) -> Body {
        let page = !self.pages.is_empty() || snap.scene.situation.first_run.is_some();
        let minimum_height = if page { MIN_HEIGHT } else { 0.0 };
        super::fit_content(ui, vec2(WIDTH, minimum_height), |ui| {
            let body = self.draw_column(ui, snap, tray, height.max(minimum_height));
            if let Some(id) = self.restore_focus.take() {
                if let Some(opener) = ui.ctx().read_response(id).filter(|r| r.enabled()) {
                    opener.request_focus();
                } else if let Some((_, parent)) = self.pages.last_mut() {
                    parent.focus_back = true;
                } else if self.welcome.is_none() {
                    self.panel.focus_place();
                }
                ui.ctx().request_repaint();
            }
            let time = ui.input(|i| i.time);
            if body.asks.iter().any(|a| matches!(a, Ask::View(_) | Ask::Open(_) | Ask::Command(Command::Open(_))))
                || body.commands.iter().any(|c| matches!(c, Command::Open(_))) {
                self.opening_control = ui.ctx().interaction_snapshot(|i| i.clicked).or_else(|| ui.memory(|m| m.focused())).map(|id| (time, id));
            } else if self.opening_control.is_some_and(|(at, _)| at != time) {
                self.opening_control = None;
            }
            body
        })
    }

    fn draw_column(&mut self, ui: &mut Ui, snap: &Snapshot, tray: bool, height: f32) -> Body {
        self.sync_first_run(&snap.scene.situation);
        if self.pages.is_empty() {
            if let Some((view, state)) = &mut self.welcome {
                view.tray = tray;
                state.cap = Some(height);
                state.bottom_links = true;
                let mut page = show_view(ui, view, snap, state, 0);
                if page.back {
                    page.asks.push(Ask::Command(Command::FirstRunAction(FirstRunAction::ChooseAnother)));
                }
                return Body { natural: page.natural_height, commands: Vec::new(), asks: page.asks };
            }
        }
        let strip = snap.window.strip.as_deref().filter(|_| tray).map(|words| Strip::new(ui, words, snap.lang));
        let strip_h = strip.as_ref().map_or(0.0, Strip::height);
        let (full, minimum) = panel::heights(ui, &snap.panel, &self.panel);
        let mut body = Body {
            natural: full + strip_h,
            commands: vec![],
            asks: vec![],
        };
        let depth = (self.pages.len() + usize::from(self.welcome.is_some())).saturating_sub(1);
        if let Some((view, state)) = self.pages.last_mut() {
            state.cap = Some(height);
            let page = show_view(ui, view.as_mut(), snap, state, depth);
            body.asks = page.asks;
            if page.back {
                body.asks.push(Ask::Back);
            }
        } else {
            let editing = ui.memory(|m| m.focused()).is_some_and(|id| egui::TextEdit::load_state(ui.ctx(), id).is_some());
            let strip = strip.filter(|_| body.natural <= height + 0.5);
            let strip_h = strip.as_ref().map_or(0.0, Strip::height);
            let whole = minimum > height + 0.5;
            if !self.geometry.shown { self.panel.reveal_place(); }
            let page = whole.then(|| panel::page_scroll(ui, &snap.panel, &mut self.panel, height));
            let draw = |ui: &mut Ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                // Fill behind the footer’s rounded flyout corners right up to the window edge.
                let top = ui.cursor().min + vec2(0.0, grid::PLACE);
                let bottom = full.min((height - strip_h).max(minimum));
                ui.painter().rect_filled(
                    Rect::from_min_size(top, vec2(WIDTH, bottom - grid::PLACE)),
                    0.0,
                    Theme::of(ui.ctx()).c.chrome,
                );
                let cap = if whole { f32::INFINITY } else { height - strip_h };
                let mut out = panel::show(ui, &snap.panel, &mut self.panel, cap);
                if self.geometry.shown && !self.minimized { self.panel.report_donation(ui, &mut out); }
                body.commands = out.commands;
                if let Some(strip) = strip {
                    strip.show(ui);
                }
            };
            // Below the smallest scrolling list (e.g. on a short display),
            // keep the footer and its controls reachable as well.
            if let Some(page) = page {
                page.show(ui, draw);
            } else {
                draw(ui);
            }
            let can_cancel = snap.scene.situation.can_cancel_connection() ||
                snap.panel.list.this_pc.command == Some(Command::CancelSwitch) ||
                snap.panel.list.rows.iter().any(|row| row.command == Some(Command::CancelSwitch));
            if can_cancel && !editing && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                body.commands.push(Command::CancelSwitch);
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma)) {
                body.commands.push(Command::Open(Open::Settings));
            }
        }
        body
    }
}

pub struct Body {
    pub natural: f32,
    pub commands: Vec<Command>,
    pub asks: Vec<Ask>,
}

struct Strip {
    words: std::sync::Arc<egui::Galley>,
}
impl Strip {
    fn new(ui: &Ui, words: &str, lang: crate::model::Lang) -> Self {
        let t = Theme::of(ui.ctx());
        let mut job = egui::text::LayoutJob::simple_singleline(
            format!("{words} {}", super::tray_guide::sentence(ui, lang)),
            t.font(12.0),
            t.c.text_secondary,
        );
        job.break_on_newline = true;
        job.sections[0].format.line_height = Some(16.0);
        job.wrap.max_width = WIDTH - super::tray_guide::SIZE.x - 34.0;
        Self {
            words: ui.fonts(|f| f.layout_job(job)),
        }
    }
    fn height(&self) -> f32 {
        grid::RULE + 12.0 + self.words.size().y.max(super::tray_guide::SIZE.y)
    }
    fn show(self, ui: &mut Ui) {
        let t = Theme::of(ui.ctx());
        let (r, response) = ui.allocate_exact_size(vec2(WIDTH, self.height()), Sense::hover());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Label, true, self.words.text())
        });
        ui.painter().rect_filled(r, 0.0, t.c.chrome);
        ui.painter().rect_filled(
            ui.painter()
                .round_rect_to_pixels(Rect::from_min_size(r.min, vec2(WIDTH, grid::RULE))),
            0.0,
            t.c.divider,
        );
        let top = r.top() + grid::RULE + 6.0;
        super::tray_guide::paint(ui, pos2(r.left() + 10.0, top));
        ui.painter().galley(
            ui.painter()
                .round_pos_to_pixels(pos2(r.left() + super::tray_guide::SIZE.x + 22.0, top)),
            self.words,
            t.c.text_secondary,
        );
    }
}

/// All heights are client heights in points. A resize requested by the app
/// must be acknowledged before a later native resize counts as a drag.
pub struct Geometry {
    pub chosen: Option<f32>,
    pub shown: bool,
    pub(super) current_monitor: Option<Monitor>,
    pub(super) target_monitor: Option<Monitor>,
    requested: Option<f32>,
    acknowledged: bool,
    limits: Option<(f32, f32, f32, f32)>,
    frames: u32,
}

impl Geometry {
    pub fn new(chosen: Option<f32>, monitor: Option<Monitor>) -> Self {
        Self {
            chosen: chosen.filter(|h| h.is_finite() && *h > 0.0),
            shown: false,
            current_monitor: None,
            target_monitor: monitor,
            requested: None,
            acknowledged: false,
            limits: None,
            frames: 0,
        }
    }

    pub fn builder(&self) -> ViewportBuilder {
        ViewportBuilder::default()
            .with_title(crate::PRODUCT_NAME)
            .with_icon(super::app_icon())
            .with_decorations(true)
            .with_taskbar(true)
            .with_resizable(true)
            .with_maximize_button(false)
            .with_inner_size([WIDTH, 500.0])
            .with_min_inner_size([WIDTH, 1.0])
            .with_max_inner_size([WIDTH, 16384.0])
            .with_visible(self.shown)
    }

    pub fn update(
        &mut self,
        natural: f32,
        monitors: &[Monitor],
        inner: Option<Rect>,
        outer: Option<Rect>,
        scale: f32,
        zoom: f32,
    ) -> Vec<ViewportCommand> {
        let mut cmds = vec![];
        self.frames += 1;
        let near = |a: f32, b: f32| (a - b).abs() <= 1.0 / scale + 0.01;
        let current = outer.map(|r| {
            let c = r.center() * scale;
            PxRect::new(c.x as i32, c.y as i32, c.x as i32, c.y as i32)
        });
        let monitor = if self.shown {
            None
        } else {
            self.target_monitor
        }
        .or_else(|| monitor_for(monitors, current).copied());
        self.current_monitor = monitor;
        let frame = outer.zip(inner).map_or(vec2(2.0, TITLE_HEIGHT), |(o, i)| {
            (o.size() - i.size()).max(Vec2::ZERO)
        });
        let max = monitor
            .map_or(1000.0, |m| m.work.height() as f32 / (m.scale * zoom) - frame.y)
            .floor()
            .max(1.0);
        let min = MIN_HEIGHT.min(max);
        let width = monitor.map_or(WIDTH, |m| (m.work.width() as f32 / (m.scale * zoom) - frame.x).floor().clamp(1.0, WIDTH));
        let limits = (min, max, scale, width);
        let actual = inner.map(|r| r.height());
        if self.shown && self.acknowledged && self.limits == Some(limits) {
            if let (Some(h), Some(previous)) = (actual, self.requested) {
                if !near(h, previous) && h >= min - 1.0 && h <= max + 1.0 {
                    self.chosen = Some(h.round());
                }
            }
        }
        let resized = self.limits != Some(limits);
        if resized {
            cmds.extend([
                ViewportCommand::MinInnerSize(vec2(width, min)),
                ViewportCommand::MaxInnerSize(vec2(width, max)),
            ]);
            self.limits = Some(limits);
        }
        let want = self.chosen.unwrap_or(natural).clamp(min, max);
        self.acknowledged = actual.is_some_and(|h| near(h, want));
        if resized || self.requested != Some(want) || !self.acknowledged && !self.shown {
            cmds.push(ViewportCommand::InnerSize(vec2(width, want)));
        }
        self.requested = Some(want);
        if self.shown && resized {
            if let (Some(m), Some(old)) = (monitor, outer) {
                let work_min = pos2(m.work.left as f32, m.work.top as f32) / scale;
                let work_end = pos2(m.work.right as f32, m.work.bottom as f32) / scale;
                let max_origin = (work_end - frame - vec2(width, want)).max(work_min);
                let origin = old.min.clamp(work_min, max_origin);
                if origin != old.min {
                    cmds.push(ViewportCommand::OuterPosition(origin));
                }
            }
        }
        if !self.shown {
            let mut positioned = true;
            if let Some(m) = monitor {
                // OuterPosition uses this viewport's current scale, including
                // on the frame before Windows switches it to the target DPI.
                let centre = pos2(
                    (m.work.left + m.work.right) as f32 / 2.0,
                    (m.work.top + m.work.bottom) as f32 / 2.0,
                );
                let origin = (centre - (vec2(width, want) + frame) * (0.5 * m.scale * zoom)) / scale;
                positioned = outer.is_some_and(|r| r.min.distance(origin) < 2.0 / scale);
                if !positioned {
                    cmds.push(ViewportCommand::OuterPosition(origin));
                }
            }
            if self.acknowledged && positioned || self.frames >= 12 {
                self.shown = true;
                cmds.extend([ViewportCommand::Visible(true), ViewportCommand::Focus]);
            }
        }
        cmds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{fake::ScriptedEngine, Port, SpeakerId, Surface};
    use crate::shell::{Desktop, FakeDesktop, ShellOptions, Views};

    #[test]
    fn returning_from_settings_restores_focus_to_its_opener() {
        use crate::{settings::{scripted::ScriptedSettings, views::SettingsViews}, ui::{preview, theme::Mode}};
        let snap = ScriptedEngine::new("kitchen-playing").snapshot();
        let views = SettingsViews::new(std::sync::Arc::new(ScriptedSettings::new()));
        let mut window = MainWindow::new(None, None);
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        ctx.enable_accesskit();
        let mut time = 0.0;
        let mut frame = |window: &mut MainWindow, key: Option<egui::Key>| {
            time += 0.05;
            let mut input = preview::input(vec2(WIDTH, 900.0), 1.0, time);
            if let Some(key) = key {
                input.events.extend([true, false].map(|pressed| egui::Event::Key {
                    key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
                }));
            }
            let mut body = None;
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    body = Some(window.draw(ui, &snap, true, 900.0));
                });
            });
            let tree = out.platform_output.accesskit_update.unwrap();
            let focus = tree.nodes.iter().find(|(id, _)| *id == tree.focus)
                .and_then(|(_, n)| n.name()).unwrap_or_default().to_owned();
            (body.unwrap(), focus)
        };
        let mut focus = frame(&mut window, None).1;
        for _ in 0..40 {
            if focus == "Settings" { break; }
            frame(&mut window, Some(egui::Key::Tab));
            focus = frame(&mut window, None).1;
        }
        assert_eq!(focus, "Settings");
        let open = frame(&mut window, Some(egui::Key::Enter)).0;
        assert_eq!(open.commands, [Command::Open(Open::Settings)]);
        window.page(views.view(&Open::Settings, &snap).unwrap(), false);
        frame(&mut window, None);
        assert_eq!(frame(&mut window, None).1, "Back");
        let back = frame(&mut window, Some(egui::Key::Enter)).0;
        assert!(matches!(back.asks.as_slice(), [Ask::Back]));
        window.back();
        frame(&mut window, None);
        let focus = frame(&mut window, None).1;
        assert_eq!(focus, "Settings", "Back from Settings focused {focus:?}");
    }

    #[test]
    fn each_back_returns_to_the_clicked_opener_on_the_parent_page_or_panel() {
        use crate::{settings::{scripted::ScriptedSettings, views::SettingsViews}, ui::{preview, theme::Mode}};
        for sample in ["kitchen-playing", "pc-welcome-pick"] {
            let snap = ScriptedEngine::new(sample).snapshot();
            let views = SettingsViews::new(std::sync::Arc::new(ScriptedSettings::new()));
            let mut window = MainWindow::new(None, None);
            let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
            ctx.enable_accesskit();
            let mut time = 0.0;
            let mut frame = |window: &mut MainWindow, events| {
                time += 0.05;
                let mut input = preview::input(vec2(WIDTH, 4200.0), 1.0, time);
                input.events = events;
                let mut asks = Vec::new();
                let out = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                        let body = window.draw(ui, &snap, true, 4200.0);
                        asks.extend(body.asks);
                        asks.extend(body.commands.into_iter().map(Ask::Command));
                    });
                });
                (asks, out.platform_output.accesskit_update.unwrap())
            };
            let mut openers = Vec::new();
            for label in ["Settings", "About"] {
                let (_, tree) = frame(&mut window, vec![]);
                let (id, node) = tree.nodes.iter().find(|(_, n)| n.name() == Some(label)).unwrap();
                openers.push(*id);
                let bounds = node.bounds().unwrap();
                let pos = pos2((bounds.x0 + bounds.x1) as f32 * 0.5, (bounds.y0 + bounds.y1) as f32 * 0.5);
                frame(&mut window, vec![egui::Event::PointerMoved(pos)]);
                let click = |pressed| vec![egui::Event::PointerButton { pos, pressed, button: egui::PointerButton::Primary, modifiers: Default::default() }];
                frame(&mut window, click(true));
                let (asks, _) = frame(&mut window, click(false));
                let view = asks.into_iter().find_map(|ask| match ask {
                    Ask::View(view) => Some(view),
                    Ask::Open(open) | Ask::Command(Command::Open(open)) => views.view(&open, &snap),
                    _ => None,
                }).unwrap_or_else(|| panic!("{sample}: {label} did not open"));
                window.page(view, true);
                frame(&mut window, vec![]);
            }
            for id in openers.into_iter().rev() {
                let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
                assert!(frame(&mut window, vec![escape]).0.iter().any(|a| matches!(a, Ask::Back)));
                window.back();
                frame(&mut window, vec![]);
                assert_eq!(frame(&mut window, vec![]).1.focus, id, "{sample}");
            }
        }
    }

    #[test]
    fn escape_in_the_ordinary_panel_cancels_a_pick_or_a_reconnection() {
        for (sample, expected) in [
            ("pc-connecting-to-kitchen", true), ("kitchen-connecting", true), ("kitchen-playing", false),
        ] {
            let snap = ScriptedEngine::new(sample).snapshot();
            let mut window = MainWindow::new(None, None);
            let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
            let mut input = crate::ui::preview::input(vec2(WIDTH, 900.0), 1.0, 0.0);
            input.events.push(egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true,
                repeat: false, modifiers: egui::Modifiers::NONE });
            let mut cancelled = false;
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    cancelled |= window.draw(ui, &snap, true, 900.0).commands.contains(&Command::CancelSwitch);
                });
            });
            assert_eq!(cancelled, expected, "{sample}");
        }
    }

    #[test]
    fn the_readme_kitchen_window_leaves_the_pc_output_unchecked() {
        let snap = ScriptedEngine::new("kitchen-playing").snapshot();
        assert!(snap.panel.list.this_pc.outputs.iter().all(|row| !row.marked));
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
        let picture = readme.split_once("<picture>").unwrap().1.split_once("</picture>").unwrap().0;
        let mut checked = Vec::new();
        for attribute in ["srcset=\"", "src=\""] {
            let name = picture.split_once(attribute).unwrap().1.split_once('"').unwrap().0;
            // The README names its pictures by web address, so that a copy
            // outside the repository opens them too: the file is the path
            // after the branch.
            let name = name.rsplit_once("/main/").map_or(name, |(_, path)| path);
            let mut decoder = png::Decoder::new(std::fs::File::open(root.join(name)).unwrap());
            decoder.set_transformations(png::Transformations::normalize_to_color8());
            let mut reader = decoder.read_info().unwrap();
            let mut pixels = vec![0; reader.output_buffer_size()];
            let info = reader.next_frame(&mut pixels).unwrap();
            let channels = info.color_type.samples();
            // At the README's 424-point display width, this gutter belongs to
            // the local output rows below This PC and above the first room.
            let scale = f64::from(info.width) / 424.0;
            let accent = |x: u32, y: u32| {
                let x = (f64::from(x) * scale).round() as usize;
                let y = (f64::from(y) * scale).round() as usize;
                if y >= info.height as usize || channels < 3 { return false; }
                let i = y * info.line_size + x * channels;
                pixels[i + 2].saturating_sub(pixels[i]) > 45
            };
            // The two strokes of the check meet at the bottom. Text, the
            // neutral background and a solid selection plate do not match.
            if (209..278).any(|y| (32..56).any(|x|
                accent(x, y) && accent(x + 2, y + 2) && accent(x + 6, y - 2)
                && !accent(x, y + 2) && !accent(x + 6, y + 2))) {
                checked.push(name);
            }
        }
        assert!(checked.is_empty(), "PC output checked while Kitchen plays in {checked:?}");
    }

    #[test]
    fn a_short_window_keeps_the_chosen_room_visible_through_its_sizing_passes() {
        let snap = ScriptedEngine::new("thirty-speakers-on-room-15-notice").snapshot();
        let mut win = MainWindow::new(Some(MIN_HEIGHT), None);
        let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
        for pass in 0..8 {
            win.geometry.shown = pass >= 5;
            let out = ctx.run(crate::ui::preview::input(vec2(WIDTH, MIN_HEIGHT), 1.25, pass as f64 * 0.1), |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| win.draw(ui, &snap, true, MIN_HEIGHT));
            });
            assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if snap.window.strip.as_ref().is_some_and(|words| t.galley.text().starts_with(words)))));
            assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.text() == "Room 15" && s.clip_rect.contains_rect(Rect::from_min_size(t.pos, t.galley.size())))), "pass {pass}");
        }
    }

    #[test]
    fn the_first_shown_frame_keeps_room_25_and_its_successor_after_resizing() {
        use crate::model::panel::About;
        let mut snap = (*ScriptedEngine::new("thirty-speakers-on-room-15").snapshot()).clone();
        for r in &mut snap.panel.list.rows { r.marked = r.name == "Room 25"; }
        let mut win = MainWindow::new(Some(640.0), None);
        let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
        // A long detail requires whole-window scrolling at 500 and fits at 640.
        let mut line = String::new();
        let _ = ctx.run(crate::ui::preview::input(vec2(WIDTH, 500.0), 1.0, 0.0), |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                loop {
                    line.push_str("The sound is playing on a speaker. ");
                    snap.panel.about = About::Line { text: line.clone(), link: None };
                    let minimum = panel::heights(ui, &snap.panel, &win.panel).1;
                    if minimum > 500.0 { assert!(minimum < 640.0); break; }
                }
            });
        });
        for (frame, (h, shown)) in [(500.0, false), (640.0, false), (640.0, true)].into_iter().enumerate() {
            win.geometry.shown = shown;
            let out = ctx.run(crate::ui::preview::input(vec2(WIDTH, h), 1.0, 0.1 * (frame + 1) as f64), |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| win.draw(ui, &snap, true, h));
            });
            if shown {
                for name in ["Room 25", "Room 26"] {
                    assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if
                        t.galley.text() == name && s.clip_rect.contains_rect(Rect::from_min_size(t.pos, t.galley.size())))), "{name}");
                }
            }
        }
    }

    #[test]
    fn welcome_is_the_window_root_with_help_above_it() {
        use crate::model::command::FirstRunAction as A;
        use crate::settings::{scripted::ScriptedSettings, views::SettingsViews};
        let port = ScriptedEngine::new("pc-plain");
        let send = |act| { port.send(Surface::Panel, Command::FirstRunAction(act)); };
        let sync = |window: &mut MainWindow| window.sync_first_run(&port.snapshot().scene.situation);
        let views = SettingsViews::new(std::sync::Arc::new(ScriptedSettings::new()));
        let mut main = MainWindow::new(None, None);
        let id = SpeakerId::new("kitchen");
        assert!(main.shows_panel());
        assert!(!tray_opens_window(true, None, false));
        for finish in [A::Heard, A::UseWithoutChecking] {
            send(A::ShowAgain);
            sync(&mut main);
            assert!(tray_opens_window(true, port.snapshot().scene.situation.first_run.as_ref(), false));
            assert!(!main.shows_panel());
            send(A::Chime(id.clone()));
            sync(&mut main);
            let step_two = port.snapshot().scene.situation.first_run.clone();
            assert!(matches!(&step_two, Some(FirstRunStep::Two { speaker, .. }) if speaker == &id));
            assert!(port.snapshot().scene.situation.place_speaker().is_none());

            let destination = Open::CantHear(Some(id.clone()));
            main.page(views.view(&destination, &port.snapshot()).unwrap(), true);
            port.send(Surface::Panel, Command::PanelShown(false));
            sync(&mut main);
            assert_eq!(main.pages.len(), 1);
            main.minimized = true;
            sync(&mut main);
            main.minimized = false;
            main.back();
            assert!(main.pages.is_empty());
            assert_eq!(Some(&main.welcome.as_ref().unwrap().0.step), step_two.as_ref());

            // Use the frame arrow itself to return to the picker.
            let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
            let mut commands = Vec::new();
            for frame in 0..5 {
                let mut input = crate::ui::preview::input(vec2(WIDTH, 500.0), 1.0, frame as f64 * 0.1);
                if frame >= 2 {
                    let pos = egui::pos2(22.0, 31.0);
                    input.events.push(egui::Event::PointerMoved(pos));
                    if frame > 2 {
                        input.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: frame == 3, modifiers: egui::Modifiers::NONE });
                    }
                }
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                        for ask in main.draw(ui, &port.snapshot(), true, 500.0).asks {
                            if let Ask::Command(c) = ask { commands.push(c); }
                        }
                    });
                });
            }
            assert_eq!(commands, [Command::FirstRunAction(A::ChooseAnother)]);
            port.send(Surface::Panel, commands.pop().unwrap());
            sync(&mut main);
            assert_eq!(main.welcome.as_ref().unwrap().0.step, FirstRunStep::One);
            send(A::Chime(id.clone()));
            send(finish);
            sync(&mut main);
            assert_eq!(main.welcome.as_ref().unwrap().0.step, FirstRunStep::Three { speaker: id.clone() });
            assert_eq!(port.snapshot().scene.situation.place_speaker(), Some(&id));
            send(A::StartAtSignIn(false));
            assert!(!port.snapshot().scene.start_at_sign_in);
            send(A::Done);
            sync(&mut main);
            assert!(main.shows_panel());
            // Replay the next case from This PC.
            port.publish(crate::model::samples::named("pc-plain"));
        }
        for sample in ["pc-welcome-pick", "pc-welcome-chime"] {
            let port = ScriptedEngine::new(sample);
            for c in close_commands(true, true) { port.send(Surface::Panel, c); }
            assert!(port.snapshot().scene.situation.first_run.is_none());
            assert!(port.snapshot().popup.is_some());
        }
    }

    /// A test chime of the welcome that the window's close left unanswered
    /// waits for the window. The icon by the clock opens the window, not
    /// the list whose rows switch; the welcome is there where it stood; and
    /// a page the person opened the window for stays over it.
    #[test]
    fn an_unanswered_welcome_test_comes_back_with_the_window_under_the_page_asked_for() {
        use crate::model::command::FirstRunAction as A;
        use crate::settings::{scripted::ScriptedSettings, views::SettingsViews};
        let views = SettingsViews::new(std::sync::Arc::new(ScriptedSettings::new()));
        let port = ScriptedEngine::new("pc-welcome-chime");
        let situation = || port.snapshot().scene.situation.clone();
        let step = situation().first_run;
        assert!(matches!(&step, Some(FirstRunStep::Two { level: Some(_), .. })), "{step:?}");
        // The window's close is one command; the welcome is over for now.
        let close = || {
            let commands: Vec<_> = close_commands(true, situation().first_run.is_some()).collect();
            assert_eq!(commands, [Command::WindowClosed]);
            for c in commands { port.send(Surface::Panel, c); }
            assert!(situation().first_run.is_none() && situation().welcome_waits);
        };
        close();
        // While the test waits, the icon opens the window.
        assert!(tray_opens_window(true, situation().first_run.as_ref(), situation().welcome_waits));
        assert!(!tray_opens_window(true, None, false), "the icon opens the list by the clock otherwise");
        let mut main = MainWindow::new(None, None);
        main.sync_first_run(&situation());
        port.send(Surface::Panel, Command::WindowOpened);
        assert!(!situation().welcome_waits);
        main.sync_first_run(&situation());
        assert_eq!(main.welcome.as_ref().map(|(page, _)| &page.step), step.as_ref(), "the welcome isn't where it stood");
        assert!(main.pages.is_empty() && !main.shows_panel());

        // The window opened for a page (Settings in the icon's menu), whether
        // the engine has answered the window's opening by then or not.
        for answered in [false, true] {
            close();
            let mut main = MainWindow::new(None, None);
            if answered { port.send(Surface::Panel, Command::WindowOpened); }
            let waited = situation().welcome_waits;
            main.sync_first_run(&situation());
            main.page(views.view(&Open::Settings, &port.snapshot()).unwrap(), false);
            if !answered { port.send(Surface::Panel, Command::WindowOpened); }
            // The next frame: the welcome is on again.
            assert!(situation().first_run.is_some());
            assert!(!welcome_takes_window(Some(false), true, true), "a welcome that is back takes the window from the page");
            if !waited { assert!(main.welcome.is_some(), "answered: the welcome was there before the page"); }
            main.sync_first_run(&situation());
            assert_eq!(main.pages.len(), 1, "the page the window was opened for is gone (answered first: {answered})");
            assert_eq!(main.welcome.as_ref().map(|(page, _)| &page.step), step.as_ref());
            main.sync_first_run(&situation());
            assert_eq!(main.pages.len(), 1);
            // *Back* shows the welcome.
            main.back();
            assert!(main.pages.is_empty() && main.welcome.is_some() && !main.shows_panel());
        }

        // A new welcome takes the window, as it did.
        assert!(welcome_takes_window(Some(false), false, true));
        assert!(!welcome_takes_window(None, false, true) && !welcome_takes_window(Some(true), false, true)
            && !welcome_takes_window(Some(false), false, false));
        let port = ScriptedEngine::new("pc-plain");
        let mut main = MainWindow::new(None, None);
        main.sync_first_run(&port.snapshot().scene.situation);
        main.page(views.view(&Open::Settings, &port.snapshot()).unwrap(), false);
        port.send(Surface::Settings, Command::FirstRunAction(A::ShowAgain));
        main.sync_first_run(&port.snapshot().scene.situation);
        assert!(main.pages.is_empty() && main.welcome.is_some());
        // A choice of where the sound plays ends the wait.
        let port = ScriptedEngine::new("pc-welcome-chime");
        port.send(Surface::Panel, Command::WindowClosed);
        assert!(port.snapshot().scene.situation.welcome_waits);
        port.send(Surface::Tray, Command::StayOnThisPc);
        assert!(!port.snapshot().scene.situation.welcome_waits);
        port.send(Surface::Panel, Command::WindowOpened);
        assert!(port.snapshot().scene.situation.first_run.is_none());
    }

    #[test]
    fn escape_cancels_the_connection_from_either_welcome_page() {
        use crate::model::{samples, situation::SwitchBy};
        use crate::ui::{preview, theme::Mode};

        for (step, expected) in [
            (FirstRunStep::One, Command::CancelSwitch),
            (FirstRunStep::Two { speaker: SpeakerId::new("kitchen"), level: None, limit: 100 }, Command::CancelSwitch),
        ] {
            let port = ScriptedEngine::new("pc-plain");
            let mut scene = samples::named("pc-connecting-to-kitchen");
            scene.situation.first_run = Some(step);
            scene.situation.picking.as_mut().unwrap().by = SwitchBy::FirstRun;
            port.publish(scene);
            let snap = port.snapshot();
            let mut window = MainWindow::new(None, None);
            let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
            let mut commands = Vec::new();
            for n in 0..3 {
                let mut input = preview::input(vec2(WIDTH, 800.0), 1.0, n as f64 * 0.1);
                if n == 2 {
                    input.events.push(egui::Event::Key {
                        key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
                    });
                }
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        for ask in window.draw(ui, &snap, true, 800.0).asks {
                            if let Ask::Command(c) = ask { commands.push(c); }
                        }
                    });
                });
            }
            assert_eq!(commands, [expected]);
        }
    }

    fn desktop() -> FakeDesktop {
        let primary = Monitor {
            bounds: PxRect::new(0, 0, 1200, 900),
            work: PxRect::new(0, 0, 1200, 850),
            scale: 1.0,
            primary: true,
        };
        let other = Monitor {
            bounds: PxRect::new(-1500, 0, 0, 1200),
            work: PxRect::new(-1500, 0, 0, 1080),
            scale: 1.5,
            primary: false,
        };
        FakeDesktop {
            monitors: vec![primary, other],
            pointer: Some(PxRect::new(-50, 20, -50, 20)),
            ..Default::default()
        }
    }

    fn pointer_monitor(d: &mut FakeDesktop) -> Option<Monitor> {
        let monitors = d.monitors();
        match d.opening_monitor(&monitors) {
            std::task::Poll::Ready(m) => m,
            std::task::Poll::Pending => panic!("the fake desktop resolves immediately"),
        }
    }

    #[test]
    fn launch_activation_and_closing_with_and_without_a_tray() {
        for tray in [true, false] {
            let opts = ShellOptions::from(|_| None, tray);
            assert_eq!(activation(true, opts, false), !tray);
            assert!(activation(
                true,
                ShellOptions {
                    open_at_start: true,
                    ..opts
                },
                false
            ));
            assert!(activation(false, opts, true));
            assert!(!activation(false, opts, false));
            let mut desktop = desktop();
            let mut windows = Windows::default();
            let main = windows.open(|| MainWindow::new(None, pointer_monitor(&mut desktop)));
            let b = main.geometry.builder();
            assert_eq!(b.title.as_deref(), Some(crate::PRODUCT_NAME));
            assert_eq!(
                (b.decorations, b.taskbar, b.resizable),
                (Some(true), Some(true), Some(true))
            );
            assert_ne!(b.window_level, Some(egui::WindowLevel::AlwaysOnTop));
            windows.open(|| panic!("activation must reuse the window"));
            assert_eq!(
                foreground_commands(),
                [ViewportCommand::Minimized(false), ViewportCommand::Focus]
            );
            let port = ScriptedEngine::new("pc-plain");
            for command in close_commands(tray, false) { port.send(Surface::Panel, command); }
            if tray {
                assert_eq!(
                    port.snapshot().popup.as_ref().unwrap().what.link.as_ref(),
                    Some(&port.snapshot().window.quit)
                );
                assert_eq!(port.received(), [(Surface::Panel, Command::WindowClosed)]);
            } else {
                assert_eq!(port.received(), [(Surface::Panel, Command::Quit)]);
                assert!(port.snapshot().popup.is_none());
            }
        }
    }

    #[test]
    fn start_on_the_pointer_display_then_follow_the_panel_until_a_drag() {
        let mut d = desktop();
        let mut g = Geometry::new(None, pointer_monitor(&mut d));
        let mut native = super::super::eframe_model::Window::made(g.builder(), false);
        let cmds = g.update(900.0, &d.monitors, None, None, 1.0, 1.0);
        assert!(cmds.contains(&ViewportCommand::MinInnerSize(vec2(WIDTH, 507.0))));
        // The other screen has 720 logical points of work area.
        assert!(cmds.contains(&ViewportCommand::InnerSize(vec2(WIDTH, 688.0))));
        let pos = cmds
            .iter()
            .find_map(|c| match c {
                ViewportCommand::OuterPosition(p) => Some(*p),
                _ => None,
            })
            .unwrap();
        assert!(pos.x < 0.0 && pos.y.abs() < 0.001);
        let rect = |h| Rect::from_min_size(pos / 1.5, vec2(WIDTH + 2.0, h + TITLE_HEIGHT));
        let inner = |h| Rect::from_min_size(pos / 1.5 + vec2(1.0, TITLE_HEIGHT), vec2(WIDTH, h));
        let b = g.builder();
        let cmds = g.update(
            900.0,
            &d.monitors,
            Some(inner(688.0)),
            Some(rect(688.0)),
            1.5, 1.0,
        );
        native.frame(&b, cmds, true);
        assert!(native.visible);
        g.update(
            550.0,
            &d.monitors,
            Some(inner(688.0)),
            Some(rect(688.0)),
            1.5, 1.0,
        );
        g.update(
            550.0,
            &d.monitors,
            Some(inner(550.0)),
            Some(rect(550.0)),
            1.5, 1.0,
        );
        assert_eq!(g.chosen, None);
        g.update(
            550.0,
            &d.monitors,
            Some(inner(520.0)),
            Some(rect(520.0)),
            1.5, 1.0,
        );
        assert_eq!(g.chosen, Some(520.0));
        let cmds = g.update(
            800.0,
            &d.monitors,
            Some(inner(520.0)),
            Some(rect(520.0)),
            1.5, 1.0,
        );
        assert!(!cmds
            .iter()
            .any(|c| matches!(c, ViewportCommand::InnerSize(_))));
    }

    #[test]
    fn largest_windows_text_fits_the_work_area_and_keeps_the_chosen_height() {
        let screen = Monitor { bounds: PxRect::new(0, 0, 1366, 768), work: PxRect::new(0, 0, 1366, 720),
            scale: 2.0, primary: true };
        let mut geometry = Geometry::new(Some(480.0), Some(screen));
        let cmds = geometry.update(600.0, &[screen], None, None, 4.5, 2.25);
        assert!(cmds.contains(&ViewportCommand::InnerSize(vec2(301.0, 128.0))));
        assert_eq!(geometry.chosen, Some(480.0));
        assert!(geometry.update(600.0, &[screen], None, None, 2.0, 1.0)
            .contains(&ViewportCommand::InnerSize(vec2(WIDTH, 328.0))));
    }

    #[test]
    fn a_panel_gear_or_link_and_the_tray_open_the_ordinary_window() {
        let port = ScriptedEngine::new("kitchen-playing");
        let snap = port.snapshot();
        let views = crate::settings::views::SettingsViews::new(std::sync::Arc::new(
            crate::settings::scripted::ScriptedSettings::new(),
        ));
        let ctx = crate::ui::preview::context(
            crate::fonts::definitions(&[], &mut |_| None).0,
            crate::ui::theme::Mode::Light,
        );
        let mut windows = Windows::default();
        let new = || MainWindow::new(None, None);
        for (from_tray, target) in [
            (false, Open::SpeakerSettings(SpeakerId::new("kitchen"))),
            (false, Open::Settings),
            (true, Open::SpeakerSettings(SpeakerId::new("kitchen"))),
        ] {
            if from_tray {
                windows.flyout = Some(PanelWindow::open(None));
            } else {
                windows.open(new);
            }
            let mut at = None;
            let input = || crate::ui::preview::input(vec2(WIDTH, 900.0), 1.0, 0.0);
            let draw = |ctx: &egui::Context, windows: &mut Windows, at: &mut Option<egui::Pos2>| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        let state = if from_tray {
                            &mut windows.flyout.as_mut().unwrap().state
                        } else {
                            &mut windows.main.as_mut().unwrap().panel
                        };
                        let out = panel::show(ui, &snap.panel, state, 900.0);
                        *at = out
                            .controls
                            .iter()
                            .find(|c| c.command == Some(Command::Open(target.clone())))
                            .map(|c| c.rect.center());
                        for c in out.commands {
                            port.send(Surface::Panel, c);
                        }
                    });
            };
            let _ = ctx.run(input(), |ctx| draw(ctx, &mut windows, &mut at));
            let pos = at.unwrap();
            let mut click = input();
            click.events.push(egui::Event::PointerMoved(pos));
            for pressed in [true, false] {
                click.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let before = port.received().len();
            let _ = ctx.run(click, |ctx| draw(ctx, &mut windows, &mut at));
            assert_eq!(
                &port.received()[before..],
                &[(Surface::Panel, Command::Open(target.clone()))]
            );
            windows
                .open(new)
                .page(views.view(&target, &snap).unwrap(), false);
            assert!(windows.flyout.is_none());
            let main = windows.main.as_mut().unwrap();
            assert_eq!(main.pages.len(), 1);
            let mut back = input();
            back.events.push(egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            for raw in [input(), back] {
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::none())
                        .show(ctx, |ui| {
                            let out = main.draw(ui, &snap, true, 620.0);
                            if out.asks.iter().any(|a| matches!(a, Ask::Back)) {
                                main.back();
                            }
                        });
                });
            }
            assert!(main.pages.is_empty());
        }
        assert_eq!(snap.tray.menu[1].command, Some(Command::Open(Open::Panel)));
        let window = windows.open(new);
        let _ = ctx.run(
            crate::ui::preview::input(vec2(WIDTH, 900.0), 1.0, 0.0),
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        let natural = panel::heights(ui, &snap.panel, &window.panel).0;
                        let hint = Strip::new(ui, snap.window.strip.as_deref().unwrap(), snap.lang).height();
                        assert_eq!(window.draw(ui, &snap, false, 900.0).natural, natural);
                        assert_eq!(window.draw(ui, &snap, true, 900.0).natural, natural + hint);
                    });
            },
        );
    }
}
