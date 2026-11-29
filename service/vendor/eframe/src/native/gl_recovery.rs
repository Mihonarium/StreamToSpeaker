// Written for the copy of eframe kept with Stream To Speaker, and licensed
// like the rest of it: MIT OR Apache-2.0 (LICENSE-MIT, LICENSE-APACHE).

//! When a window whose OpenGL drawing failed is drawn again, and when a
//! window needs no drawing at all.
//!
//! On Windows the display driver may refuse, for a moment or for longer, to
//! make the OpenGL context current on a window (`wglMakeCurrent` returns
//! FALSE, often with no error code) or to show a frame (`SwapBuffers`): while
//! a display sleeps, wakes or is re-enumerated, while the session is remote,
//! while the driver restarts. A window whose frame couldn't be drawn is tried
//! again after a wait that doubles with each failure in a row, from a tenth
//! of a second up to two seconds; before the try that follows its second
//! failure in a row, and its 4th, 8th, 16th and so on, it gets a new surface
//! (another GetDC for the window on Windows), in case the old
//! one went bad. The failures come in powers of two so that a long outage
//! makes few new surfaces: glutin leaks one device context of the window each
//! time it makes one.
//!
//! This file uses nothing but `std` and `egui`, so that its tests also run
//! where the windows don't: the app builds it into its own tests too.

use std::time::{Duration, Instant};

/// The wait after the first failure in a row; it doubles with each further one.
const FIRST_WAIT: Duration = Duration::from_millis(100);
/// The longest wait between two tries.
const LONGEST_WAIT: Duration = Duration::from_secs(2);
/// How often a run of failures that goes on is told in the log again.
pub(crate) const WARN_EVERY: Duration = Duration::from_secs(60);
/// How often a window that shows only its clear colour is drawn all the
/// same: a display reset may have lost its picture.
pub(crate) const REDRAW_BLANK_EVERY: Duration = Duration::from_secs(60);
/// How long a window that should be shown may go undrawn before the app is
/// told (see `drawing_stalled`).
pub(crate) const STALL_AFTER: Duration = Duration::from_secs(10);

/// How drawing a window went lately.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DrawHealth {
    /// Tries that failed in a row; 0 while drawing works.
    failures: u32,
    /// When the first of them failed.
    since: Option<Instant>,
    /// No try before this.
    next_try: Option<Instant>,
    /// When the run of failures was last told in the log.
    told_at: Option<Instant>,
}

/// A pending startup retry. Each failure replaces the error and wake time;
/// the deadline belongs to the first failure across all startup stages.
pub(crate) struct StartupRetry<E> {
    error: E,
    at: Instant,
    deadline: Option<Instant>,
}

impl<E> StartupRetry<E> {
    pub(crate) fn failed(
        pending: &mut Option<Self>, error: E, now: Instant, retry_at: Instant, patience: Option<Duration>,
    ) -> Result<Instant, E> {
        let deadline = match pending {
            Some(last) => last.deadline,
            None => patience.and_then(|duration| now.checked_add(duration)),
        };
        if deadline.is_some_and(|end| now >= end) {
            return Err(error);
        }
        let at = deadline.map_or(retry_at, |end| retry_at.min(end));
        *pending = Some(Self { error, at, deadline });
        Ok(at)
    }

    /// An early resume must keep the scheduled wake, including a wake at the deadline.
    pub(crate) fn wait(pending: &mut Option<Self>, now: Instant) -> Result<Option<Instant>, E> {
        match pending.take() {
            Some(last) if last.deadline.is_some_and(|end| now >= end) => Err(last.error),
            last => {
                let at = last.as_ref().map(|last| last.at).filter(|&at| now < at);
                *pending = last;
                Ok(at)
            }
        }
    }
}

/// What the log says about a failed try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    /// The first failure of a run: a warning.
    First,
    /// The run went on for another minute: a warning again, with how many
    /// tries failed and for how long.
    Still { failures: u32, during: Duration },
    /// Any other: a line at debug level.
    Again,
}

/// What to do about a window's frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attempt {
    /// Draw it; first give the window a new surface when `fresh_surface`.
    Draw { fresh_surface: bool },
    /// Leave the driver alone for this window until then.
    Wait { until: Instant },
}

impl DrawHealth {
    /// Discard actions meant for the old picture, including a button or key
    /// held before the first refusal. Keep focus, time and viewport events,
    /// and where the pointer is: that is no action, and the first frame shown
    /// again must light up what is under the pointer, not what was.
    pub(crate) fn filter_input(&self, ctx: &egui::Context, input: &mut egui::RawInput, has_size: bool) {
        if self.failures > 0 || !has_size {
            use egui::Event::{PointerGone, PointerMoved, WindowFocused};
            let moved = input.events.iter().rev().find(|e| matches!(e, PointerMoved(_) | PointerGone)).cloned();
            let known = ctx.input_for(input.viewport_id, |state| state.pointer.latest_pos());
            input.events.retain(|e| matches!(e, WindowFocused(_)));
            input.modifiers = Default::default();
            input.hovered_files.clear();
            input.dropped_files.clear();
            ctx.input_mut_for(input.viewport_id, |state| {
                state.pointer = Default::default();
                state.keys_down.clear();
            });
            input.events.extend(moved.or(known.map(PointerMoved)));
        }
    }

    /// What to do about a frame of this window at `now`.
    pub(crate) fn attempt(&self, now: Instant) -> Attempt {
        match self.next_try {
            Some(until) if now < until => Attempt::Wait { until },
            _ => Attempt::Draw {
                fresh_surface: self.failures >= 2 && self.failures.is_power_of_two(),
            },
        }
    }

    /// A try failed at `now`: when to try again, and what the log says.
    pub(crate) fn failed(&mut self, now: Instant) -> (Instant, Report) {
        let report = if self.failures == 0 {
            self.told_at = Some(now);
            Report::First
        } else if self.told_at.is_some_and(|at| now.saturating_duration_since(at) >= WARN_EVERY) {
            self.told_at = Some(now);
            Report::Still {
                failures: self.failures + 1,
                during: now.saturating_duration_since(self.since.unwrap_or(now)),
            }
        } else {
            Report::Again
        };
        self.failures = self.failures.saturating_add(1);
        self.since.get_or_insert(now);
        let until = now + wait_after(self.failures);
        self.next_try = Some(until);
        (until, report)
    }

    /// At `now`: how long this window has gone undrawn and how many tries
    /// failed, once that is [`STALL_AFTER`] or more.
    pub(crate) fn stalled(&self, now: Instant) -> Option<(Duration, u32)> {
        let during = now.saturating_duration_since(self.since?);
        (self.failures > 0 && during >= STALL_AFTER).then_some((during, self.failures))
    }

    /// A try worked at `now`: how many failed in a row before it and for how
    /// long, if any did.
    pub(crate) fn worked(&mut self, now: Instant) -> Option<(u32, Duration)> {
        let before = std::mem::take(self);
        (before.failures > 0).then(|| {
            let since = before.since.unwrap_or(now);
            (before.failures, now.saturating_duration_since(since))
        })
    }
}

/// The delay to ask egui for so that a repaint lands no earlier than
/// `until`, at `now`, with egui predicting frames of `predicted_frame`.
/// egui takes one predicted frame off every delay it is given, so as not to
/// overshoot; a retry asked for with the bare wait came a frame early, found
/// its window still waiting, and was asked for again with no delay at all,
/// frame after frame.
pub(crate) fn repaint_delay(until: Instant, now: Instant, predicted_frame: Duration) -> Duration {
    until.saturating_duration_since(now) + predicted_frame
}

/// The wait after `failures` failures in a row.
fn wait_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    FIRST_WAIT.saturating_mul(1 << doublings).min(LONGEST_WAIT)
}

/// A frame that showed nothing but the clear colour, at a size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BlankFrame {
    pub(crate) size: [u32; 2],
    pub(crate) clear_color: [f32; 4],
}

/// Whether a frame must be drawn at `now`: anything but the clear colour, a
/// picture that differs from the blank one the window last showed
/// (`shown`, with when it was drawn), or an action that reads the frame back
/// (a screenshot) needs it, and so does a blank picture a minute old. A
/// window that only ever shows the clear colour (the app's root window,
/// which only holds the others) then touches the driver once a minute, not
/// on every frame.
pub(crate) fn needs_drawing(
    shown: Option<(BlankFrame, Instant)>,
    this_frame: BlankFrame,
    blank: bool,
    actions_waiting: bool,
    now: Instant,
) -> bool {
    let fresh = |(frame, at): (BlankFrame, Instant)| {
        frame == this_frame && now.saturating_duration_since(at) < REDRAW_BLANK_EVERY
    };
    !blank || actions_waiting || !shown.is_some_and(fresh)
}

/// Consume uploads only after the driver accepts them. Frees wait for painting.
pub(crate) fn upload_pending<E>(
    pending: &mut egui::TexturesDelta,
    mut upload: impl FnMut(egui::TextureId, &egui::epaint::ImageDelta) -> Result<(), E>,
) -> Result<(), E> {
    let mut accepted = 0;
    let result = pending.set.iter().try_for_each(|(id, image)| {
        upload(*id, image)?;
        accepted += 1;
        Ok(())
    });
    pending.set.drain(..accepted);
    result
}

/// Add the texture changes of a pass, `newer`, to those waiting for a frame
/// to be drawn (`pending`), keeping only what still matters, so that the
/// queue discards superseded uploads: while windows are at two
/// scales egui sends the whole font atlas on every pass, and a window that
/// isn't drawn (minimized, blank, refused) would otherwise gather a copy per
/// pass without end.
///
/// A whole image for a texture replaces what was queued for it. A texture
/// freed in an earlier pass has its queued images dropped and its free kept
/// (it may have been uploaded before); one freed in this pass keeps them,
/// since this pass's frame may still show it (egui frees textures after
/// the frame is painted). A new part replaces any parts it covers. Other
/// parts of an image keep their order after its whole
/// image. Applying the queue gives the textures that applying every change in
/// order gives. (egui never gives a freed texture's id to another texture.)
pub(crate) fn queue_textures(pending: &mut egui::TexturesDelta, newer: egui::TexturesDelta) {
    let freed_before = &pending.free;
    pending.set.retain(|(id, _)| !freed_before.contains(id));
    for (id, delta) in newer.set {
        pending.set.retain(|(queued, older)| {
            if *queued != id {
                return true;
            }
            match (delta.pos, older.pos) {
                (None, _) => false,
                (Some([x, y]), Some([ox, oy])) => {
                    let covered = x <= ox && y <= oy
                        && ox + older.image.width() <= x + delta.image.width()
                        && oy + older.image.height() <= y + delta.image.height();
                    !covered
                }
                (Some(_), None) => true,
            }
        });
        pending.set.push((id, delta));
    }
    for id in newer.free {
        if !pending.free.contains(&id) {
            pending.free.push(id);
        }
    }
}

/// Keep the latest size and each of its bounds, in request order, until
/// Windows can read the current size. Other commands can run now.
pub(crate) fn ready_commands(
    pending: &mut Vec<egui::ViewportCommand>,
    can_size: impl FnOnce() -> bool,
) -> Vec<egui::ViewportCommand> {
    let mut ready = std::mem::take(pending);
    use egui::ViewportCommand::{InnerSize, MaxInnerSize, MinInnerSize};
    let reads_size = |c: &egui::ViewportCommand| matches!(c, InnerSize(_) | MinInnerSize(_) | MaxInnerSize(_));
    if ready.iter().any(reads_size) && !can_size() {
        ready.retain(|command| {
            if reads_size(command) {
                pending.retain(|old| std::mem::discriminant(old) != std::mem::discriminant(command));
                pending.push(command.clone());
                false
            } else {
                true
            }
        });
    }
    ready
}

/// Driver refusals made up, for trying all this on a machine whose driver
/// never refuses. Only a build with debug assertions makes them:
///
/// - with `EFRAME_FAIL_GL_SWITCH=<f>/<p>` (two whole numbers of seconds,
///   0 < f < p): in the last `f` seconds of every `p` seconds after the
///   first switch, every other context switch fails, and the frame drawn
///   after each one between them isn't shown, as when `SwapBuffers` is
///   refused;
/// - with `EFRAME_FAIL_FIRST_GL_SWITCHES=<n>`: the first `n` context
///   switches to app windows fail, starting with the root's surface.
///
/// While they are made up, every frame switches the context, even to the
/// surface it is current on already, so that they reach every frame: a
/// window drawn alone would otherwise switch only once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InjectedFailures {
    /// How long switches fail, and how often.
    pattern: Option<(Duration, Duration)>,
    /// When the first switch after the `first` ones was asked for.
    start: Option<Instant>,
    /// Switches still to fail from the start.
    first: u32,
    /// The last switch in a failing stretch was refused.
    refused_last: bool,
    /// The frame drawn after the last switch isn't to be shown.
    refuse_frame: bool,
}

impl InjectedFailures {
    /// From the environment, in a build with debug assertions; none otherwise.
    pub(crate) fn from_env() -> Self {
        let read = |name: &str| {
            if cfg!(debug_assertions) {
                std::env::var(name).ok()
            } else {
                None
            }
        };
        let failures = Self::parse(
            read("EFRAME_FAIL_GL_SWITCH").as_deref(),
            read("EFRAME_FAIL_FIRST_GL_SWITCHES").as_deref(),
        );
        if let Some((fail, period)) = failures.pattern {
            log::warn!(
                "EFRAME_FAIL_GL_SWITCH: for {}s of every {}s every other OpenGL context switch fails, and the frames between aren't shown",
                fail.as_secs(),
                period.as_secs()
            );
        }
        if failures.first > 0 {
            log::warn!(
                "EFRAME_FAIL_FIRST_GL_SWITCHES: the first {} OpenGL context switches fail",
                failures.first
            );
        }
        failures
    }

    /// From the values of `EFRAME_FAIL_GL_SWITCH` and
    /// `EFRAME_FAIL_FIRST_GL_SWITCHES`: none unless well formed.
    pub(crate) fn parse(pattern: Option<&str>, first: Option<&str>) -> Self {
        let pattern = pattern.and_then(|v| {
            let (fail, period) = v.trim().split_once('/')?;
            let (fail, period) = (fail.trim().parse::<u64>().ok()?, period.trim().parse::<u64>().ok()?);
            (0 < fail && fail < period).then(|| (Duration::from_secs(fail), Duration::from_secs(period)))
        });
        let first = first.and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
        Self { pattern, first, ..Self::default() }
    }

    /// Whether refusals are made up at all.
    pub(crate) fn active(&self) -> bool {
        self.pattern.is_some() || self.first > 0
    }

    /// Whether a switch asked for at `now` fails.
    pub(crate) fn switch_fails(&mut self, now: Instant) -> bool {
        self.refuse_frame = false;
        if self.first > 0 {
            self.first -= 1;
            return true;
        }
        let Some((fail, period)) = self.pattern else {
            return false;
        };
        let start = *self.start.get_or_insert(now);
        let into = now.saturating_duration_since(start).as_millis() % period.as_millis();
        if into < period.as_millis() - fail.as_millis() {
            self.refused_last = false;
            return false;
        }
        self.refused_last = !self.refused_last;
        self.refuse_frame = !self.refused_last;
        self.refused_last
    }

    /// Whether the frame drawn after the last switch isn't shown.
    pub(crate) fn swap_fails(&mut self) -> bool {
        std::mem::take(&mut self.refuse_frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn startup_waits_until_the_shared_deadline_and_returns_the_last_error() {
        let now = Instant::now();
        let end = now + ms(150);
        let patience = Some(ms(150));
        let mut retry = None;
        assert_eq!(StartupRetry::failed(&mut retry, "setup", now, now + ms(100), patience), Ok(now + ms(100)));
        assert_eq!(StartupRetry::wait(&mut retry, now + ms(100)), Ok(None));
        assert_eq!(StartupRetry::failed(&mut retry, "surface", now + ms(100), now + ms(300), patience), Ok(end));
        assert_eq!(StartupRetry::wait(&mut retry, now + ms(110)), Ok(Some(end)));
        assert_eq!(StartupRetry::wait(&mut retry, end), Err("surface"));
        assert_eq!(StartupRetry::failed(&mut retry, "painter", now, end, Some(Duration::ZERO)), Err("painter"));
        assert_eq!(StartupRetry::failed(&mut retry, "sign-in", now, end, None), Ok(end));
        assert_eq!(StartupRetry::wait(&mut retry, end + Duration::from_secs(3600)), Ok(None));
    }

    #[test]
    fn a_refused_window_drops_actions_and_held_input_until_a_frame_is_shown() {
        use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, ViewportId};
        let ctx = egui::Context::default();
        let id = ViewportId::from_hash_of("panel");
        let now = Instant::now();
        let mut health = DrawHealth::default();
        let mut input = RawInput { viewport_id: id, ..Default::default() };
        input.viewports.entry(id).or_default();
        input.events = vec![
            Event::PointerButton { pos: Pos2::ZERO, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
        ];
        let _ = ctx.run(input.clone(), |_| {});
        assert!(ctx.input_for(id, |i| i.pointer.any_down() && i.key_down(Key::Enter)));
        health.failed(now);
        input.modifiers = Modifiers::CTRL;
        health.filter_input(&ctx, &mut input, true);
        // The press and the key are gone; where the pointer was stays known.
        assert_eq!(input.events, [Event::PointerMoved(Pos2::ZERO)]);
        assert_eq!(input.modifiers, Modifiers::NONE);
        assert!(ctx.input_for(id, |i| !i.pointer.any_down() && !i.key_down(Key::Enter)));
        // A move made while nothing is drawn is where the pointer is when a
        // frame is shown again; a click made meanwhile is not carried along.
        let there = Pos2::new(40.0, 90.0);
        input.events = vec![
            Event::PointerMoved(Pos2::new(1.0, 2.0)),
            Event::PointerButton { pos: Pos2::new(1.0, 2.0), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(there),
        ];
        health.filter_input(&ctx, &mut input, true);
        assert_eq!(input.events, [Event::PointerMoved(there)]);
        let _ = ctx.run(input.clone(), |_| {});
        assert!(ctx.input_for(id, |i| i.pointer.latest_pos() == Some(there) && !i.pointer.any_down()));
        input.events = vec![Event::PointerGone];
        health.filter_input(&ctx, &mut input, true);
        assert_eq!(input.events, [Event::PointerGone]);
        let _ = ctx.run(input.clone(), |_| {});
        input.events.clear();
        health.worked(now);
        input.events.push(Event::Text("a".into()));
        health.filter_input(&ctx, &mut input, true);
        assert_eq!(input.events, [Event::Text("a".into())]);
        input.time = Some(12.0);
        input.viewports.get_mut(&id).unwrap().events.push(egui::ViewportEvent::Close);
        health.filter_input(&ctx, &mut input, false);
        assert!(input.events.is_empty());
        assert_eq!(input.time, Some(12.0));
        assert!(input.viewport().close_requested());
    }

    #[test]
    fn unreadable_rectangles_defer_only_the_latest_size_and_let_quit_through() {
        use egui::ViewportCommand::{Close, InnerSize, MaxInnerSize, MinInnerSize};
        let last = [
            MaxInnerSize(egui::vec2(300.0, 800.0)), MinInnerSize(egui::vec2(10.0, 20.0)),
            InnerSize(egui::vec2(50.0, 80.0)),
        ];
        let mut commands = vec![InnerSize(egui::vec2(1.0, 1.0)), MinInnerSize(egui::Vec2::ZERO), Close];
        commands.extend_from_slice(&last);
        assert_eq!(ready_commands(&mut commands, || false), [Close]);
        assert!(ready_commands(&mut commands, || false).is_empty());
        assert_eq!(ready_commands(&mut commands, || true), last);
        assert!(commands.is_empty());
    }

    #[test]
    fn a_window_that_failed_waits_longer_after_each_failure_up_to_two_seconds() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        assert_eq!(health.attempt(t0), Attempt::Draw { fresh_surface: false });
        let mut now = t0;
        let mut waits = Vec::new();
        for _ in 0..8 {
            let (until, _) = health.failed(now);
            waits.push(until - now);
            // Not before the wait is over; then a try.
            assert_eq!(health.attempt(until - ms(1)), Attempt::Wait { until });
            assert!(matches!(health.attempt(until), Attempt::Draw { .. }));
            now = until;
        }
        assert_eq!(waits, [100, 200, 400, 800, 1600, 2000, 2000, 2000].map(ms));
    }

    #[test]
    fn only_the_first_failure_of_a_run_is_the_first() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        assert_eq!(health.failed(t0).1, Report::First);
        assert_eq!(health.failed(t0 + ms(100)).1, Report::Again);
        assert_eq!(health.worked(t0 + ms(400)), Some((2, ms(400))));
        assert_eq!(health.failed(t0 + ms(500)).1, Report::First, "a new run after drawing worked again");
    }

    #[test]
    fn a_run_of_failures_that_goes_on_is_told_again_every_minute() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        let mut now = t0;
        let mut told = Vec::new();
        // A try every 2 s (the longest wait) for three and a half minutes.
        while now <= t0 + Duration::from_secs(210) {
            let (_, report) = health.failed(now);
            if report != Report::Again {
                told.push((now - t0, report));
            }
            now += Duration::from_secs(2);
        }
        let s = Duration::from_secs;
        assert_eq!(
            told,
            [
                (s(0), Report::First),
                (s(60), Report::Still { failures: 31, during: s(60) }),
                (s(120), Report::Still { failures: 61, during: s(120) }),
                (s(180), Report::Still { failures: 91, during: s(180) }),
            ]
        );
    }

    #[test]
    fn a_window_undrawn_for_ten_seconds_is_stalled_until_drawing_works() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        assert_eq!(health.stalled(t0), None, "drawing works");
        health.failed(t0);
        health.failed(t0 + Duration::from_secs(4));
        assert_eq!(health.stalled(t0 + ms(9_999)), None);
        assert_eq!(health.stalled(t0 + Duration::from_secs(10)), Some((Duration::from_secs(10), 2)));
        health.worked(t0 + Duration::from_secs(11));
        assert_eq!(health.stalled(t0 + Duration::from_secs(12)), None);
    }

    #[test]
    fn a_window_gets_a_new_surface_after_its_2nd_4th_and_8th_failure_in_a_row() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        let mut fresh = Vec::new();
        for n in 1..=16u32 {
            let (until, _) = health.failed(t0);
            if let Attempt::Draw { fresh_surface: true } = health.attempt(until) {
                fresh.push(n);
            }
        }
        assert_eq!(fresh, [2, 4, 8, 16]);
    }

    #[test]
    fn drawing_that_works_again_ends_the_wait_and_reports_the_run() {
        let t0 = Instant::now();
        let mut health = DrawHealth::default();
        assert_eq!(health.worked(t0), None, "nothing to report while drawing works");
        health.failed(t0);
        health.failed(t0 + ms(100));
        health.failed(t0 + ms(300));
        assert_eq!(health.worked(t0 + ms(700)), Some((3, ms(700))));
        assert_eq!(health, DrawHealth::default());
        assert_eq!(health.attempt(t0 + ms(701)), Attempt::Draw { fresh_surface: false });
    }

    #[test]
    fn a_retry_asked_of_egui_lands_no_earlier_than_its_time() {
        // egui takes one predicted frame off every delay it is given, so as
        // not to overshoot (egui's context.rs, request_repaint_after).
        let egui_waits = |delay: Duration, frame: Duration| delay.saturating_sub(frame);
        let t0 = Instant::now();
        for frame in [Duration::ZERO, ms(16), ms(33)] {
            for wait in [ms(0), ms(10), ms(100), ms(2_000)] {
                let until = t0 + wait;
                let delay = repaint_delay(until, t0, frame);
                assert!(t0 + egui_waits(delay, frame) >= until, "a frame of {frame:?}, a wait of {wait:?}");
                assert!(delay <= wait + frame, "and no more than a frame late");
            }
        }
    }

    #[test]
    fn a_blank_window_is_drawn_once_per_size_and_colour() {
        let t0 = Instant::now();
        let clear = [0.0; 4];
        let frame = BlankFrame { size: [1, 1], clear_color: clear };
        let shown = Some((frame, t0));
        // Never drawn: draw it.
        assert!(needs_drawing(None, frame, true, false, t0));
        // Shown already: nothing to do.
        assert!(!needs_drawing(shown, frame, true, false, t0 + ms(10)));
        // Another size, another colour, something to show, a screenshot.
        assert!(needs_drawing(shown, BlankFrame { size: [2, 1], ..frame }, true, false, t0));
        assert!(needs_drawing(shown, BlankFrame { clear_color: [1.0; 4], ..frame }, true, false, t0));
        assert!(needs_drawing(shown, frame, false, false, t0));
        assert!(needs_drawing(shown, frame, true, true, t0));
        // Drawn again after a minute, in case a display reset lost it.
        assert!(!needs_drawing(shown, frame, true, false, t0 + Duration::from_secs(59)));
        assert!(needs_drawing(shown, frame, true, false, t0 + REDRAW_BLANK_EVERY));
    }

    use egui::epaint::{ColorImage, ImageData, ImageDelta};
    use egui::{Color32, TextureId, TextureOptions, TexturesDelta};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// An image of `size` filled with `v`.
    fn image(size: [usize; 2], v: u8) -> ImageData {
        ImageData::Color(Arc::new(ColorImage::new(size, Color32::from_gray(v))))
    }

    fn whole(size: [usize; 2], v: u8) -> ImageDelta {
        ImageDelta::full(image(size, v), TextureOptions::LINEAR)
    }

    fn part(at: [usize; 2], size: [usize; 2], v: u8) -> ImageDelta {
        ImageDelta::partial(at, image(size, v), TextureOptions::LINEAR)
    }

    /// The textures as a painter holds them after `delta`: every set in
    /// order, then the frees, as egui_glow applies one frame's changes.
    fn apply(textures: &mut HashMap<TextureId, ColorImage>, delta: &TexturesDelta) {
        for (id, d) in &delta.set {
            let ImageData::Color(img) = &d.image else { unreachable!() };
            match d.pos {
                None => {
                    textures.insert(*id, (**img).clone());
                }
                Some([x, y]) => {
                    let t = textures.get_mut(id).expect("a part of a texture never set whole");
                    for row in 0..img.size[1] {
                        for col in 0..img.size[0] {
                            t.pixels[(y + row) * t.size[0] + x + col] = img.pixels[row * img.size[0] + col];
                        }
                    }
                }
            }
        }
        for id in &delta.free {
            textures.remove(id);
        }
    }

    /// A long run of passes, none of them drawn: the font atlas sent whole on
    /// every pass (egui does that while windows are at two scales), a
    /// texture patched now and then, one made and freed.
    fn passes() -> Vec<TexturesDelta> {
        let font = TextureId::default();
        let icon = TextureId::User(1);
        let brief = TextureId::User(2);
        (0..400)
            .map(|n| {
                let mut d = TexturesDelta::default();
                d.set.push((font, whole([64, 16], (n % 250) as u8)));
                if n == 0 {
                    d.set.push((icon, whole([8, 8], 1)));
                }
                if n % 7 == 3 {
                    d.set.push((icon, part([n % 6, n % 5], [2, 2], (n % 200) as u8)));
                }
                if n == 10 {
                    d.set.push((brief, whole([4, 4], 9)));
                }
                if n == 11 {
                    d.free.push(brief);
                }
                d
            })
            .collect()
    }

    #[test]
    fn a_refused_upload_keeps_the_image_later_patches_and_frees_for_the_next_frame() {
        let id = TextureId::Managed(0);
        let other = TextureId::Managed(1);
        let mut pending = TexturesDelta {
            set: vec![(other, whole([2, 2], 1)), (id, whole([2, 2], 2)), (id, part([0, 0], [1, 1], 3))],
            free: vec![other],
        };
        let mut uploaded = Vec::new();
        let fail = upload_pending(&mut pending, |tex, _| {
            if tex == id { Err(()) } else { uploaded.push(tex); Ok(()) }
        });
        assert_eq!(fail, Err(()));
        assert_eq!(uploaded, [other]);
        assert_eq!(pending.free, [other]);
        let mut positions = Vec::new();
        upload_pending(&mut pending, |tex, image| {
            assert_eq!(tex, id);
            positions.push(image.pos);
            Ok::<_, ()>(())
        }).unwrap();
        assert_eq!(positions, [None, Some([0, 0])]);
        assert!(pending.set.is_empty());
        assert_eq!(pending.free, [other]);
    }

    #[test]
    fn patches_to_the_same_pixels_do_not_accumulate_during_a_refusal() {
        let mut pending = TexturesDelta::default();
        for n in 0..250 {
            queue_textures(&mut pending, TexturesDelta {
                set: vec![(TextureId::User(1), part([3, 4], [2, 2], n))], free: vec![],
            });
        }
        assert_eq!(pending.set.len(), 1);
        assert!(pending.set[0].1.image == part([3, 4], [2, 2], 249).image);
    }

    #[test]
    fn texture_changes_waiting_for_a_frame_stay_bounded() {
        let mut pending = TexturesDelta::default();
        for delta in passes() {
            queue_textures(&mut pending, delta);
        }
        // One whole font atlas, the icon's whole image and its parts since,
        // and the freed texture's free; nothing of the 400 atlas copies.
        let fonts = pending.set.iter().filter(|(id, _)| *id == TextureId::default()).count();
        assert_eq!(fonts, 1);
        assert!(pending.set.len() <= 2 + 400 / 7 + 1, "{} sets queued", pending.set.len());
        assert_eq!(pending.free, [TextureId::User(2)], "a free is kept");
    }

    #[test]
    fn the_queued_changes_give_the_textures_every_change_in_order_gives() {
        for drawn_every in [usize::MAX, 50, 13, 1] {
            // One painter fed every pass's changes; another fed the queue,
            // emptied whenever a frame is drawn.
            let (mut each, mut queued) = (HashMap::new(), HashMap::new());
            let mut pending = TexturesDelta::default();
            for (n, delta) in passes().into_iter().enumerate() {
                apply(&mut each, &delta);
                queue_textures(&mut pending, delta);
                if n % drawn_every == 0 {
                    apply(&mut queued, &std::mem::take(&mut pending));
                }
            }
            apply(&mut queued, &pending);
            assert_eq!(queued.len(), each.len(), "drawn every {drawn_every}");
            for (id, t) in &each {
                assert_eq!(queued[id].pixels, t.pixels, "texture {id:?}, drawn every {drawn_every}");
            }
        }
    }

    #[test]
    fn a_texture_freed_in_a_pass_is_still_there_for_that_pass_s_frame() {
        // Made while nothing was drawn, then used and freed in the pass whose
        // frame is drawn: egui frees textures after the frame is painted.
        let mut pending = TexturesDelta::default();
        let made = TexturesDelta { set: vec![(TextureId::User(5), whole([2, 2], 3))], free: vec![] };
        let freed = TexturesDelta { set: vec![], free: vec![TextureId::User(5)] };
        queue_textures(&mut pending, made);
        queue_textures(&mut pending, freed);
        assert_eq!(pending.set.len(), 1, "still uploaded before that frame is painted");
        assert_eq!(pending.free, [TextureId::User(5)]);
        // A later pass can't use it any more: its image goes, its free stays.
        queue_textures(&mut pending, TexturesDelta::default());
        assert!(pending.set.is_empty());
        assert_eq!(pending.free, [TextureId::User(5)]);
    }

    #[test]
    fn made_up_refusals_follow_their_pattern_and_need_a_well_formed_value() {
        let t0 = Instant::now();
        let mut f = InjectedFailures::parse(Some("2/8"), None);
        // The first switch starts the clock and works; so does every one in
        // the first 6 s of each 8.
        assert!(!f.switch_fails(t0));
        assert!(!f.switch_fails(t0 + ms(5_999)));
        // In the last 2 s: every other switch fails.
        assert!(f.switch_fails(t0 + ms(6_000)));
        assert!(!f.switch_fails(t0 + ms(6_500)));
        assert!(f.switch_fails(t0 + ms(7_999)));
        assert!(!f.switch_fails(t0 + ms(8_000)));
        assert!(f.switch_fails(t0 + ms(14_500)));
        for bad in [None, Some(""), Some("2"), Some("8/2"), Some("0/8"), Some("2/2"), Some("a/8"), Some("2/8/9")] {
            let mut f = InjectedFailures::parse(bad, None);
            assert!(!f.active(), "{bad:?}");
            assert!((0..20).all(|s| !f.switch_fails(t0 + Duration::from_secs(s))), "{bad:?}");
        }
        // Spaces around the numbers are fine.
        let mut f = InjectedFailures::parse(Some(" 1 / 5 "), None);
        assert!(f.active());
        assert!(!f.switch_fails(t0) && f.switch_fails(t0 + ms(4_500)));
    }

    #[test]
    fn a_switch_that_works_in_a_failing_stretch_has_its_frame_refused() {
        let t0 = Instant::now();
        let mut f = InjectedFailures::parse(Some("2/8"), None);
        assert!(!f.switch_fails(t0));
        assert!(!f.swap_fails(), "outside a failing stretch frames are shown");
        assert!(f.switch_fails(t0 + ms(6_100)));
        assert!(!f.swap_fails(), "no frame after a refused switch");
        assert!(!f.switch_fails(t0 + ms(6_200)));
        assert!(f.swap_fails(), "the frame after a switch that worked");
        assert!(!f.swap_fails(), "once");
        assert!(!f.switch_fails(t0 + ms(8_100)));
        assert!(!f.swap_fails());
    }

    #[test]
    fn the_first_switches_can_be_refused_the_one_at_start_among_them() {
        let t0 = Instant::now();
        let mut f = InjectedFailures::parse(None, Some("3"));
        assert!(f.active());
        assert_eq!((0..5).map(|n| f.switch_fails(t0 + ms(n * 100))).collect::<Vec<_>>(), [true, true, true, false, false]);
        assert!(!f.swap_fails());
        for bad in [Some(""), Some("x"), Some("-1"), Some("0")] {
            assert!(!InjectedFailures::parse(None, bad).active(), "{bad:?}");
        }
        // Both at once: the first ones fail, then the pattern from the
        // first switch that works.
        let mut f = InjectedFailures::parse(Some("2/8"), Some("1"));
        assert!(f.switch_fails(t0));
        assert!(!f.switch_fails(t0 + ms(100)));
        assert!(f.switch_fails(t0 + ms(6_200)));
    }

    #[test]
    fn no_refusals_are_made_up_unless_asked_for() {
        // The variable is not set where the tests run; a release build never
        // reads it.
        if std::env::var_os("EFRAME_FAIL_GL_SWITCH").is_none() {
            let mut f = InjectedFailures::from_env();
            assert!(!f.active());
            assert!((0..20).all(|s| !f.switch_fails(Instant::now() + Duration::from_secs(s))));
        }
    }
}
