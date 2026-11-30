//! Windows' text size and the separate zoom chosen for the app.
use egui::{Context, Id};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) struct Zoom {
    pub personal: f32,
    text_percent: u32,
}

impl Zoom {
    pub fn install(ctx: &Context, personal: f32, text_percent: u32) {
        let zoom = Self {
            personal,
            text_percent,
        };
        zoom.apply(ctx);
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        ctx.on_end_pass(
            "window zoom shortcuts",
            Arc::new(|ctx| {
                use egui::gui_zoom::kb_shortcuts::*;
                let mut zoom = Self::get(ctx);
                let next = ctx.input_mut(|i| {
                    if i.consume_shortcut(&ZOOM_RESET) {
                        Some(1.0)
                    } else if i.consume_shortcut(&ZOOM_IN) || i.consume_shortcut(&ZOOM_IN_SECONDARY)
                    {
                        Some(zoom.personal + 0.1)
                    } else if i.consume_shortcut(&ZOOM_OUT) {
                        Some(zoom.personal - 0.1)
                    } else {
                        None
                    }
                });
                if let Some(next) = next {
                    zoom.personal = (next.clamp(0.2, 5.0) * 10.0).round() / 10.0;
                    zoom.apply(ctx);
                }
            }),
        );
    }

    pub fn get(ctx: &Context) -> Self {
        ctx.data(|d| d.get_temp(Id::new("window-zoom")).unwrap())
    }

    pub fn set_text_size(mut self, ctx: &Context, percent: u32) {
        if self.text_percent != percent {
            self.text_percent = percent;
            self.apply(ctx);
        }
    }

    fn apply(self, ctx: &Context) {
        ctx.data_mut(|d| d.insert_temp(Id::new("window-zoom"), self));
        ctx.set_zoom_factor(self.personal * (self.text_percent.clamp(100, 225) as f32 / 100.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, RawInput};

    #[test]
    fn keyboard_zoom_and_reset_are_relative_to_windows_text_size() {
        let ctx = Context::default();
        Zoom::install(&ctx, 1.2, 150);
        let frame = |key| {
            let mut input = RawInput::default();
            if let Some(key) = key {
                input.events.push(Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                });
            }
            let _ = ctx.run(input, |_| {});
        };
        frame(None);
        assert!((ctx.zoom_factor() - 1.8).abs() < 0.001);
        Zoom::get(&ctx).set_text_size(&ctx, 225);
        frame(Some(Key::Plus));
        frame(None);
        assert_eq!(Zoom::get(&ctx).personal, 1.3);
        assert!((ctx.zoom_factor() - 2.925).abs() < 0.001);
        frame(Some(Key::Num0));
        frame(None);
        assert_eq!(ctx.zoom_factor(), 2.25);
        assert_eq!(Zoom::get(&ctx).personal, 1.0);
        Zoom::get(&ctx).set_text_size(&ctx, 100);
        frame(None);
        assert_eq!(ctx.zoom_factor(), 1.0);
    }
}
