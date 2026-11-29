//! Note that this file contains code very similar to [`super::wgpu_integration`].
//! When making changes to one you often also want to apply it to the other.
//!
//! This is also very complex code, and not very pretty.
//! There is a bunch of improvements we could do,
//! like removing a bunch of `unwraps`.
//!
//! ## Changed from eframe 0.29.1 as published
//!
//! On Windows the display driver may refuse to make the OpenGL context
//! current on a window (`wglMakeCurrent` returns FALSE, with GetLastError
//! often 0) or to show a frame (`SwapBuffers`), for a moment or for longer:
//! while a display sleeps, wakes or is re-enumerated, while the session is
//! remote, while the driver restarts. Published eframe `unwrap`s every context
//! switch, so one refusal ended the app. Here:
//!
//! - The one context stays a `PossiblyCurrentContext` for good and moves
//!   between surfaces with `make_current(&self, ..)`, so a refused switch
//!   leaves it alive (the consuming `NotCurrentContext::make_current` dropped
//!   it, and every texture in it, when it failed). Which surface it is current
//!   on is remembered, so a switch to that surface again costs nothing.
//! - A window whose switch or swap fails skips that frame; its texture
//!   changes wait for the next frame drawn in any window; it is tried again
//!   after a wait, with a new surface now and then (see [`super::gl_recovery`]).
//!   Its ui still runs: egui requires the callback of every immediate viewport
//!   it shows to run. Input for its old picture is discarded until a frame is shown.
//! - The context is made not current before the surface it is current on is
//!   dropped: a device context must not be released while a rendering context
//!   is current on it (Microsoft's "Rendering Context Functions").
//! - A run of failures is told in the log when it starts and again every
//!   minute it lasts; [`drawing_stalled`] tells the app when a window that
//!   should be shown has gone undrawn for 10 s.
//! - The event loop retries display setup, the root surface and the painter
//!   until the first window can draw.
//! - A resize makes no context switch on Windows, where WGL surfaces follow
//!   their window's size by themselves.
//! - Windows' fallible window and monitor reads supply egui's viewport
//!   rectangles. A display change leaves the last readable geometry in place.
//! - A window that showed only its clear colour, at this size, is drawn
//!   again only when that changes, or after a minute (a display reset may
//!   have lost its picture); a minimized (zero-size) one is not drawn.
//! - Each new surface gets its swap interval once the context is first
//!   current on it, also when its first switch was refused.
//! - `NativeOptions::storage` turns the store on disk off altogether, and
//!   saved window settings are read only when `persist_window` is set.

#![allow(clippy::undocumented_unsafe_blocks)]

use std::{cell::RefCell, num::NonZeroU32, rc::Rc, sync::Arc, time::Instant};

use egui_winit::ActionRequested;
use glutin::{
    config::GlConfig,
    display::GetGlDisplay,
    prelude::{GlDisplay, PossiblyCurrentGlContext},
    surface::GlSurface,
};
use raw_window_handle::HasWindowHandle;
use winit::{
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

use ahash::{HashMap, HashSet};
use egui::{
    DeferredViewportUiCallback, ImmediateViewport, ViewportBuilder, ViewportClass, ViewportId,
    ViewportIdMap, ViewportIdPair, ViewportInfo, ViewportOutput,
};
#[cfg(feature = "accesskit")]
use egui_winit::accesskit_winit;

use crate::{
    native::epi_integration::EpiIntegration, App, AppCreator, CreationContext, NativeOptions,
    Result, Storage,
};

use super::{
    epi_integration, event_loop_context,
    gl_recovery::{
        needs_drawing, queue_textures, ready_commands, repaint_delay, upload_pending, Attempt, BlankFrame, DrawHealth,
        InjectedFailures, Report, StartupRetry,
    },
    winit_integration::{create_egui_context, EventResult, UserEvent, WinitApp},
};

// ----------------------------------------------------------------------------
// Types:

pub struct GlowWinitApp<'app> {
    repaint_proxy: Arc<egui::mutex::Mutex<EventLoopProxy<UserEvent>>>,
    app_name: String,
    native_options: NativeOptions,
    starting: Option<Starting>,
    setup_health: DrawHealth,
    startup_retry: Option<StartupRetry<crate::Error>>,
    #[cfg(debug_assertions)]
    refuse_first_setup: bool,
    root_builder: Option<ViewportBuilder>,
    running: Option<GlowWinitRunning<'app>>,

    // Note that since this `AppCreator` is FnOnce we are currently unable to support
    // re-initializing the `GlowWinitRunning` state on Android if the application
    // suspends and resumes.
    app_creator: Option<AppCreator<'app>>,
}

/// Kept across retries before the first app window can draw.
struct Starting {
    glutin: GlutinWindowContext,
    storage: Option<Box<dyn Storage>>,
}

/// State that is initialized when the application is first starts running via
/// a Resumed event. On Android this ensures that any graphics state is only
/// initialized once the application has an associated `SurfaceView`.
struct GlowWinitRunning<'app> {
    integration: EpiIntegration,
    app: Box<dyn 'app + App>,

    // These needs to be shared with the immediate viewport renderer, hence the Rc/Arc/RefCells:
    glutin: Rc<RefCell<GlutinWindowContext>>,

    // NOTE: one painter shared by all viewports.
    painter: Rc<RefCell<egui_glow::Painter>>,
}

/// This struct will contain both persistent and temporary glutin state.
///
/// Platform Quirks:
/// * Microsoft Windows: requires that we create a window before opengl context.
/// * Android: window and surface should be destroyed when we receive a suspend event. recreate on resume event.
///
/// winit guarantees that we will get a Resumed event on startup on all platforms.
/// * Before Resumed event: `gl_config`, `gl_context` can be created at any time. on windows, a window must be created to get `gl_context`.
/// * Resumed: `gl_surface` will be created here. `window` will be re-created here for android.
/// * Suspended: on android, we drop window + surface.  on other platforms, we don't get Suspended event.
///
/// The setup is divided between the `new` fn and `on_resume` fn. we can just assume that `on_resume` is a continuation of
/// `new` fn on all platforms. only on android, do we get multiple resumed events because app can be suspended.
struct GlutinWindowContext {
    egui_ctx: egui::Context,

    gl_config: glutin::config::Config,

    max_texture_side: Option<usize>,

    gl: GlState,

    /// Texture changes not drawn yet, because the frame they came with
    /// wasn't: the next frame drawn in any window takes them (the windows
    /// share one context, so one set of textures). Superseded uploads
    /// are discarded (see [`queue_textures`]).
    pending_textures: egui::TexturesDelta,

    viewports: ViewportIdMap<Viewport>,
    viewport_from_window: HashMap<WindowId, ViewportId>,
    window_from_viewport: ViewportIdMap<WindowId>,

    focused_viewport: Option<ViewportId>,
}

struct Viewport {
    ids: ViewportIdPair,
    class: ViewportClass,
    builder: ViewportBuilder,
    deferred_commands: Vec<egui::viewport::ViewportCommand>,
    info: ViewportInfo,
    actions_requested: HashSet<egui_winit::ActionRequested>,

    /// The user-callback that shows the ui.
    /// None for immediate viewports.
    viewport_ui_cb: Option<Arc<DeferredViewportUiCallback>>,

    // These three live and die together.
    // TODO(emilk): clump them together into one struct!
    gl_surface: Option<glutin::surface::Surface<glutin::surface::WindowSurface>>,
    window: Option<Arc<Window>>,
    egui_winit: Option<egui_winit::State>,

    /// How drawing this window went lately.
    draw: DrawHealth,

    /// Its requested frame is entirely transparent (the background root).
    transparent_frame: bool,

    /// The frame this window shows, when it was nothing but the clear
    /// colour, and when it was drawn.
    blank: Option<(BlankFrame, Instant)>,

    /// Whether this window's surface has its swap interval (set once the
    /// context is first current on it: a surface whose first switch was
    /// refused gets it later).
    swap_interval_set: bool,
}

/// The one OpenGL context the windows share, and where it is current.
struct GlState {
    /// The context, kept "possibly current" for good: a switch the driver
    /// refuses leaves it as it was, to be tried again.
    context: Option<glutin::context::PossiblyCurrentContext>,

    /// The viewport on whose surface the context was last made current;
    /// `None` when it is current on none. WGL can tell whether the context
    /// is current, not on which surface, so it is remembered here.
    current_viewport: Option<ViewportId>,

    /// Refusals made up for trying all this (see [`InjectedFailures`]).
    injected_failures: InjectedFailures,
    #[cfg(debug_assertions)]
    refuse_first_surface: bool,

    /// The swap interval every surface gets, once the context is first
    /// current on it.
    swap_interval: glutin::surface::SwapInterval,
}

impl GlState {
    /// Make the context current on `viewport_id`'s `gl_surface`, unless it
    /// already is. When the driver refuses, the context is current on no
    /// surface (WGL makes it not current on a failure) and stays usable.
    fn make_current(
        &mut self,
        viewport_id: ViewportId,
        gl_surface: &glutin::surface::Surface<glutin::surface::WindowSurface>,
    ) -> glutin::error::Result<()> {
        crate::profile_function!();

        let Some(context) = &self.context else {
            return Err(glutin::error::ErrorKind::BadContext.into());
        };
        // Made-up refusals need a real switch on every frame to reach it.
        if self.current_viewport == Some(viewport_id)
            && context.is_current()
            && !self.injected_failures.active()
        {
            return Ok(());
        }
        self.current_viewport = None;
        if self.injected_failures.switch_fails(Instant::now()) {
            // As a refusing driver leaves it: current on nothing.
            let _ = context.make_not_current_in_place();
            return Err(glutin::error::ErrorKind::Misc.into());
        }
        crate::profile_scope!("make_current");
        if let Err(error) = context.make_current(gl_surface) {
            let _ = context.make_not_current_in_place();
            return Err(error);
        }
        self.current_viewport = Some(viewport_id);
        Ok(())
    }

    /// Show the frame drawn into `gl_surface`.
    fn swap(
        &mut self,
        gl_surface: &glutin::surface::Surface<glutin::surface::WindowSurface>,
    ) -> glutin::error::Result<()> {
        let Some(context) = &self.context else {
            return Err(glutin::error::ErrorKind::BadContext.into());
        };
        if self.injected_failures.swap_fails() {
            return Err(glutin::error::ErrorKind::Misc.into());
        }
        crate::profile_scope!("swap_buffers");
        gl_surface.swap_buffers(context)
    }

    /// Call before `viewport_id`'s surface is dropped: a device context must
    /// not be released while a rendering context is current on it.
    fn release(&mut self, viewport_id: ViewportId) {
        if self.current_viewport != Some(viewport_id) {
            return;
        }
        self.current_viewport = None;
        if let Some(context) = &self.context {
            if let Err(err) = context.make_not_current_in_place() {
                log::warn!(
                    "Couldn't make the OpenGL context not current before dropping the surface of viewport {viewport_id:?}: {err}"
                );
            }
        }
    }
}

/// A window that should be shown hasn't been drawn for a while: what
/// [`drawing_stalled`] tells. (Added in the copy of eframe kept with Stream
/// To Speaker.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawingStalled {
    /// The window's title.
    pub window: String,
    /// How long it had gone undrawn when this was set (10 s or more).
    pub undrawn_for: std::time::Duration,
    /// How many tries to draw it had failed by then.
    pub failed_tries: u32,
}

static STALLED: std::sync::Mutex<Option<DrawingStalled>> = std::sync::Mutex::new(None);

/// Whether a window that should be shown (shown and not minimized) hasn't
/// been drawn for 10 s or more, because the display driver keeps refusing.
/// Reports the longest current stall. The app may ask on every frame.
pub fn drawing_stalled() -> Option<DrawingStalled> {
    STALLED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// After a frame: update what [`drawing_stalled`] tells.
fn note_stall(viewports: &ViewportIdMap<Viewport>, now: Instant) {
    let worst = viewports
        .values()
        .filter_map(|viewport| {
            let (undrawn_for, failed_tries) = viewport.draw.stalled(now)?;
            if viewport.transparent_frame {
                return None;
            }
            let window = viewport.window.as_ref()?;
            if window.is_visible() == Some(false) || window.is_minimized() == Some(true) {
                return None;
            }
            Some(DrawingStalled {
                window: viewport.builder.title.clone().unwrap_or_default(),
                undrawn_for,
                failed_tries,
            })
        })
        .max_by_key(|stalled| stalled.undrawn_for);
    *STALLED.lock().unwrap_or_else(|e| e.into_inner()) = worst;
}

/// What failed when a window couldn't be drawn, for the log (the display
/// recovery run counts these).
const SWITCH_FAILED: &str = "the OpenGL context couldn't be made current on its window";
const FRAME_NOT_SHOWN: &str = "its frame couldn't be shown";
const SURFACE_FAILED: &str = "a surface for its window couldn't be made";
const TEXTURE_FAILED: &str = "a texture for its window couldn't be made";

impl Viewport {
    fn take_input(&mut self, ctx: &egui::Context) -> egui::RawInput {
        let viewport_id = self.ids.this;
        let mut input = egui::RawInput { viewport_id, ..Default::default() };
        let mut has_size = false;
        if let (Some(window), Some(state)) = (&self.window, &mut self.egui_winit) {
            update_viewport_info(&mut self.info, ctx, window, false);
            #[cfg(target_os = "windows")]
            {
                // Read the client rectangle once so missing geometry stays unknown.
                let size = client_size(window);
                input = state.egui_input_mut().take();
                input.viewport_id = viewport_id;
                input.screen_rect = size.filter(|s| is_drawable(*s)).map(|[w, h]| {
                    let points = egui::vec2(w as f32, h as f32) / egui_winit::pixels_per_point(ctx, window);
                    egui::Rect::from_min_size(egui::Pos2::ZERO, points)
                });
                self.info.native_pixels_per_point = Some(window.scale_factor() as f32);
                has_size = size.is_some();
                if !has_size {
                    ctx.request_repaint_after_for(std::time::Duration::from_millis(100), ViewportId::ROOT);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                input = state.take_egui_input(window);
                has_size = true;
            }
        }
        self.draw.filter_input(ctx, &mut input, has_size);
        input
    }

    /// Get the context current on this window's surface for a frame drawn at
    /// `now`: unless its drawing failed lately and the next try isn't due
    /// yet; with a new surface first when one is due. `Err` holds when to
    /// draw it again.
    fn begin_frame(
        &mut self,
        viewport_id: ViewportId,
        gl: &mut GlState,
        gl_config: &glutin::config::Config,
        now: Instant,
    ) -> std::result::Result<(), Instant> {
        let fresh_surface = match self.draw.attempt(now) {
            Attempt::Wait { until } => return Err(until),
            Attempt::Draw { fresh_surface } => fresh_surface,
        };
        self.prepare_surface(viewport_id, gl, gl_config, fresh_surface)
            .map_err(|(what, err)| self.failed(viewport_id, now, what, &err))
    }

    fn prepare_surface(
        &mut self,
        viewport_id: ViewportId,
        gl: &mut GlState,
        gl_config: &glutin::config::Config,
        fresh_surface: bool,
    ) -> Result<(), (&'static str, glutin::error::Error)> {
        if fresh_surface || self.gl_surface.is_none() {
            gl.release(viewport_id);
            self.gl_surface = None;
            self.blank = None;
            self.swap_interval_set = false;
            if let Some(window) = &self.window {
                log::debug!("Making a new surface for viewport {viewport_id:?}");
                #[cfg(debug_assertions)]
                if std::mem::take(&mut gl.refuse_first_surface) {
                    log::warn!("EFRAME_FAIL_FIRST_GL_SURFACE: refused the first window surface");
                    return Err((SURFACE_FAILED, glutin::error::ErrorKind::BadSurface.into()));
                }
                self.gl_surface = Some(create_surface(gl_config, window).map_err(|err| (SURFACE_FAILED, err))?);
            }
        }
        let switched = match &self.gl_surface {
            Some(gl_surface) => gl.make_current(viewport_id, gl_surface),
            None => Err(glutin::error::ErrorKind::BadSurface.into()),
        };
        if switched.is_ok() && !self.swap_interval_set {
            self.swap_interval_set = true;
            if let (Some(context), Some(gl_surface)) = (&gl.context, &self.gl_surface) {
                if let Err(err) = gl_surface.set_swap_interval(context, gl.swap_interval) {
                    log::warn!("Failed to set swap interval due to error: {err}");
                }
            }
        }
        switched.map_err(|err| (SWITCH_FAILED, err))
    }

    /// After a frame was drawn: whether it reached the window (`shown`), and
    /// the blank frame it was, if it was one. `Some` holds when to draw the
    /// window again after a failure.
    fn end_frame(
        &mut self,
        viewport_id: ViewportId,
        shown: glutin::error::Result<()>,
        blank: Option<BlankFrame>,
        now: Instant,
    ) -> Option<Instant> {
        match shown {
            Ok(()) => {
                if blank.is_some() && self.blank.is_none() {
                    log::debug!(
                        "Viewport {viewport_id:?} shows only its clear colour; it is drawn again when its size, its clear colour or its content changes"
                    );
                }
                self.blank = blank.map(|frame| (frame, now));
                if let Some((failures, during)) = self.draw.worked(now) {
                    log::info!(
                        "Drawing viewport {viewport_id:?} ({:?}) works again, after {failures} failed tries over {:.1} s",
                        self.builder.title.as_deref().unwrap_or(""),
                        during.as_secs_f32()
                    );
                }
                None
            }
            Err(err) => Some(self.failed(viewport_id, now, FRAME_NOT_SHOWN, &err)),
        }
    }

    /// A try to draw this window failed (`what` failed, with `err`): when to
    /// try again.
    fn failed(
        &mut self,
        viewport_id: ViewportId,
        now: Instant,
        what: &str,
        err: &dyn std::fmt::Display,
    ) -> Instant {
        self.blank = None;
        let (until, report) = self.draw.failed(now);
        let title = self.builder.title.as_deref().unwrap_or("");
        let wait = until.saturating_duration_since(now);
        match report {
            Report::First => log::warn!(
                "Couldn't draw viewport {viewport_id:?} ({title:?}): {what} ({err}). The next try is in {wait:?}."
            ),
            Report::Still { failures, during } => log::warn!(
                "Still couldn't draw viewport {viewport_id:?} ({title:?}): {failures} tries failed over {} s, the latest because {what} ({err}). The next try is in {wait:?}.",
                during.as_secs()
            ),
            Report::Again => log::debug!(
                "Couldn't draw viewport {viewport_id:?} ({title:?}) again: {what} ({err}). The next try is in {wait:?}."
            ),
        }
        until
    }
}

/// A surface for drawing into `window`.
#[allow(unsafe_code)]
fn create_surface(
    gl_config: &glutin::config::Config,
    window: &Window,
) -> glutin::error::Result<glutin::surface::Surface<glutin::surface::WindowSurface>> {
    let [width_px, height_px] = inner_size(window);
    let width_px = NonZeroU32::new(width_px).unwrap_or(NonZeroU32::MIN);
    let height_px = NonZeroU32::new(height_px).unwrap_or(NonZeroU32::MIN);
    let surface_attributes = {
        glutin::surface::SurfaceAttributesBuilder::<glutin::surface::WindowSurface>::new().build(
            window
                .window_handle()
                .map_err(|_| glutin::error::Error::from(glutin::error::ErrorKind::BadNativeWindow))?
                .as_raw(),
            width_px,
            height_px,
        )
    };

    log::trace!("creating surface with attributes: {surface_attributes:?}");
    unsafe { gl_config.display().create_window_surface(gl_config, &surface_attributes) }
}

/// How long egui expects a frame of the current viewport to take.
fn predicted_frame(egui_ctx: &egui::Context) -> std::time::Duration {
    std::time::Duration::try_from_secs_f32(egui_ctx.input(|i| i.predicted_dt)).unwrap_or_default()
}

/// Whether a frame of this size has pixels to draw (a minimized window on
/// Windows has none).
fn is_drawable(size_in_pixels: [u32; 2]) -> bool {
    size_in_pixels[0] > 0 && size_in_pixels[1] > 0
}

/// `window`'s client area in pixels. On Windows it is read with
/// `GetClientRect` so a missing rectangle can defer drawing.
fn inner_size(window: &Window) -> [u32; 2] {
    #[cfg(target_os = "windows")]
    {
        client_size(window).unwrap_or([0, 0])
    }
    #[cfg(not(target_os = "windows"))]
    {
        window.inner_size().into()
    }
}

/// `window`'s client area in pixels, if Windows can tell it now.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn client_size(window: &Window) -> Option<[u32; 2]> {
    use raw_window_handle::RawWindowHandle;
    use winapi::shared::windef::{HWND, RECT};
    use winapi::um::winuser::GetClientRect;

    let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: reads the window it is given (a stale handle makes it fail)
    // into a local RECT.
    unsafe {
        let mut rect: RECT = std::mem::zeroed();
        (GetClientRect(handle.hwnd.get() as HWND, &mut rect) != 0)
            .then(|| [(rect.right - rect.left).max(0) as u32, (rect.bottom - rect.top).max(0) as u32])
    }
}

/// Apply the builder at the window's actual scale. Defer a resize if
/// winit cannot read the existing client size to compare it.
fn apply_builder(
    ctx: &egui::Context,
    window: &Window,
    builder: &ViewportBuilder,
    deferred: &mut Vec<egui::ViewportCommand>,
) {
    let sets_size = builder.inner_size.is_some() || builder.min_inner_size.is_some() || builder.max_inner_size.is_some();
    if sets_size && !can_describe(window) {
        use egui::ViewportCommand::{InnerSize, MaxInnerSize, MinInnerSize};
        let mut builder = builder.clone();
        deferred.extend(builder.inner_size.take().map(InnerSize));
        deferred.extend(builder.min_inner_size.take().map(MinInnerSize));
        deferred.extend(builder.max_inner_size.take().map(MaxInnerSize));
        egui_winit::apply_viewport_builder_to_window(ctx, window, &builder);
    } else {
        egui_winit::apply_viewport_builder_to_window(ctx, window, builder);
    }
}

/// Whether Windows can tell `window`'s rectangles and monitor now (always,
/// on other systems).
fn can_describe(window: &Window) -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_can_describe(window)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
        true
    }
}

/// Read the window's state into `info` for egui, unless Windows can't tell
/// it now (see [`windows_can_describe`]); the info then stays as it was.
fn update_viewport_info(
    info: &mut ViewportInfo,
    egui_ctx: &egui::Context,
    window: &Window,
    is_init: bool,
) {
    if !can_describe(window) {
        log::debug!("Windows can't tell where window {:?} is now; its info stays as it was", window.id());
        return;
    }
    egui_winit::update_viewport_info(info, egui_ctx, window, is_init);
}

/// Keep the last viewport description while its window or monitor is unavailable.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn windows_can_describe(window: &Window) -> bool {
    use raw_window_handle::RawWindowHandle;
    use winapi::shared::windef::{HWND, POINT, RECT};
    use winapi::um::winuser::{
        ClientToScreen, GetClientRect, GetMonitorInfoW, GetWindowRect, MonitorFromWindow,
        MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return true;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: each call only reads the window or monitor it is given (a stale
    // handle makes it fail) and writes into a local of the type it asks for,
    // `cbSize` set as GetMonitorInfoW requires.
    unsafe {
        let mut rect: RECT = std::mem::zeroed();
        let mut point = POINT { x: 0, y: 0 };
        let mut monitor: MONITORINFO = std::mem::zeroed();
        monitor.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetClientRect(hwnd, &mut rect) != 0
            && ClientToScreen(hwnd, &mut point) != 0
            && GetWindowRect(hwnd, &mut rect) != 0
            && GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor) != 0
    }
}

// ----------------------------------------------------------------------------

impl<'app> GlowWinitApp<'app> {
    pub fn new(
        event_loop: &EventLoop<UserEvent>,
        app_name: &str,
        native_options: NativeOptions,
        app_creator: AppCreator<'app>,
    ) -> Self {
        crate::profile_function!();
        Self {
            repaint_proxy: Arc::new(egui::mutex::Mutex::new(event_loop.create_proxy())),
            app_name: app_name.to_owned(),
            native_options,
            starting: None,
            setup_health: DrawHealth::default(),
            startup_retry: None,
            #[cfg(debug_assertions)]
            refuse_first_setup: std::env::var("EFRAME_FAIL_FIRST_GL_SETUP").as_deref() == Ok("1"),
            root_builder: None,
            running: None,
            app_creator: Some(app_creator),
        }
    }

    #[allow(unsafe_code)]
    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<Starting> {
        let storage = if !self.native_options.storage {
            // No store at all: nothing is made, read or written.
            None
        } else if let Some(file) = &self.native_options.persistence_path {
            epi_integration::create_storage_with_file(file)
        } else {
            epi_integration::create_storage(
                self.native_options
                    .viewport
                    .app_id
                    .as_ref()
                    .unwrap_or(&self.app_name),
            )
        };

        let egui_ctx = create_egui_context(storage.as_deref());

        // Saved window settings only when the window's place is kept: published
        // eframe loads them whatever `persist_window` says, and would put another
        // window's place and size onto this one.
        let window_settings = if self.native_options.persist_window {
            epi_integration::load_window_settings(storage.as_deref())
        } else {
            None
        };

        let winit_window_builder = self.root_builder.get_or_insert_with(|| epi_integration::viewport_builder(
            egui_ctx.zoom_factor(),
            event_loop,
            &mut self.native_options,
            window_settings,
        )
        .with_visible(false)).clone(); // Start hidden until we render the first frame to fix white flash on startup (https://github.com/emilk/egui/pull/3631)

        #[cfg(debug_assertions)]
        if std::mem::take(&mut self.refuse_first_setup) {
            log::warn!("EFRAME_FAIL_FIRST_GL_SETUP: refused the first display configuration");
            return Err(glutin::error::Error::from(glutin::error::ErrorKind::BadConfig).into());
        }

        let glutin = unsafe {
            GlutinWindowContext::new(&egui_ctx, winit_window_builder, &self.native_options, event_loop)?
        };
        let window = glutin.window(ViewportId::ROOT);
        epi_integration::apply_window_settings(&window, window_settings);
        Ok(Starting { glutin, storage })
    }

    fn retry_setup(&mut self, err: crate::Error) -> Result<EventResult> {
        let now = Instant::now();
        let (until, report) = self.setup_health.failed(now);
        if !matches!(report, Report::Again) {
            log::warn!("The display is unavailable during OpenGL setup. Retrying: {err}");
        }
        StartupRetry::failed(&mut self.startup_retry, err, now, until, self.native_options.startup_patience)
            .map(EventResult::RetryStartAt)
    }

    #[allow(unsafe_code)]
    fn init_run_state(&mut self, event_loop: &ActiveEventLoop) -> Result<EventResult> {
        if self.native_options.startup_cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
            return Ok(EventResult::Exit);
        }
        if let Some(at) = StartupRetry::wait(&mut self.startup_retry, Instant::now())? {
            return Ok(EventResult::RetryStartAt(at));
        }
        let mut starting = match self.starting.take() {
            Some(starting) => starting,
            None => match self.start(event_loop) {
                Ok(starting) => starting,
                Err(err) => return self.retry_setup(err),
            },
        };
        let glutin = &mut starting.glutin;
        let id = ViewportId::ROOT;
        let now = Instant::now();
        let root = glutin.viewports.get_mut(&id).expect("root viewport");
        match root.draw.attempt(now) {
            Attempt::Wait { until } => {
                self.starting = Some(starting);
                return Ok(EventResult::RetryStartAt(until));
            }
            Attempt::Draw { fresh_surface } => {
                if let Err((what, err)) = root.prepare_surface(id, &mut glutin.gl, &glutin.gl_config, fresh_surface) {
                    let now = Instant::now();
                    let until = root.failed(id, now, what, &err);
                    self.starting = Some(starting);
                    return StartupRetry::failed(&mut self.startup_retry, err.into(), now, until, self.native_options.startup_patience)
                        .map(EventResult::RetryStartAt);
                }
            }
        }

        let Starting { mut glutin, storage } = starting;
        glutin.viewports.get_mut(&id).unwrap().draw.worked(now);
        let egui_ctx = glutin.egui_ctx.clone();
        let gl = unsafe {
            glow::Context::try_from_loader_function_with_version_check(
                |name| glutin.get_proc_address(name), egui_glow::PainterError::check_version,
            )
        };
        let painter = match gl.and_then(|gl| egui_glow::Painter::new(
            Arc::new(gl), "", self.native_options.shader_version, self.native_options.dithering,
        )) {
            Ok(painter) => painter,
            Err(err) if err.unsupported_display() => return Err(err.into()),
            Err(err) => return self.retry_setup(err.into()),
        };
        self.startup_retry = None;
        let gl = painter.gl().clone();

        let max_texture_side = painter.max_texture_side();
        glutin.max_texture_side = Some(max_texture_side);
        for viewport in glutin.viewports.values_mut() {
            if let Some(egui_winit) = viewport.egui_winit.as_mut() {
                egui_winit.set_max_texture_side(max_texture_side);
            }
        }

        let painter = Rc::new(RefCell::new(painter));

        let integration = EpiIntegration::new(
            egui_ctx,
            &glutin.window(ViewportId::ROOT),
            &self.app_name,
            &self.native_options,
            storage,
            Some(gl.clone()),
            Some(Box::new({
                let painter = painter.clone();
                move |native| painter.borrow_mut().register_native_texture(native)
            })),
            #[cfg(feature = "wgpu")]
            None,
        );

        {
            let event_loop_proxy = self.repaint_proxy.clone();
            integration
                .egui_ctx
                .set_request_repaint_callback(move |info| {
                    log::trace!("request_repaint_callback: {info:?}");
                    let when = Instant::now() + info.delay;
                    let cumulative_pass_nr = info.current_cumulative_pass_nr;
                    event_loop_proxy
                        .lock()
                        .send_event(UserEvent::RequestRepaint {
                            viewport_id: info.viewport_id,
                            when,
                            cumulative_pass_nr,
                        })
                        .ok();
                });
        }

        #[cfg(feature = "accesskit")]
        {
            let event_loop_proxy = self.repaint_proxy.lock().clone();
            let viewport = glutin.viewports.get_mut(&ViewportId::ROOT).unwrap(); // we always have a root
            if let Viewport {
                window: Some(window),
                egui_winit: Some(egui_winit),
                ..
            } = viewport
            {
                egui_winit.init_accesskit(window, event_loop_proxy);
            }
        }

        if self
            .native_options
            .viewport
            .mouse_passthrough
            .unwrap_or(false)
        {
            if let Err(err) = glutin.window(ViewportId::ROOT).set_cursor_hittest(false) {
                log::warn!("set_cursor_hittest(false) failed: {err}");
            }
        }

        let app_creator = std::mem::take(&mut self.app_creator)
            .expect("Single-use AppCreator has unexpectedly already been taken");

        let app: Box<dyn 'app + App> = {
            // Use latest raw_window_handle for eframe compatibility
            use raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};

            let get_proc_address = |addr: &_| glutin.get_proc_address(addr);
            let window = glutin.window(ViewportId::ROOT);
            let cc = CreationContext {
                egui_ctx: integration.egui_ctx.clone(),
                integration_info: integration.frame.info().clone(),
                storage: integration.frame.storage(),
                gl: Some(gl),
                get_proc_address: Some(&get_proc_address),
                #[cfg(feature = "wgpu")]
                wgpu_render_state: None,
                raw_display_handle: window.display_handle().map(|h| h.as_raw()),
                raw_window_handle: window.window_handle().map(|h| h.as_raw()),
            };
            crate::profile_scope!("app_creator");
            app_creator(&cc).map_err(crate::Error::AppCreation)?
        };

        let glutin = Rc::new(RefCell::new(glutin));

        {
            // Create weak pointers so that we don't keep
            // state alive for too long.
            let glutin = Rc::downgrade(&glutin);
            let painter = Rc::downgrade(&painter);
            let beginning = integration.beginning;

            egui::Context::set_immediate_viewport_renderer(move |egui_ctx, immediate_viewport| {
                if let (Some(glutin), Some(painter)) = (glutin.upgrade(), painter.upgrade()) {
                    render_immediate_viewport(
                        egui_ctx,
                        &glutin,
                        &painter,
                        beginning,
                        immediate_viewport,
                    );
                } else {
                    log::warn!("render_sync_callback called after window closed");
                }
            });
        }

        let window_id = glutin.borrow().window_from_viewport[&ViewportId::ROOT];
        self.running = Some(GlowWinitRunning {
            glutin,
            painter,
            integration,
            app,
        });
        Ok(EventResult::RepaintNow(window_id))
    }
}

impl<'app> WinitApp for GlowWinitApp<'app> {
    fn egui_ctx(&self) -> Option<&egui::Context> {
        self.running.as_ref().map(|r| &r.integration.egui_ctx)
    }

    fn window(&self, window_id: WindowId) -> Option<Arc<Window>> {
        let running = self.running.as_ref()?;
        let glutin = running.glutin.borrow();
        let viewport_id = *glutin.viewport_from_window.get(&window_id)?;
        if let Some(viewport) = glutin.viewports.get(&viewport_id) {
            viewport.window.clone()
        } else {
            None
        }
    }

    fn window_id_from_viewport_id(&self, id: ViewportId) -> Option<WindowId> {
        self.running
            .as_ref()
            .and_then(|r| r.glutin.borrow().window_from_viewport.get(&id).copied())
    }

    fn save_and_destroy(&mut self) {
        *STALLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(mut running) = self.running.take() {
            crate::profile_function!();

            let window = running.glutin.borrow().viewports.get(&ViewportId::ROOT).and_then(|v| v.window.clone());
            running.integration.save(running.app.as_mut(), window.as_deref().filter(|w| can_describe(w)));
            let current = {
                let glutin = &mut *running.glutin.borrow_mut();
                glutin.viewports.get(&ViewportId::ROOT).and_then(|v| v.gl_surface.as_ref()).is_some_and(|surface| {
                    glutin.gl.make_current(ViewportId::ROOT, surface).is_ok()
                })
            };
            if current {
                running.app.on_exit(Some(running.painter.borrow().gl()));
                running.painter.borrow_mut().destroy();
                running.glutin.borrow_mut().gl.release(ViewportId::ROOT);
            } else {
                log::warn!("No current OpenGL context at exit. Dropping the context releases its objects.");
                running.app.on_exit(None);
            }
        }
    }

    fn run_ui_and_paint(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
    ) -> Result<EventResult> {
        if let Some(running) = &mut self.running {
            running.run_ui_and_paint(event_loop, window_id)
        } else {
            Ok(EventResult::Wait)
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> crate::Result<EventResult> {
        log::debug!("Event::Resumed");

        let running = if let Some(running) = &mut self.running {
            // Not the first resume event. Create all outstanding windows.
            running
                .glutin
                .borrow_mut()
                .initialize_all_windows(event_loop);
            running
        } else {
            // First resume event. Create our root window etc.
            return self.init_run_state(event_loop);
        };
        let window_id = running.glutin.borrow().window_from_viewport[&ViewportId::ROOT];
        Ok(EventResult::RepaintNow(window_id))
    }

    fn suspended(&mut self, _: &ActiveEventLoop) -> crate::Result<EventResult> {
        self.starting = None;
        if let Some(running) = &mut self.running {
            running.glutin.borrow_mut().on_suspend()?;
        }
        Ok(EventResult::Wait)
    }

    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) -> crate::Result<EventResult> {
        if let winit::event::DeviceEvent::MouseMotion { delta } = event {
            if let Some(running) = &mut self.running {
                let mut glutin = running.glutin.borrow_mut();
                if let Some(viewport) = glutin
                    .focused_viewport
                    .and_then(|viewport| glutin.viewports.get_mut(&viewport))
                {
                    if let Some(egui_winit) = viewport.egui_winit.as_mut() {
                        egui_winit.on_mouse_motion(delta);
                    }

                    if let Some(window) = viewport.window.as_ref() {
                        return Ok(EventResult::RepaintNext(window.id()));
                    }
                }
            }
        }

        Ok(EventResult::Wait)
    }

    fn window_event(
        &mut self,
        _: &ActiveEventLoop,
        window_id: WindowId,
        event: winit::event::WindowEvent,
    ) -> Result<EventResult> {
        if let Some(running) = &mut self.running {
            Ok(running.on_window_event(window_id, &event))
        } else {
            Ok(EventResult::Wait)
        }
    }

    #[cfg(feature = "accesskit")]
    fn on_accesskit_event(&mut self, event: accesskit_winit::Event) -> crate::Result<EventResult> {
        use super::winit_integration;

        if let Some(running) = &self.running {
            let mut glutin = running.glutin.borrow_mut();
            if let Some(viewport_id) = glutin.viewport_from_window.get(&event.window_id).copied() {
                if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                    if let Some(egui_winit) = &mut viewport.egui_winit {
                        return Ok(winit_integration::on_accesskit_window_event(
                            egui_winit,
                            event.window_id,
                            &event.window_event,
                        ));
                    }
                }
            }
        }

        Ok(EventResult::Wait)
    }
}

impl<'app> GlowWinitRunning<'app> {
    fn run_ui_and_paint(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
    ) -> Result<EventResult> {
        crate::profile_function!();

        let Some(viewport_id) = self
            .glutin
            .borrow()
            .viewport_from_window
            .get(&window_id)
            .copied()
        else {
            return Ok(EventResult::Wait);
        };

        #[cfg(feature = "puffin")]
        puffin::GlobalProfiler::lock().new_frame();

        let mut frame_timer = crate::stopwatch::Stopwatch::new();
        frame_timer.start();

        {
            let glutin = self.glutin.borrow();
            let viewport = &glutin.viewports[&viewport_id];
            let is_immediate = viewport.viewport_ui_cb.is_none();
            if is_immediate && viewport_id != ViewportId::ROOT {
                // This will only happen if this is an immediate viewport.
                // That means that the viewport cannot be rendered by itself and needs his parent to be rendered.
                if let Some(parent_viewport) = glutin.viewports.get(&viewport.ids.parent) {
                    if let Some(window) = parent_viewport.window.as_ref() {
                        return Ok(EventResult::RepaintNext(window.id()));
                    }
                }
                return Ok(EventResult::Wait);
            }
        }

        let (mut raw_input, viewport_ui_cb) = {
            let mut glutin = self.glutin.borrow_mut();
            let egui_ctx = glutin.egui_ctx.clone();
            let Some(viewport) = glutin.viewports.get_mut(&viewport_id) else {
                return Ok(EventResult::Wait);
            };
            let mut raw_input = viewport.take_input(&egui_ctx);
            let viewport_ui_cb = viewport.viewport_ui_cb.clone();

            self.integration.pre_update();

            raw_input.time = Some(self.integration.beginning.elapsed().as_secs_f64());
            raw_input.viewports = glutin
                .viewports
                .iter()
                .map(|(id, viewport)| (*id, viewport.info.clone()))
                .collect();

            (raw_input, viewport_ui_cb)
        };

        let clear_color = self
            .app
            .clear_color(&self.integration.egui_ctx.style().visuals);

        let has_many_viewports = self.glutin.borrow().viewports.len() > 1;
        let clear_before_update = !has_many_viewports; // HACK: for some reason, an early clear doesn't "take" on Mac with multiple viewports.

        // Whether the window was cleared for this frame before `update`.
        let mut cleared = false;

        if clear_before_update {
            // clear before we call update, so users can paint between clear-color and egui windows.
            // Not when the window shows only the clear colour already, at this size: then the
            // frame may need no drawing at all (and is cleared below if it needs some).

            let mut glutin = self.glutin.borrow_mut();
            let GlutinWindowContext { viewports, gl, gl_config, .. } = &mut *glutin;
            let viewport = viewports.get_mut(&viewport_id).unwrap();
            let Some(window) = viewport.window.as_ref() else {
                return Ok(EventResult::Wait);
            };
            let screen_size_in_pixels = inner_size(window);
            let this_frame = BlankFrame {
                size: screen_size_in_pixels,
                clear_color,
            };
            let shown_already = !needs_drawing(viewport.blank, this_frame, true, false, Instant::now());
            if !shown_already && is_drawable(screen_size_in_pixels) {
                frame_timer.pause();
                let ready = viewport.begin_frame(viewport_id, gl, gl_config, Instant::now());
                frame_timer.resume();
                if ready.is_ok() {
                    self.painter.borrow().clear(screen_size_in_pixels, clear_color);
                    cleared = true;
                } else {
                    viewport.draw.filter_input(&self.integration.egui_ctx, &mut raw_input, true);
                }
            }
        }

        // ------------------------------------------------------------
        // The update function, which could call immediate viewports,
        // so make sure we don't hold any locks here required by the immediate viewports rendeer.

        let full_output =
            self.integration
                .update(self.app.as_mut(), viewport_ui_cb.as_deref(), raw_input);

        // ------------------------------------------------------------

        let Self {
            integration,
            app,
            glutin,
            painter,
            ..
        } = self;

        let mut glutin = glutin.borrow_mut();
        let mut painter = painter.borrow_mut();

        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;

        glutin.remove_viewports_not_in(&viewport_output);

        let GlutinWindowContext {
            viewports,
            gl,
            gl_config,
            pending_textures,
            ..
        } = &mut *glutin;

        // Textures change whether or not this frame can be drawn.
        queue_textures(pending_textures, textures_delta);

        let Some(viewport) = viewports.get_mut(&viewport_id) else {
            return Ok(EventResult::Wait);
        };

        viewport.info.events.clear(); // they should have been processed
        let Some(window) = viewport.window.clone() else {
            return Ok(EventResult::Wait);
        };
        if let Some(egui_winit) = viewport.egui_winit.as_mut() {
            egui_winit.handle_platform_output(&window, platform_output);
        }

        let clipped_primitives = integration.egui_ctx.tessellate(shapes, pixels_per_point);

        let screen_size_in_pixels = inner_size(&window);
        let frame = BlankFrame {
            size: screen_size_in_pixels,
            clear_color,
        };
        let blank = clipped_primitives.is_empty();
        viewport.transparent_frame = blank && viewport.builder.transparent == Some(true) && clear_color[3] == 0.0;
        let now = Instant::now();

        // When to draw this window again, after it couldn't be drawn.
        let mut retry_at = None;

        if is_drawable(screen_size_in_pixels)
            && needs_drawing(
                viewport.blank,
                frame,
                blank,
                !viewport.actions_requested.is_empty(),
                now,
            )
        {
            // We may need to switch contexts again, because of immediate viewports:
            frame_timer.pause();
            let ready = viewport.begin_frame(viewport_id, gl, gl_config, now).and_then(|()| {
                upload_pending(pending_textures, |id, image| painter.try_set_texture(id, image))
                    .map_err(|err| viewport.failed(viewport_id, now, TEXTURE_FAILED, &err))
            });
            frame_timer.resume();

            match ready {
                Err(until) => retry_at = Some(until),
                Ok(()) => {
                    if !cleared {
                        painter.clear(screen_size_in_pixels, clear_color);
                    }

                    painter.paint_primitives(screen_size_in_pixels, pixels_per_point, &clipped_primitives);
                    for id in pending_textures.free.drain(..) {
                        painter.free_texture(id);
                    }

                    if let Some(egui_winit) = viewport.egui_winit.as_mut() {
                        for action in viewport.actions_requested.drain() {
                            match action {
                                ActionRequested::Screenshot => {
                                    let screenshot = painter.read_screen_rgba(screen_size_in_pixels);
                                    egui_winit
                                        .egui_input_mut()
                                        .events
                                        .push(egui::Event::Screenshot {
                                            viewport_id,
                                            image: screenshot.into(),
                                        });
                                }
                                ActionRequested::Cut => {
                                    egui_winit.egui_input_mut().events.push(egui::Event::Cut);
                                }
                                ActionRequested::Copy => {
                                    egui_winit.egui_input_mut().events.push(egui::Event::Copy);
                                }
                                ActionRequested::Paste => {
                                    if let Some(contents) = egui_winit.clipboard_text() {
                                        let contents = contents.replace("\r\n", "\n");
                                        if !contents.is_empty() {
                                            egui_winit
                                                .egui_input_mut()
                                                .events
                                                .push(egui::Event::Paste(contents));
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // vsync - don't count as frame-time:
                    frame_timer.pause();
                    let shown = match viewport.gl_surface.as_ref() {
                        Some(gl_surface) => gl.swap(gl_surface),
                        None => Err(glutin::error::ErrorKind::BadSurface.into()),
                    };
                    frame_timer.resume();
                    retry_at = viewport.end_frame(viewport_id, shown, blank.then_some(frame), now);
                }
            }
        }

        // Shown after its first frame, drawn or not: a window that stays hidden gets no frames.
        integration.post_rendering(&window);

        // give it time to settle:
        #[cfg(feature = "__screenshot")]
        if integration.egui_ctx.cumulative_pass_nr() == 2 {
            if let Ok(path) = std::env::var("EFRAME_SCREENSHOT_TO") {
                save_screenshot_and_exit(&path, &painter, screen_size_in_pixels);
            }
        }

        glutin.handle_viewport_output(event_loop, &integration.egui_ctx, &viewport_output);
        note_stall(&glutin.viewports, Instant::now());

        integration.report_frame_time(frame_timer.total_time_sec()); // don't count auto-save time as part of regular frame time

        integration.maybe_autosave(app.as_mut(), Some(&window));

        if window.is_minimized() == Some(true) {
            // On Mac, a minimized Window uses up all CPU:
            // https://github.com/emilk/egui/issues/325
            crate::profile_scope!("minimized_sleep");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if let Some(at) = retry_at {
            // Asked of egui too: on Windows a frame run at once for a resize
            // (`RepaintNow`) has what it returns dropped (run.rs).
            let delay = repaint_delay(at, now, predicted_frame(&integration.egui_ctx));
            integration.egui_ctx.request_repaint_after_for(delay, ViewportId::ROOT);
        }

        if integration.should_close() {
            Ok(EventResult::Exit)
        } else if let Some(at) = retry_at {
            Ok(EventResult::RepaintAt(window_id, at))
        } else {
            Ok(EventResult::Wait)
        }
    }

    fn on_window_event(
        &mut self,
        window_id: WindowId,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        let mut glutin = self.glutin.borrow_mut();
        let viewport_id = glutin.viewport_from_window.get(&window_id).copied();

        // On Windows, if a window is resized by the user, it should repaint synchronously, inside the
        // event handler.
        //
        // If this is not done, the compositor will assume that the window does not want to redraw,
        // and continue ahead.
        //
        // In eframe's case, that causes the window to rapidly flicker, as it struggles to deliver
        // new frames to the compositor in time.
        //
        // The flickering is technically glutin or glow's fault, but we should be responding properly
        // to resizes anyway, as doing so avoids dropping frames.
        //
        // See: https://github.com/emilk/egui/issues/903
        let mut repaint_asap = false;

        match event {
            winit::event::WindowEvent::Focused(new_focused) => {
                glutin.focused_viewport = new_focused.then(|| viewport_id).flatten();
            }

            winit::event::WindowEvent::Resized(physical_size) => {
                // Resize with 0 width and height is used by winit to signal a minimize event on Windows.
                // See: https://github.com/rust-windowing/winit/issues/208
                // This solves an issue where the app would panic when minimizing on Windows.
                if 0 < physical_size.width && 0 < physical_size.height {
                    if let Some(viewport_id) = viewport_id {
                        repaint_asap = true;
                        glutin.resize(viewport_id, *physical_size);
                    }
                }
            }

            winit::event::WindowEvent::CloseRequested => {
                if viewport_id == Some(ViewportId::ROOT) && self.integration.should_close() {
                    log::debug!(
                        "Received WindowEvent::CloseRequested for main viewport - shutting down."
                    );
                    return EventResult::Exit;
                }

                log::debug!("Received WindowEvent::CloseRequested for viewport {viewport_id:?}");

                if let Some(viewport_id) = viewport_id {
                    if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                        // Tell viewport it should close:
                        viewport.info.events.push(egui::ViewportEvent::Close);

                        // We may need to repaint both us and our parent to close the window,
                        // and perhaps twice (once to notice the close-event, once again to enforce it).
                        // `request_repaint_of` does a double-repaint though:
                        self.integration.egui_ctx.request_repaint_of(viewport_id);
                        self.integration
                            .egui_ctx
                            .request_repaint_of(viewport.ids.parent);
                    }
                }
            }

            winit::event::WindowEvent::Destroyed => {
                log::debug!(
                    "Received WindowEvent::Destroyed for viewport {:?}",
                    viewport_id
                );
                if viewport_id == Some(ViewportId::ROOT) {
                    return EventResult::Exit;
                } else {
                    return EventResult::Wait;
                }
            }

            _ => {}
        }

        if self.integration.should_close() {
            return EventResult::Exit;
        }

        let mut event_response = egui_winit::EventResponse {
            consumed: false,
            repaint: false,
        };
        if let Some(viewport_id) = viewport_id {
            if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                if let (Some(window), Some(egui_winit)) =
                    (&viewport.window, &mut viewport.egui_winit)
                {
                    event_response = self.integration.on_window_event(window, egui_winit, event);
                }
            } else {
                log::trace!("Ignoring event: no viewport for {viewport_id:?}");
            }
        } else {
            log::trace!("Ignoring event: no viewport_id");
        }

        if event_response.repaint {
            if repaint_asap {
                EventResult::RepaintNow(window_id)
            } else {
                EventResult::RepaintNext(window_id)
            }
        } else {
            EventResult::Wait
        }
    }
}

impl GlutinWindowContext {
    #[allow(unsafe_code)]
    unsafe fn new(
        egui_ctx: &egui::Context,
        viewport_builder: ViewportBuilder,
        native_options: &NativeOptions,
        event_loop: &ActiveEventLoop,
    ) -> Result<Self> {
        crate::profile_function!();

        // There is a lot of complexity with opengl creation,
        // so prefer extensive logging to get all the help we can to debug issues.

        use glutin::prelude::*;
        // convert native options to glutin options
        let hardware_acceleration = match native_options.hardware_acceleration {
            crate::HardwareAcceleration::Required => Some(true),
            crate::HardwareAcceleration::Preferred => None,
            crate::HardwareAcceleration::Off => Some(false),
        };
        let swap_interval = if native_options.vsync {
            glutin::surface::SwapInterval::Wait(NonZeroU32::MIN)
        } else {
            glutin::surface::SwapInterval::DontWait
        };
        /*  opengl setup flow goes like this:
            1. we create a configuration for opengl "Display" / "Config" creation
            2. choose between special extensions like glx or egl or wgl and use them to create config/display
            3. opengl context configuration
            4. opengl context creation
        */
        // start building config for gl display
        let config_template_builder = glutin::config::ConfigTemplateBuilder::new()
            .prefer_hardware_accelerated(hardware_acceleration)
            .with_depth_size(native_options.depth_buffer)
            .with_stencil_size(native_options.stencil_buffer)
            .with_transparency(native_options.viewport.transparent.unwrap_or(false));
        // we don't know if multi sampling option is set. so, check if its more than 0.
        let config_template_builder = if native_options.multisampling > 0 {
            config_template_builder.with_multisampling(
                native_options
                    .multisampling
                    .try_into()
                    .expect("failed to fit multisamples option of native_options into u8"),
            )
        } else {
            config_template_builder
        };

        log::debug!("trying to create glutin Display with config: {config_template_builder:?}");

        // Create GL display. This may probably create a window too on most platforms. Definitely on `MS windows`. Never on Android.
        #[cfg(not(windows))]
        let display_builder = glutin_winit::DisplayBuilder::new()
            // we might want to expose this option to users in the future. maybe using an env var or using native_options.
            .with_preference(glutin_winit::ApiPreference::FallbackEgl) // https://github.com/emilk/egui/issues/2520#issuecomment-1367841150
            .with_window_attributes(Some(egui_winit::create_winit_window_attributes(
                egui_ctx,
                event_loop,
                viewport_builder.clone(),
            )));

        // WGL needs the native window before it chooses a pixel format.
        // DisplayBuilder's picker requires a Config even if none are available.
        #[cfg(windows)]
        let (window, gl_config) = {
            use raw_window_handle::HasDisplayHandle as _;
            let attributes = egui_winit::create_winit_window_attributes(egui_ctx, event_loop, viewport_builder.clone());
            let window = event_loop.create_window(attributes)?;
            let handle = window.window_handle().map_err(|_| glutin::error::Error::from(glutin::error::ErrorKind::BadNativeWindow))?.as_raw();
            if !matches!(handle, raw_window_handle::RawWindowHandle::Win32(h) if h.hinstance.is_some()) {
                return Err(glutin::error::Error::from(glutin::error::ErrorKind::BadNativeWindow).into());
            }
            let display_handle = event_loop.display_handle().map_err(|_| glutin::error::Error::from(glutin::error::ErrorKind::BadDisplay))?.as_raw();
            // The event loop and the window own both handles throughout GL setup.
            let display = unsafe { glutin::display::Display::new(display_handle,
                glutin::display::DisplayApiPreference::WglThenEgl(Some(handle))) }?;
            let template = config_template_builder.compatible_with_native_window(handle).build();
            let config = unsafe { display.find_configs(template) }?.next()
                .ok_or_else(|| glutin::error::Error::from(glutin::error::ErrorKind::BadConfig))?;
            (Some(window), config)
        };
        #[cfg(not(windows))]
        let (window, gl_config) = {
            crate::profile_scope!("DisplayBuilder::build");

            display_builder
                .build(
                    event_loop,
                    config_template_builder.clone(),
                    |mut config_iterator| {
                        let config = config_iterator.next().expect(
                            "failed to find a matching configuration for creating glutin config",
                        );
                        log::debug!(
                            "using the first config from config picker closure. config: {config:?}"
                        );
                        config
                    },
                )
                .map_err(|e| {
                    log::error!("OpenGL display setup failed before the app could try drawing its first window: {e}");
                    crate::Error::NoGlutinConfigs(config_template_builder.build(), e)
                })?
        };
        let mut deferred_commands = Vec::new();
        if let Some(window) = &window {
            apply_builder(egui_ctx, window, &viewport_builder, &mut deferred_commands);
        }

        let gl_display = gl_config.display();
        log::debug!(
            "successfully created GL Display with version: {} and supported features: {:?}",
            gl_display.version_string(),
            gl_display.supported_features()
        );
        let glutin_raw_window_handle = window.as_ref().map(|w| w.window_handle().map(|h| h.as_raw()))
            .transpose().map_err(|_| glutin::error::Error::from(glutin::error::ErrorKind::BadNativeWindow))?;
        log::debug!("creating gl context using raw window handle: {glutin_raw_window_handle:?}");

        // create gl context. if core context cannot be created, try gl es context as fallback.
        let context_attributes =
            glutin::context::ContextAttributesBuilder::new().build(glutin_raw_window_handle);
        let fallback_context_attributes = glutin::context::ContextAttributesBuilder::new()
            .with_context_api(glutin::context::ContextApi::Gles(None))
            .build(glutin_raw_window_handle);

        let gl_context_result = unsafe {
            crate::profile_scope!("create_context");
            gl_config
                .display()
                .create_context(&gl_config, &context_attributes)
        };

        let gl_context = match gl_context_result {
            Ok(it) => it,
            Err(err) => {
                log::warn!("Failed to create context using default context attributes {context_attributes:?} due to error: {err}");
                log::debug!(
                    "Retrying with fallback context attributes: {fallback_context_attributes:?}"
                );
                unsafe {
                    gl_config
                        .display()
                        .create_context(&gl_config, &fallback_context_attributes)?
                }
            }
        };
        // Treated as possibly current from here on, so that a failed switch
        // never consumes it (see `GlState`).
        let gl_context = Some(gl_context.treat_as_possibly_current());

        let mut viewport_from_window = HashMap::default();
        let mut window_from_viewport = ViewportIdMap::default();
        let mut info = ViewportInfo::default();
        if let Some(window) = &window {
            viewport_from_window.insert(window.id(), ViewportId::ROOT);
            window_from_viewport.insert(ViewportId::ROOT, window.id());
            update_viewport_info(&mut info, egui_ctx, window, true);
        }

        let mut viewports = ViewportIdMap::default();
        viewports.insert(
            ViewportId::ROOT,
            Viewport {
                ids: ViewportIdPair::ROOT,
                class: ViewportClass::Root,
                builder: viewport_builder,
                deferred_commands,
                info,
                actions_requested: Default::default(),
                viewport_ui_cb: None,
                gl_surface: None,
                window: window.map(Arc::new),
                egui_winit: None,
                draw: DrawHealth::default(),
                transparent_frame: false,
                blank: None,
                swap_interval_set: false,
            },
        );

        // the fun part with opengl gl is that we never know whether there is an error. the context creation might have failed, but
        // it could keep working until we try to make surface current or swap buffers or something else. future glutin improvements might
        // help us start from scratch again if we fail context creation and go back to preferEgl or try with different config etc..
        // https://github.com/emilk/egui/pull/2541#issuecomment-1370767582

        let mut slf = Self {
            egui_ctx: egui_ctx.clone(),
            gl_config,
            gl: GlState {
                context: gl_context,
                current_viewport: None,
                injected_failures: InjectedFailures::from_env(),
                #[cfg(debug_assertions)]
                refuse_first_surface: std::env::var("EFRAME_FAIL_FIRST_GL_SURFACE").as_deref() == Ok("1"),
                swap_interval,
            },
            pending_textures: Default::default(),
            viewports,
            viewport_from_window,
            max_texture_side: None,
            window_from_viewport,
            focused_viewport: Some(ViewportId::ROOT),
        };

        slf.initialize_window(ViewportId::ROOT, event_loop)?;

        Ok(slf)
    }

    /// Create outstanding windows and input states.
    ///
    /// Errors will be logged.
    fn initialize_all_windows(&mut self, event_loop: &ActiveEventLoop) {
        crate::profile_function!();

        let viewports: Vec<ViewportId> = self.viewports.keys().copied().collect();

        for viewport_id in viewports {
            self.initialize_window_if_due(viewport_id, event_loop);
        }
    }

    fn initialize_window_if_due(&mut self, id: ViewportId, event_loop: &ActiveEventLoop) {
        let viewport = &self.viewports[&id];
        if viewport.window.is_some() && viewport.egui_winit.is_some() {
            return;
        }
        let now = Instant::now();
        if matches!(viewport.draw.attempt(now), Attempt::Wait { .. }) {
            return;
        }
        if let Err(error) = self.initialize_window(id, event_loop) {
            let viewport = self.viewports.get_mut(&id).unwrap();
            let until = viewport.failed(id, now, "its window couldn't be created", &error);
            let delay = repaint_delay(until, now, predicted_frame(&self.egui_ctx));
            self.egui_ctx.request_repaint_after_for(delay, ViewportId::ROOT);
        }
    }

    /// Create the window and input state. Its first draw creates its surface.
    pub(crate) fn initialize_window(
        &mut self,
        viewport_id: ViewportId,
        event_loop: &ActiveEventLoop,
    ) -> Result {
        crate::profile_function!();

        let viewport = self
            .viewports
            .get_mut(&viewport_id)
            .expect("viewport doesn't exist");

        let window = if let Some(window) = &mut viewport.window {
            window
        } else {
            log::debug!("Creating a window for viewport {viewport_id:?}");
            let window_attributes = egui_winit::create_winit_window_attributes(
                &self.egui_ctx,
                event_loop,
                viewport.builder.clone(),
            );
            if window_attributes.transparent()
                && self.gl_config.supports_transparency() == Some(false)
            {
                log::error!("Cannot create transparent window: the GL config does not support it");
            }
            let window =
                glutin_winit::finalize_window(event_loop, window_attributes, &self.gl_config)?;
            apply_builder(&self.egui_ctx, &window, &viewport.builder, &mut viewport.deferred_commands);

            update_viewport_info(&mut viewport.info, &self.egui_ctx, &window, true);
            viewport.window.insert(Arc::new(window))
        };
        let window = Arc::clone(window);

        viewport.egui_winit.get_or_insert_with(|| {
            log::debug!("Initializing egui_winit for viewport {viewport_id:?}");
            egui_winit::State::new(
                self.egui_ctx.clone(),
                viewport_id,
                event_loop,
                Some(window.scale_factor() as f32),
                event_loop.system_theme(),
                self.max_texture_side,
            )
        });

        self.viewport_from_window.insert(window.id(), viewport_id);
        self.window_from_viewport.insert(viewport_id, window.id());

        Ok(())
    }

    /// only applies for android. but we basically drop surface + window and make context not current
    fn on_suspend(&mut self) -> Result {
        log::debug!("received suspend event. dropping window and surface");
        if let Some(current) = self.gl.current_viewport {
            self.gl.release(current);
        }
        for viewport in self.viewports.values_mut() {
            viewport.gl_surface = None;
            viewport.blank = None;
            viewport.swap_interval_set = false;
            viewport.window = None;
        }
        Ok(())
    }

    fn viewport(&self, viewport_id: ViewportId) -> &Viewport {
        self.viewports
            .get(&viewport_id)
            .expect("viewport doesn't exist")
    }

    fn window(&self, viewport_id: ViewportId) -> Arc<Window> {
        self.viewport(viewport_id)
            .window
            .clone()
            .expect("winit window doesn't exist")
    }

    fn resize(&mut self, viewport_id: ViewportId, physical_size: winit::dpi::PhysicalSize<u32>) {
        if cfg!(target_os = "windows") {
            // A WGL surface follows its window's size by itself (glutin's
            // `resize` does nothing there), so no context switch is needed:
            // windows are resized as displays change, when a switch is one
            // the driver may refuse.
            return;
        }

        let width_px = NonZeroU32::new(physical_size.width).unwrap_or(NonZeroU32::MIN);
        let height_px = NonZeroU32::new(physical_size.height).unwrap_or(NonZeroU32::MIN);

        if let Some(viewport) = self.viewports.get(&viewport_id) {
            if let Some(gl_surface) = &viewport.gl_surface {
                match self.gl.make_current(viewport_id, gl_surface) {
                    Ok(()) => {
                        if let Some(context) = &self.gl.context {
                            gl_surface.resize(context, width_px, height_px);
                        }
                    }
                    Err(err) => {
                        log::warn!("Couldn't resize the surface of viewport {viewport_id:?}: {err}");
                    }
                }
            }
        }
    }

    fn get_proc_address(&self, addr: &std::ffi::CStr) -> *const std::ffi::c_void {
        self.gl_config.display().get_proc_address(addr)
    }

    pub(crate) fn remove_viewports_not_in(
        &mut self,
        viewport_output: &ViewportIdMap<ViewportOutput>,
    ) {
        if let Some(current) = self.gl.current_viewport {
            if !viewport_output.contains_key(&current) {
                // The context is current on a surface about to be dropped.
                self.gl.release(current);
            }
        }

        // GC old viewports
        self.viewports
            .retain(|id, _| viewport_output.contains_key(id));
        self.viewport_from_window
            .retain(|_, id| viewport_output.contains_key(id));
        self.window_from_viewport
            .retain(|id, _| viewport_output.contains_key(id));
    }

    fn handle_viewport_output(
        &mut self,
        event_loop: &ActiveEventLoop,
        egui_ctx: &egui::Context,
        viewport_output: &ViewportIdMap<ViewportOutput>,
    ) {
        crate::profile_function!();

        for (
            viewport_id,
            ViewportOutput {
                parent,
                class,
                builder,
                viewport_ui_cb,
                mut commands,
                repaint_delay: _, // ignored - we listened to the repaint callback instead
            },
        ) in viewport_output.clone()
        {
            let ids = ViewportIdPair::from_self_and_parent(viewport_id, parent);

            let viewport = initialize_or_update_viewport(
                &mut self.viewports,
                &mut self.gl,
                ids,
                class,
                builder,
                viewport_ui_cb,
            );

            if let Some(window) = &viewport.window {
                #[cfg(target_os = "linux")]
                let old_inner_size = inner_size(window);

                viewport.deferred_commands.append(&mut commands);

                egui_winit::process_viewport_commands(
                    egui_ctx,
                    &mut viewport.info,
                    ready_commands(&mut viewport.deferred_commands, || can_describe(window)),
                    window,
                    &mut viewport.actions_requested,
                );

                // For Wayland : https://github.com/emilk/egui/issues/4196
                #[cfg(target_os = "linux")]
                {
                    let new_inner_size = inner_size(window);
                    if new_inner_size != old_inner_size {
                        let [width, height] = new_inner_size;
                        self.resize(viewport_id, winit::dpi::PhysicalSize::new(width, height));
                    }
                }
            }
        }

        // Create windows for any new viewports:
        self.initialize_all_windows(event_loop);

        self.remove_viewports_not_in(viewport_output);
    }
}

fn initialize_or_update_viewport<'a>(
    viewports: &'a mut ViewportIdMap<Viewport>,
    gl: &mut GlState,
    ids: ViewportIdPair,
    class: ViewportClass,
    mut builder: ViewportBuilder,
    viewport_ui_cb: Option<Arc<dyn Fn(&egui::Context) + Send + Sync>>,
) -> &'a mut Viewport {
    crate::profile_function!();

    if builder.icon.is_none() {
        // Inherit icon from parent
        builder.icon = viewports
            .get_mut(&ids.parent)
            .and_then(|vp| vp.builder.icon.clone());
    }

    match viewports.entry(ids.this) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            // New viewport:
            log::debug!("Creating new viewport {:?} ({:?})", ids.this, builder.title);
            entry.insert(Viewport {
                ids,
                class,
                builder,
                deferred_commands: vec![],
                info: Default::default(),
                actions_requested: Default::default(),
                viewport_ui_cb,
                window: None,
                egui_winit: None,
                gl_surface: None,
                draw: DrawHealth::default(),
                transparent_frame: false,
                blank: None,
                swap_interval_set: false,
            })
        }

        std::collections::hash_map::Entry::Occupied(mut entry) => {
            // Patch an existing viewport:
            let viewport = entry.get_mut();

            viewport.ids.parent = ids.parent;
            viewport.class = class;
            viewport.viewport_ui_cb = viewport_ui_cb;

            let (mut delta_commands, recreate) = viewport.builder.patch(builder);

            if recreate {
                log::debug!(
                    "Recreating window for viewport {:?} ({:?})",
                    ids.this,
                    viewport.builder.title
                );
                // The surface first, its device context released while its
                // window is still there, and not while the context is current on it.
                gl.release(ids.this);
                viewport.gl_surface = None;
                viewport.blank = None;
                viewport.swap_interval_set = false;
                viewport.window = None;
                viewport.egui_winit = None;
            }

            viewport.deferred_commands.append(&mut delta_commands);

            entry.into_mut()
        }
    }
}

/// This is called (via a callback) by user code to render immediate viewports,
/// i.e. viewport that are directly nested inside a parent viewport.
fn render_immediate_viewport(
    egui_ctx: &egui::Context,
    glutin: &RefCell<GlutinWindowContext>,
    painter: &RefCell<egui_glow::Painter>,
    beginning: Instant,
    immediate_viewport: ImmediateViewport<'_>,
) {
    crate::profile_function!();

    let ImmediateViewport {
        ids,
        builder,
        mut viewport_ui_cb,
    } = immediate_viewport;

    let viewport_id = ids.this;

    {
        let mut glutin = glutin.borrow_mut();
        let glutin = &mut *glutin;

        initialize_or_update_viewport(
            &mut glutin.viewports,
            &mut glutin.gl,
            ids,
            ViewportClass::Immediate,
            builder,
            None,
        );

        event_loop_context::with_current_event_loop(|event_loop| {
            glutin.initialize_window_if_due(viewport_id, event_loop);
        });
    }

    let input = {
        let mut glutin = glutin.borrow_mut();

        let mut raw_input = glutin.viewports.get_mut(&viewport_id).unwrap().take_input(egui_ctx);
        raw_input.viewports = glutin
            .viewports
            .iter()
            .map(|(id, viewport)| (*id, viewport.info.clone()))
            .collect();
        raw_input.time = Some(beginning.elapsed().as_secs_f64());
        raw_input
    };

    // ---------------------------------------------------
    // Call the user ui-code, which could re-entrantly call this function again!
    // No locks may be hold while calling this function.

    let egui::FullOutput {
        platform_output,
        textures_delta,
        shapes,
        pixels_per_point,
        viewport_output,
    } = egui_ctx.run(input, |ctx| {
        viewport_ui_cb(ctx);
    });

    // ---------------------------------------------------

    let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);

    let mut glutin = glutin.borrow_mut();

    let GlutinWindowContext {
        gl,
        gl_config,
        pending_textures,
        viewports,
        ..
    } = &mut *glutin;

    // Textures change whether or not this frame can be drawn.
    queue_textures(pending_textures, textures_delta);

    // When to draw this window again, after it couldn't be drawn.
    let mut retry_at = None;
    let now = Instant::now();

    if let Some(viewport) = viewports.get_mut(&viewport_id) {
        viewport.info.events.clear(); // they should have been processed
        viewport.transparent_frame = clipped_primitives.is_empty() && viewport.builder.transparent == Some(true);

        if let Some(window) = viewport.window.clone() {
            let screen_size_in_pixels = inner_size(&window);

            if is_drawable(screen_size_in_pixels) {
                let ready = viewport.begin_frame(viewport_id, gl, gl_config, now).and_then(|()| {
                    upload_pending(pending_textures, |id, image| painter.borrow_mut().try_set_texture(id, image))
                        .map_err(|err| viewport.failed(viewport_id, now, TEXTURE_FAILED, &err))
                });
                match ready {
                    Err(until) => retry_at = Some(until),
                    Ok(()) => {
                        let mut painter = painter.borrow_mut();
                        egui_glow::painter::clear(
                            painter.gl(),
                            screen_size_in_pixels,
                            [0.0, 0.0, 0.0, 0.0],
                        );

                        painter.paint_primitives(screen_size_in_pixels, pixels_per_point, &clipped_primitives);
                        for id in pending_textures.free.drain(..) {
                            painter.free_texture(id);
                        }

                        let shown = match viewport.gl_surface.as_ref() {
                            Some(gl_surface) => gl.swap(gl_surface),
                            None => Err(glutin::error::ErrorKind::BadSurface.into()),
                        };
                        retry_at = viewport.end_frame(viewport_id, shown, None, now);
                    }
                }
            }

            if let Some(egui_winit) = viewport.egui_winit.as_mut() {
                egui_winit.handle_platform_output(&window, platform_output);
            }
        }
    }

    if let Some(until) = retry_at {
        // The root's frames draw the immediate viewports (and the root's
        // window exists even when this one couldn't be made).
        let delay = repaint_delay(until, now, predicted_frame(egui_ctx));
        egui_ctx.request_repaint_after_for(delay, ViewportId::ROOT);
    }

    event_loop_context::with_current_event_loop(|event_loop| {
        glutin.handle_viewport_output(event_loop, egui_ctx, &viewport_output);
    });
}

#[cfg(feature = "__screenshot")]
fn save_screenshot_and_exit(
    path: &str,
    painter: &egui_glow::Painter,
    screen_size_in_pixels: [u32; 2],
) {
    assert!(
        path.ends_with(".png"),
        "Expected EFRAME_SCREENSHOT_TO to end with '.png', got {path:?}"
    );
    let screenshot = painter.read_screen_rgba(screen_size_in_pixels);
    image::save_buffer(
        path,
        screenshot.as_raw(),
        screenshot.width() as u32,
        screenshot.height() as u32,
        image::ColorType::Rgba8,
    )
    .unwrap_or_else(|err| {
        panic!("Failed to save screenshot to {path:?}: {err}");
    });
    log::info!("Screenshot saved to {path:?}.");

    #[allow(clippy::exit)]
    std::process::exit(0);
}
