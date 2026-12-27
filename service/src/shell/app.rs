//! The shell as an eframe application: the root window, which only holds
//! the others; the panel, Settings and dialogs as windows of their own,
//! drawn in the root's frames; the tray icon; a second launch.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use egui::{Frame, ViewportBuilder, ViewportCommand, ViewportId};
use windows_sys::Win32::Foundation::HWND;

use super::content::WantedGate;
use super::panel_window::{FrameOutput, PanelWindow, Step, Toggle, TrayClick};
use super::passes::{dialog_pass, DialogEscape, Passes};
use super::scroll::ScrollState;
use super::popup::{popup_builder, popup_pass, popup_rect, PopupKind, Slots};
use super::main_window::{MainWindow, Windows, OpenView};
use super::views::ViewMemory;
use super::tray::{Tray, TrayEvent};
use super::placement::PxRect;
use super::win::{self, WindowsDesktop};
use super::{app_icon, root_builder, Ask, Desktop, RootMode, ShellOptions, ViewContent, Views, WindowContent, Wiring, ROOT_TITLE};
use crate::model::command::{Command, Open, Surface};
use crate::model::port::{Port, Watch};
use crate::model::fake::ScriptedEngine;
use crate::model::Snapshot;
use crate::ui::theme::{self, Mode};

fn panel_id() -> ViewportId {
    ViewportId::from_hash_of("stream_to_speaker::shell::panel")
}

fn main_id() -> ViewportId {
    ViewportId::from_hash_of("stream_to_speaker::shell::main")
}

fn dialog_id() -> ViewportId {
    ViewportId::from_hash_of("stream_to_speaker::shell::dialog")
}

fn popup_id(kind: PopupKind, seq: u64) -> ViewportId {
    ViewportId::from_hash_of(("stream_to_speaker::shell::popup", kind, seq))
}

/// A small window that must not take the focus, while it shows.
struct OpenPopup {
    pointed: bool,
    kind: PopupKind,
    seq: u64,
    height: Option<f32>,
    /// Where it was put, once it is there (then it shows).
    rect: Option<PxRect>,
    /// The extended style bits of its window the log last named.
    style: Option<u32>,
}

/// How often the shell looks at what has no event of its own (a second
/// launch, the light or dark setting, a dialog the app wants) while
/// nothing is open.
const IDLE: Duration = Duration::from_millis(250);
/// How often the open panel redraws (the level meter).
const METER: Duration = Duration::from_millis(33);

/// Run the shell on the scripted engine in `scenario`, with the views on
/// the scripted settings and placeholder windows for the rest.
pub fn run_scripted(opts: ShellOptions, scenario: &str) -> anyhow::Result<()> {
    let engine = Arc::new(ScriptedEngine::new(scenario));
    let clock = engine.clone();
    let scripted_settings: Arc<dyn crate::settings::SettingsPort> = Arc::new(crate::settings::scripted::ScriptedSettings::new());
    let views = Box::new(crate::settings::views::SettingsViews::new(scripted_settings.clone()));
    run(
        opts,
        Wiring {
            window_height: None,
            zoom: 1.0,
            save_zoom: Box::new(|_| {}),
            save_height: Box::new(|_| {}),
            port: engine.clone(),
            views,
            contents: Box::new(super::content::SettingsContents {
                port: scripted_settings,
                open_windows_page: win::open_windows_page,
            }),
            route_opens: None,
            quit: Box::new(move |from| { engine.send(from, Command::Quit); }),
            quitting: std::rc::Rc::new(|| false),

            tick: Box::new(move || clock.tick()),
        },
    )
}

/// Run the shell on the running app: the engine as its port, the views and
/// dialogs on the app's settings, Quit through the app's own quit (which
/// gives the sound back).
pub fn run_app(app: Arc<crate::app::App>, engine: Arc<crate::engine::Engine>, opts: ShellOptions) -> anyhow::Result<()> {
    let settings: Arc<dyn crate::settings::SettingsPort> = Arc::new(crate::settings::real::AppSettings::new(app.clone()));
    let (quit, quitting) = (app.clone(), app.clone());
    let route = engine.clone();
    migrate_window_state(&app);
    let (window_height, zoom) = {
        let cfg = app.user_config.lock().unwrap();
        (cfg.window_height, cfg.window_zoom.filter(|z| (0.2..=5.0).contains(z)).unwrap_or(1.0))
    };
    run(
        opts,
        Wiring {
            window_height,
            zoom,
            save_zoom: {
                let app = app.clone();
                Box::new(move |zoom| {
                    let mut cfg = app.user_config.lock().unwrap();
                    cfg.window_zoom = Some(zoom);
                    cfg.save();
                })
            },
            save_height: {
                let app = app.clone();
                Box::new(move |height| {
                    let mut cfg = app.user_config.lock().unwrap();
                    cfg.window_height = Some(height);
                    cfg.save();
                })
            },
            port: engine,
            views: Box::new(crate::settings::views::SettingsViews::new(settings.clone())),
            contents: Box::new(super::content::SettingsContents {
                port: settings,
                open_windows_page: win::open_windows_page,
            }),
            route_opens: Some(Box::new(move |opener| route.on_open_from(opener))),
            quit: Box::new(move |from| quit.request_shutdown_from(from)),
            quitting: std::rc::Rc::new(move || quitting.is_shutting_down()),

            tick: {
                let app = app.clone();
                Box::new(move || {
                    let _ = app.retry_settings_save_if_due(std::time::Instant::now());
                })
            },
        },
    )
}

/// Run the shell until Quit.
pub fn run(opts: ShellOptions, wiring: Wiring) -> anyhow::Result<()> {
    let mut native = native_options(opts);
    let opts = opts.effective();
    log::info!(
        "shell: the panel as {:?}, the root as {:?}, tray icon {}, the ordinary window opens at start: {}",
        opts.panel,
        opts.root,
        if opts.tray { "on" } else { "off" },
        if opts.open_at_start { "yes" } else { "no" }
    );
    native.startup_cancelled = Some(wiring.quitting.clone());
    eframe::run_native(
        ROOT_TITLE,
        native,
        Box::new(move |cc| {
            crate::fonts::install(&cc.egui_ctx);
            let Wiring { window_height, save_height, zoom, save_zoom, port, views, contents, route_opens, quit, quitting, tick } = wiring;
            let desktop = WindowsDesktop::default();
            super::zoom::Zoom::install(&cc.egui_ctx, zoom, desktop.text_size());
            let ctx = cc.egui_ctx.clone();
            let activation = ctx.clone();
            crate::single_instance::wake_on_activation(move || super::wake_shell(&activation));
            let watch = port.watch(Arc::new(move || super::wake_shell(&ctx)));
            let (open_tx, open_rx) = channel::<(Surface, Open)>();
            let local_opens = route_opens.is_none();
            if let Some(route) = route_opens {
                let ctx = cc.egui_ctx.clone();
                route(Box::new(move |from, o| {
                    let _ = open_tx.send((from, o));
                    super::wake_shell(&ctx);
                }));
            }
            let root = {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                cc.window_handle().ok().and_then(|h| match h.as_raw() {
                    RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                    _ => None,
                })
            };
            let (tray_tx, tray_rx) = channel();
            Ok(Box::new(Shell {
                port,
                _watch: watch,
                views,
                memory: ViewMemory::default(),
                now: 0.0,
                contents,
                quit,
                quitting,
                tick,
                opts,
                desktop,
                root,
                frames: 0,
                mode: None,
                taskbar_mode: Mode::Light,
                looked_at: f64::NEG_INFINITY,
                monitors: Vec::new(),
                windows: Windows::default(),
                panel_scroll: ScrollState::default(),
                window_scroll: ScrollState::default(),
                dialog_scroll: ScrollState::default(),
                panel_reported: false,
                window_height,
                save_height,
                pending_height: None,
                zoom,
                save_zoom,
                toggle: Toggle::default(),
                dialog: None,
                dialog_monitor: None,
                dialog_frames: 0,
                dialog_zoom: 1.0,
                raise_dialog: false,
                password_failure: None,
                waiting: VecDeque::new(),
                wanted: WantedGate::default(),
                tray: None,
                tray_tx,
                tray_rx,
                opens: open_rx,
                popup: None,
                slots: Slots::default(),
                local_opens,
                tray_tickets: Vec::new(),
                started: false,
                first_run: None,
                welcome_waited: false,
                root_seen: None,
                closing: false,
                stall: super::StallWatch::default(),
                hang: {
                    let (ask, more) = (cc.egui_ctx.clone(), cc.egui_ctx.clone());
                    super::hang_watch::HangWatch::start(
                        move || super::wake_shell(&ask),
                        move || {
                            let root = egui::ViewportId::ROOT;
                            let asked = if more.has_requested_repaint_for(&root) { "a frame is asked for" } else { "no frame is asked for" };
                            format!("{} passes of the root window were drawn, {asked}", more.cumulative_pass_nr_for(root))
                        },
                    )
                },
            }))
        }),
    )
    .map_err(windows_error)
}

/// The windows' error as the app's own, keeping what tells a display that
/// can never draw them from one that can't right now.
fn windows_error(e: eframe::Error) -> anyhow::Error {
    let said = format!("the windows couldn't start: {e}");
    match e {
        eframe::Error::OpenGL(gl) if gl.unsupported_display() => anyhow::Error::new(super::GraphicsCantDraw).context(said),
        _ => anyhow::anyhow!(said),
    }
}

/// How long a person opening the app waits for an unavailable display.
const PERSONAL_STARTUP_PATIENCE: Duration = Duration::from_secs(20);

/// eframe's options for the windows. eframe keeps nothing on disk for
/// them: the app keeps the ordinary window's height and zoom in config.json.
fn native_options(opts: ShellOptions) -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: root_builder(opts.root).with_icon(app_icon()),
        startup_patience: opts.open_at_start.then_some(PERSONAL_STARTUP_PATIENCE),
        persist_window: false,
        storage: false,
        ..Default::default()
    }
}

/// Keep the zoom before removing the files earlier versions saved beside the log and
/// in the roaming profile where `APPDATA` points and where eframe itself
/// looked (the folder Windows reports), when the two differ.
fn migrate_window_state(app: &crate::app::App) {
    let Some(local_file) = crate::folders::old_window_state_file() else { return };
    let mut bases: Vec<std::path::PathBuf> = Vec::new();
    for base in [crate::folders::roaming_base().filter(|p| p.is_absolute()), crate::folders::known_roaming()] {
        if let Some(base) = base.filter(|b| !bases.contains(b)) {
            bases.push(base);
        }
    }
    if app.user_config.lock().unwrap().window_zoom.is_none() {
        if let Some(zoom) = crate::folders::old_window_zoom(&local_file, &bases) {
            let mut cfg = app.user_config.lock().unwrap();
            cfg.window_zoom = Some(zoom);
            if let Err(error) = cfg.try_save() {
                log::warn!("Keeping the old window settings until the zoom can be saved: {error}");
                return;
            }
        }
    }
    for roaming in &bases {
        crate::folders::remove_old_window_state(roaming, &local_file);
    }
}

struct Shell {
    port: Arc<dyn crate::model::port::Port>,
    _watch: Watch,
    views: Box<dyn Views>,
    /// Pages remembered when the ordinary window closes.
    memory: ViewMemory<OpenView>,
    /// This frame's time, in egui's seconds.
    now: f64,
    contents: Box<dyn super::Contents>,
    quit: Box<dyn Fn(Surface)>,
    quitting: std::rc::Rc<dyn Fn() -> bool>,
    tick: Box<dyn Fn()>,
    opts: ShellOptions,
    desktop: WindowsDesktop,
    /// The root window's handle.
    root: Option<isize>,
    frames: u64,
    mode: Option<Mode>,
    taskbar_mode: Mode,
    /// When the settings were last read, in egui's seconds.
    looked_at: f64,
    monitors: Vec<super::placement::Monitor>,
    windows: Windows,
    panel_scroll: ScrollState,
    window_scroll: ScrollState,
    dialog_scroll: ScrollState,
    panel_reported: bool,
    window_height: Option<f32>,
    save_height: Box<dyn Fn(f32)>,
    pending_height: Option<(f32, f64)>,
    zoom: f32,
    save_zoom: Box<dyn Fn(f32)>,
    toggle: Toggle,
    dialog: Option<Box<dyn WindowContent>>,
    dialog_monitor: Option<super::placement::Monitor>,
    dialog_frames: u8,
    dialog_zoom: f32,
    raise_dialog: bool,
    password_failure: Option<u64>,
    /// Dialogs asked for while one was open.
    waiting: VecDeque<Box<dyn WindowContent>>,
    wanted: WantedGate,
    tray: Option<Tray>,
    tray_tx: Sender<TrayEvent>,
    tray_rx: Receiver<TrayEvent>,
    /// Navigation commands from other surfaces, through the engine.
    opens: Receiver<(Surface, Open)>,
    popup: Option<OpenPopup>,
    slots: Slots,
    local_opens: bool,
    /// Places picked in the tray's menu, until the engine has answered.
    tray_tickets: Vec<crate::model::command::Ticket>,
    started: bool,
    /// The previous scene, to raise the window when first run is requested again.
    first_run: Option<bool>,
    /// The last situation said a test chime of the welcome waits for the
    /// window.
    welcome_waited: bool,
    /// The root window's visibility and extended style bits the log last
    /// named.
    root_seen: Option<(bool, u32)>,
    closing: bool,
    /// eframe's word that a window hasn't been drawn for a while.
    stall: super::StallWatch,
    /// Writes to the log where this thread is when it stops drawing.
    hang: super::hang_watch::HangWatch,
}

impl Shell {
    fn root_hwnd(&self) -> Option<HWND> {
        self.root.map(|h| h as HWND)
    }

    /// The root stays out of sight: hidden, or a pixel no one can reach.
    fn keep_root_away(&mut self) {
        let Some(root) = self.root_hwnd() else { return };
        match self.opts.root {
            RootMode::Hidden => {
                if self.frames >= 2 && win::is_visible(root) {
                    win::hide(root);
                }
            }
            RootMode::ToolWindow => {
                if self.frames == 1 {
                    if let Some(keep) = super::ShellWindow::Root(RootMode::ToolWindow).kept_style() {
                        win::keep_ex_style(root, keep);
                    }
                }
            }
        }
        // Whether it stays as it was made (hidden, or out of Alt+Tab and
        // never active), after the shell set it and after Windows showed it.
        let seen = (win::is_visible(root), win::ex_style(root));
        if self.root_seen != Some(seen) {
            log::info!(
                "shell: the root window is {} (its style: {}){}",
                if seen.0 { "shown" } else { "hidden" },
                super::ex_style_words(seen.1),
                if self.root_seen.is_some() { ", changed" } else { "" }
            );
            self.root_seen = Some(seen);
        }
    }

    /// Follow Windows’ text size and colours while the app is running.
    fn follow_settings(&mut self, ctx: &egui::Context, now: f64) {
        if now - self.looked_at < 1.0 {
            return;
        }
        self.looked_at = now;
        super::zoom::Zoom::get(ctx).set_text_size(ctx, self.desktop.text_size());
        let (mode, taskbar) = self.desktop.modes();
        if self.mode != Some(mode) {
            self.mode = Some(mode);
            ctx.set_theme(if mode.is_dark() { egui::Theme::Dark } else { egui::Theme::Light });
            theme::apply(ctx, mode);
        }
        theme::follow_motion(ctx, self.desktop.animations_enabled());
        self.taskbar_mode = taskbar;
        if self.windows.main.is_some() || self.popup.is_some() || self.monitors.is_empty() {
            self.monitors = self.desktop.monitors();
        }
        if let Some(tray) = &self.tray { tray.location(&self.monitors).set(ctx); }
    }

    fn sync_tray(&mut self, ctx: &egui::Context, snap: &Snapshot, stalled: bool) {
        if !self.opts.tray {
            return;
        }
        let stalled = stalled.then(|| (snap.lang, crate::watcher::can_restart()));
        match &mut self.tray {
            Some(tray) => tray.sync(&snap.tray, stalled, self.taskbar_mode),
            None => {
                let wake = ctx.clone();
                match Tray::new(&snap.tray, stalled, self.taskbar_mode, self.tray_tx.clone(), move || super::wake_shell(&wake)) {
                    Ok(t) => { t.location(&self.monitors).set(ctx); self.tray = Some(t); }
                    Err(e) => {
                        // Nothing to open the panel from: it becomes a
                        // window of its own.
                        log::warn!("no tray icon: {e:#}");
                        self.opts = ShellOptions { tray: false, ..self.opts }.effective();
                    }
                }
            }
        }
    }

    /// Open the panel, or give it the focus if it is open; `why` is for
    /// the log.
    fn open_panel(&mut self, ctx: &egui::Context, icon: Option<super::placement::PxRect>, why: &str) {
        let snap = self.port.snapshot();
        let situation = &snap.scene.situation;
        if super::main_window::tray_opens_window(self.opts.tray, situation.first_run.as_ref(), situation.welcome_waits) {
            self.open_window(ctx, true);
            return;
        }
        self.reveal_dialog();
        match &self.windows.flyout {
            Some(p) if p.shown() => {
                log::info!("panel: focusing it ({why})");
                ctx.send_viewport_cmd_to(panel_id(), ViewportCommand::Focus);
            }
            Some(_) => {}
            None => {
                let icon = icon.or_else(|| self.tray.as_ref().and_then(|t| t.rect()));
                match icon {
                    Some(r) => log::info!("panel: opening ({why}; the tray icon is {r})"),
                    None => log::info!("panel: opening ({why}; no tray icon)"),
                }
                self.windows.flyout = Some(PanelWindow::open(icon));
                self.panel_scroll = ScrollState::default();
                // Opened with the mouse: the focus ring waits for a key.
                crate::ui::look::set_focus_visible(ctx, false);
            }
        }
    }

    fn open_window(&mut self, ctx: &egui::Context, home: bool) {
        self.reveal_dialog();
        let already_open = self.windows.main.is_some();
        if !already_open {
            self.window_scroll = ScrollState::default();
            self.port.send(Surface::Panel, Command::WindowOpened);
            crate::ui::look::set_focus_visible(ctx, false);
            self.monitors = self.desktop.monitors();
        }
        let window = self.windows.open(|| {
            let mut w = MainWindow::new(self.window_height, None);
            w.pages = self.memory.reopen(self.now, |(v, _)| v.holds_unused_text());
            w
        });
        window.sync_first_run(&self.port.snapshot().scene.situation);
        if home { window.home(); }
        if already_open {
            for c in super::main_window::foreground_commands() { ctx.send_viewport_cmd_to(main_id(), c); }
        }
        ctx.request_repaint();
    }

    fn show_view(&mut self, ctx: &egui::Context, view: Box<dyn ViewContent>, push: bool) {
        self.open_window(ctx, false);
        self.windows.main.as_mut().unwrap().page(view, push);
    }

    fn close_panel(&mut self, why: &str) {
        self.windows.flyout = None;
        log::info!("flyout: closed ({why})");
    }

    /// Tell the engine whether the panel is in view (then a pop-up by the
    /// clock would only repeat it): the flyout, or the window showing it.
    fn report_panel(&mut self) {
        let open = self.windows.flyout.is_some() || self.windows.main.as_ref().is_some_and(MainWindow::shows_panel);
        if self.panel_reported != open {
            self.port.send(Surface::Panel, Command::PanelShown(open));
            self.panel_reported = open;
        }
    }

    fn save_window_height(&mut self, flush: bool) {
        if let Some((height, at)) = self.pending_height {
            if flush || self.now - at >= 0.5 {
                (self.save_height)(height);
                self.pending_height = None;
            }
        }
    }

    fn close_window(&mut self) {
        let first_run = self.port.snapshot().scene.situation.first_run.is_some();
        if self.windows.close(&mut self.memory, self.now, first_run) {
            self.report_panel();
            self.save_window_height(true);
            for command in super::main_window::close_commands(self.opts.tray, first_run) {
                if command == Command::Quit { self.quit_now(Surface::Panel); }
                else { self.port.send(Surface::Panel, command); }
            }
        }
    }

    fn quit_now(&mut self, from: Surface) {
        if !self.closing {
            self.closing = true;
            (self.quit)(from);
        }
    }

    fn reveal_dialog(&mut self) {
        self.wanted.reopen();
        self.raise_dialog = true;
        self.dialog_monitor = None;
    }

    fn open_dialog(&mut self, content: Box<dyn WindowContent>) {
        if content.credential() {
            if let Some(other) = self.dialog.take() {
                if !other.connection_prompt() { self.waiting.push_front(other); }
            }
        } else if self.dialog.is_some() {
            self.waiting.push_back(content);
            return;
        }
        self.dialog = Some(content);
        self.dialog_scroll = ScrollState::default();
        self.dialog_frames = 0;
        self.dialog_monitor = None;
        self.raise_dialog = true;
    }

    fn dismiss_connection_prompt(&mut self) {
        if self.dialog.as_ref().is_some_and(|d| d.connection_prompt()) {
            if let Some(mut old) = self.dialog.take() { old.closed(); }
            let still = self.contents.wanted().map(|(key, _)| key);
            self.wanted.closed(still.as_deref());
            self.dialog = self.waiting.pop_front();
            self.dialog_frames = 0;
            self.dialog_monitor = None;
            self.dialog_scroll = ScrollState::default();
        }
    }

    /// Open what `open` asks for: the panel, one of its views (over the one
    /// showing with `push`), a dialog, or something outside the app.
    /// `from_window`: asked in the panel or Settings.
    fn open(&mut self, ctx: &egui::Context, open: &Open, snap: &Snapshot, from_window: bool, push: bool) {
        if matches!(open, Open::Panel) {
            self.open_window(ctx, true);
            return;
        }
        let redirected = super::content::pair_from_outside(open, snap, from_window);
        let open = redirected.as_ref().unwrap_or(open);
        if let Some(view) = super::content::open_view(&*self.views, &*self.contents, open, snap, from_window) {
            self.show_view(ctx, view, push);
            return;
        }
        // A dialog, or something outside the app.
        if let Some(dialog) = self.contents.open(open, snap, from_window) {
            self.open_dialog(dialog);
        }
    }

    /// Do what a command asks of the windows; send the rest to the engine.
    fn route(&mut self, ctx: &egui::Context, from: Surface, command: Command, snap: &Snapshot) {
        let window = matches!(from, Surface::Panel | Surface::Settings);
        if matches!(command, Command::Switch { .. } | Command::SwitchOutput(_) | Command::PlayTakingOver(_)
            | Command::TryAgain(_) | Command::StayOnThisPc | Command::CancelSwitch) {
            self.password_failure = snap.scene.situation.pick_failed.as_ref().and_then(|f| f.password_request);
            self.dismiss_connection_prompt();
        }
        use super::content::ShellAction;
        let command = match super::content::shell_action(&*self.contents, from, command, snap) {
            ShellAction::Window => return self.open_window(ctx, true),
            ShellAction::Quit => return self.quit_now(from),
            ShellAction::Password(dialog) => {
                self.port.send(from, Command::CancelSwitch);
                self.open_dialog(dialog);
                return;
            }
            ShellAction::Dispatch(command) => command,
        };
        match command {
            Command::Open(open) => {
                self.port.send(from, Command::Open(open.clone()));
                if self.local_opens { self.open(ctx, &open, snap, window, false); }
            }
            Command::FirstRunAction(crate::model::command::FirstRunAction::ShowAgain) => {
                self.port.send(from, command);
                if snap.scene.situation.first_run.is_some() { self.open_window(ctx, true); }
            }
            command => {
                let pick = matches!(command, Command::Switch { .. } | Command::PlayTakingOver(_));
                let ticket = self.port.send(from, command);
                if pick && from == Surface::Tray {
                    self.tray_tickets.push(ticket);
                }
            }
        }
    }

    fn dialog_builder(&mut self, zoom: f32, content: &dyn WindowContent, snap: &Snapshot) -> ViewportBuilder {
        let (wanted, minimum) = content.sizes();
        if self.dialog_monitor.is_none() {
            let screens = self.desktop.monitors();
            if let std::task::Poll::Ready(m) = self.desktop.opening_monitor(&screens) {
                self.dialog_monitor = m;
            }
        }
        super::dialog_viewport(self.dialog_monitor, zoom, wanted, minimum, content.credential())
            .with_title(content.title(snap))
            .with_icon(app_icon())
    }

    /// Draw the flyout and send its panel actions once per frame.
    fn panel_frame(&mut self, ctx: &egui::Context, snap: &Snapshot, now: f64, escape: &mut DialogEscape) -> Vec<Ask> {
        let Some(panel) = self.windows.flyout.as_mut() else { return Vec::new() };
        let mode = self.opts.panel;
        let desktop = &mut self.desktop;
        let builder = panel.builder(mode);
        let mut frame = FrameOutput::default();
        ctx.show_viewport_immediate(panel_id(), builder, |ctx, _class| {
            if self.dialog.is_some() {
                escape.take_from_parent(ctx);
                panel.forget_focus();
            }
            self.panel_scroll.apply(ctx);
            let t = theme::Theme::of(ctx);
            panel.pass(ctx, &mut frame, mode, desktop, |ctx, panel| {
                egui::CentralPanel::default().frame(Frame::none().fill(t.c.surface).stroke(t.card_stroke()))
                    .show(ctx, |ui| panel.everyday(ui, snap)).inner
            });
            ctx.request_repaint_after(METER);
        });
        match frame.step {
            Step::Show => {}
            Step::CloseOnBlur => {
                // Who has the foreground now tells a click in another
                // window from a press on the tray icon.
                if self.toggle.lost_focus_to(self.desktop.foreground().as_ref(), now) {
                    self.close_panel("it lost the focus");
                }
            }
            Step::Close if frame.passes.asked_to_close => self.close_panel("its window was asked to close"),
            Step::Close => {
                if snap.scene.situation.can_cancel_connection() || self.dialog.as_ref().is_some_and(|d| d.connection_prompt()) {
                    frame.passes.commands.push(Command::CancelSwitch);
                }
                self.close_panel("Esc");
            }
            Step::Wait => {}
        }
        self.send_panel(ctx, snap, &mut frame);
        frame.passes.asks
    }

    fn send_panel(&mut self, ctx: &egui::Context, snap: &Snapshot, frame: &mut FrameOutput) {
        frame.route_panel(|from, command| self.route(ctx, from, command, snap));
    }

    fn window_frame(&mut self, ctx: &egui::Context, snap: &Snapshot, escape: &mut DialogEscape) -> Vec<Ask> {
        let Some(window) = self.windows.main.as_mut() else { return Vec::new() };
        let mut frame = FrameOutput::default();
        let passes = &mut frame.passes;
        let monitors = &self.monitors;
        if !window.geometry.shown && window.geometry.target_monitor.is_none() {
            match self.desktop.opening_monitor(monitors) {
                std::task::Poll::Ready(m) => window.geometry.target_monitor = m,
                std::task::Poll::Pending => { ctx.request_repaint_after(METER); return Vec::new(); }
            }
        }
        ctx.show_viewport_immediate(main_id(), window.geometry.builder(), |ctx, _| {
            if self.dialog.is_some() { escape.take_from_parent(ctx); }
            self.window_scroll.apply(ctx);
            passes.notice_close(ctx);
            let t = theme::Theme::of(ctx);
            let (inner, outer, minimized) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect, i.viewport().minimized));
            window.minimized = minimized.unwrap_or(false);
            let body = egui::CentralPanel::default().frame(Frame::none().fill(t.c.surface)).show(ctx, |ui| {
                window.draw(ui, snap, self.opts.tray, ui.available_height())
            }).inner;
            if passes.end(ctx, false, body.commands, body.asks) && !passes.asked_to_close {
                for c in window.geometry.update(body.natural, monitors, inner, outer, ctx.pixels_per_point(), ctx.zoom_factor()) {
                    ctx.send_viewport_cmd(c);
                }
            }
            ctx.request_repaint_after(METER);
        });
        if let Some(h) = window.geometry.chosen.filter(|h| Some(*h) != self.window_height) {
            self.window_height = Some(h);
            self.pending_height = Some((h, self.now));
        }
        if passes.asked_to_close { self.close_window(); return Vec::new(); }
        self.send_panel(ctx, snap, &mut frame);
        frame.passes.asks
    }

    /// Draw the small windows that must not take the focus; place a new
    /// one, then show it without activating it.
    fn popup_frames(&mut self, ctx: &egui::Context, snap: &Snapshot) {
        let content = self.slots.current(snap);
        if let Some(old) = self.popup.as_ref().filter(|p| p.pointed && content.is_none_or(|c| (p.kind, p.seq) != (c.kind, c.seq))) {
            self.port.send(Surface::Notification, Command::PopupPointed { seq: old.seq, inside: false });
        }
        let Some(content) = content else { self.popup = None; return };
        let (kind, seq) = (content.kind, content.seq);
        if self.popup.as_ref().is_none_or(|p| (p.kind, p.seq) != (kind, seq)) {
            self.popup = Some(OpenPopup { pointed: false, kind, seq, height: None, rect: None, style: None });
        }
        let p = self.popup.as_mut().unwrap();
        let initial_size = egui::vec2(super::popup::WIDTH, 160.0);
        let id = popup_id(kind, seq);
        if let Some(height) = p.height {
            let size = egui::vec2(super::popup::WIDTH, height);
            let icon = self.tray.as_ref().and_then(|t| t.rect());
            let under = self.windows.flyout.as_ref().and_then(|p| p.rect());
            if let Some(rect) = popup_rect(&self.desktop.monitors(), icon, size, under, ctx.zoom_factor()) {
                if p.rect != Some(rect) && self.desktop.place_popup(kind.title(), rect) {
                    p.rect = Some(rect);
                    ctx.send_viewport_cmd_to(id, ViewportCommand::Visible(true));
                }
            }
        }
        if let Some(style) = self.desktop.popup_ex_style(kind.title()).filter(|s| Some(*s) != p.style) {
            log::debug!("{}: {}", kind.title(), super::ex_style_words(style));
            p.style = Some(style);
        }
        let mut passes = Passes::default();
        ctx.show_viewport_immediate(id, popup_builder(kind, initial_size, p.rect.is_some()).with_icon(app_icon()), |ctx, _| {
            let inside = ctx.input(|i| i.pointer.hover_pos().is_some_and(|pos| i.screen_rect().contains(pos)));
            if kind == PopupKind::Notification && p.pointed != inside {
                p.pointed = inside;
                self.port.send(Surface::Notification, Command::PopupPointed { seq, inside });
            }
            p.height = Some(popup_pass(ctx, &mut passes, content, snap.lang));
        });
        if let Some(command) = passes.commands.into_iter().next() {
            if let Some((from, command)) = self.slots.take_action(command) {
                self.route(ctx, from, command, snap);
            }
            self.popup = None;
        }
    }

    /// Do what a view or a window's content asked.
    fn answer(&mut self, ctx: &egui::Context, ask: Ask, snap: &Snapshot, sent: &mut Vec<(Surface, Command)>) {
        match ask {
            Ask::Command(c) => sent.push((Surface::Panel, c)),
            Ask::Dialog(d) => self.open_dialog(d),
            Ask::OpenPanel => self.open_window(ctx, true),
            Ask::View(v) => self.show_view(ctx, v, true),
            Ask::Open(o) => self.open(ctx, &o, snap, true, true),
            Ask::Back => {
                if let Some(w) = &mut self.windows.main { w.back(); }
            }
        }
    }

    /// Draw the dialog; what it asks.
    fn dialog_frame(&mut self, ctx: &egui::Context, snap: &Snapshot, escape: &mut DialogEscape) -> Vec<Ask> {
        let Some(mut content) = self.dialog.take() else { return Vec::new() };
        let builder = self.dialog_builder(ctx.zoom_factor(), content.as_ref(), snap);
        let mut passes = Passes::default();
        ctx.show_viewport_immediate(dialog_id(), builder, |ctx, _class| {
            if self.raise_dialog {
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                for cmd in super::main_window::foreground_commands() { ctx.send_viewport_cmd(cmd); }
                self.raise_dialog = false;
                self.dialog_frames = 0;
            }
            super::position_dialog(ctx, self.dialog_monitor.as_ref(), content.sizes().0, &mut self.dialog_frames, &mut self.dialog_zoom);
            escape.deliver(ctx);
            self.dialog_scroll.apply(ctx);
            dialog_pass(ctx, &mut passes, content.as_mut(), snap);
        });
        if passes.asked_to_close && !passes.done {
            passes.asked_to_close = content.request_close();
        }
        if !passes.ends_the_window() {
            self.dialog = Some(content);
        } else {
            let still = self.contents.wanted().map(|(k, _)| k);
            self.wanted.closed(still.as_deref());
            self.dialog_scroll = ScrollState::default();
            self.dialog_monitor = None;
            self.dialog_frames = 0;
            self.dialog = self.waiting.pop_front();
        }
        passes.asks
    }
}

impl eframe::App for Shell {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // The root is a transparent pixel; every other window paints its
        // own background.
        [0.0; 4]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames += 1;
        self.hang.frame();
        let personal = super::zoom::Zoom::get(ctx).personal;
        if self.zoom != personal {
            self.zoom = personal;
            (self.save_zoom)(self.zoom);
        }
        self.now = ctx.input(|i| i.time);
        let stalled = eframe::drawing_stalled();
        if let Some((level, line)) = self.stall.note(stalled.as_ref().map(|s| (s.window.as_str(), s.undrawn_for, s.failed_tries))) {
            log::log!(level, "{line}");
        }
        if self.closing || (self.quitting)() {
            self.hang.stop();
            self.save_window_height(true);
            self.closing = true;
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
            return;
        }
        let now = ctx.input(|i| i.time);
        (self.tick)();
        self.keep_root_away();
        self.follow_settings(ctx, now);
        let mut snap = self.port.snapshot();
        if snap.scene.situation.picking.is_none() && self.dialog.as_ref().is_some_and(|d| d.connection_prompt()) {
            super::content::with_connection_prompt(&mut snap);
        }
        let first_run = snap.scene.situation.first_run.is_some();
        // A new welcome takes the window. One that is back for a test chime
        // left unanswered came with the window the person opened: it goes
        // under what they opened it for, and opens nothing by itself.
        if super::main_window::welcome_takes_window(self.first_run, self.welcome_waited, first_run) {
            self.open_window(ctx, true);
        }
        self.first_run = Some(first_run);
        self.welcome_waited = snap.scene.situation.welcome_waits;

        let mut sent: Vec<(Surface, Command)> = Vec::new();
        while let Ok(ev) = self.tray_rx.try_recv() {
            let open = self.windows.flyout.is_some();
            match ev {
                TrayEvent::Press => {
                    log::info!("tray: left button down on the icon (the panel is {})", if open { "open" } else { "closed" });
                    self.toggle.press(open, now)
                }
                TrayEvent::DoublePress => {
                    log::info!("tray: left button down again on the icon, a double click (the panel is {})", if open { "open" } else { "closed" });
                    self.toggle.double_press(open, now)
                }
                TrayEvent::Release(rect) => {
                    let click = self.toggle.release(open, now);
                    log::info!("tray: left button up on the icon ({rect}): {click:?}");
                    match click {
                        TrayClick::Open => self.open_panel(ctx, Some(rect), "a click on the tray icon"),
                        TrayClick::Close if self.dialog.is_some() => self.open_panel(ctx, Some(rect), "a dialog is open"),
                        TrayClick::Close => self.close_panel("a click on the tray icon"),
                        TrayClick::Nothing => {}
                        TrayClick::Keep => {
                            if let Some(p) = &mut self.windows.flyout {
                                p.forget_focus();
                            }
                            self.open_panel(ctx, None, "a double click on the tray icon");
                        }
                    }
                }
                TrayEvent::Menu(id) if id.0 == super::tray::RESTART_ITEM => {
                    if crate::watcher::request_restart() {
                        self.quit_now(Surface::Tray);
                    }
                }
                TrayEvent::Menu(id) => {
                    if let Some(c) = self.tray.as_ref().and_then(|t| t.command(&id)) {
                        sent.push((Surface::Tray, c));
                    }
                }
            }
        }
        for (from, c) in sent.drain(..) {
            self.route(ctx, from, c, &snap);
        }
        if self.closing {
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
            return;
        }
        self.sync_tray(ctx, &snap, stalled.is_some());
        // From other surfaces, through the engine.
        while let Ok((from, open)) = self.opens.try_recv() {
            self.open(ctx, &open, &snap, matches!(from, Surface::Panel | Surface::Settings), false);
        }
        // A place picked in the tray's menu that only the window may play
        // (a receiver that announces another speaker's identity): the
        // panel, where it can be picked.
        let mut refused = false;
        self.tray_tickets.retain(|t| match t.try_outcome() {
            Some(o) => {
                refused |= matches!(o.result, Err(crate::model::command::Refusal::OnlyFromWindow { .. }));
                false
            }
            None => true,
        });
        if refused {
            self.open_panel(ctx, None, "a place picked in the tray's menu can only be picked in it");
        }
        // A personal launch, including first run, opens or raises the ordinary window.
        if super::main_window::activation(!self.started, self.opts, crate::single_instance::take_activation()) {
            self.open_window(ctx, false);
        }
        self.started = true;
        // The dialog the app needs now (a TV's code), by itself.
        if let Some((key, content)) = self.contents.wanted() {
            let occupied = self.dialog.as_ref().is_some_and(|d| self.wanted.blocks_request(&key, d.as_ref(), content.as_ref()));
            if self.wanted.admit(Some(&key), occupied) {
                self.open_dialog(content);
            }
        } else {
            self.wanted.admit(None, self.dialog.is_some());
        }

        // Some receivers first disclose their password in the handshake.
        // Offer the dialog once for this failed local pick.
        if let Some(failure) = &snap.scene.situation.pick_failed {
            if failure.password_request.is_some() && failure.password_request != self.password_failure {
                self.password_failure = failure.password_request;
                if let Some(dialog) = self.contents.open(&Open::Pair(failure.speaker.clone()), &snap, true) {
                    self.open_dialog(dialog);
                }
            }
        }

        self.popup_frames(ctx, &snap);
        let mut escape = DialogEscape::default();
        let mut asks = self.panel_frame(ctx, &snap, now, &mut escape);
        asks.extend(self.window_frame(ctx, &snap, &mut escape));
        asks.extend(self.dialog_frame(ctx, &snap, &mut escape));
        for a in asks {
            self.answer(ctx, a, &snap, &mut sent);
        }
        for (from, c) in sent {
            self.route(ctx, from, c, &snap);
        }
        self.report_panel();
        self.save_window_height(false);
        ctx.request_repaint_after(IDLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_personal_launch_bounds_display_startup_even_without_a_tray() {
        for tray in [true, false] {
            let sign_in = ShellOptions::from(|_| None, tray);
            let personal = ShellOptions { open_at_start: true, ..sign_in };
            assert_eq!(native_options(personal).startup_patience, Some(PERSONAL_STARTUP_PATIENCE));
            assert_eq!(native_options(sign_in).startup_patience, None);
        }
    }

    #[test]
    fn graphics_that_cant_draw_the_windows_are_told_from_other_window_errors() {
        use crate::watcher::{start_failure, StartFailure};
        use eframe::egui_glow::PainterError;
        for unsupported in [PainterError::UnsupportedVersion, PainterError::TextureLimit] {
            let e = windows_error(eframe::Error::OpenGL(unsupported));
            assert_eq!(start_failure(&e), StartFailure::Graphics);
            assert!(format!("{e:#}").starts_with("the windows couldn't start: "), "{e:#}");
        }
        let e = windows_error(eframe::Error::OpenGL(PainterError::Driver("the driver said no".into())));
        assert_eq!(start_failure(&e), StartFailure::Other);
    }

    #[test]
    fn eframe_keeps_nothing_on_disk_for_the_windows() {
        for root in [RootMode::Hidden, RootMode::ToolWindow] {
            let options = native_options(ShellOptions { root, ..ShellOptions::from(|_| None, true) });
            // No store: no folder of eframe's own, no file read back, no
            // saved window settings put onto the root.
            assert!(!options.storage, "{root:?}");
            assert!(!options.persist_window, "{root:?}");
            assert_eq!(options.persistence_path, None, "{root:?}");
        }
    }
}
