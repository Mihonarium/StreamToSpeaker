//! The app's look and the parts every window is built from.
//!
//! [`theme`] holds the colours, type and spacing, light and dark. The parts
//! ([`button`], …) draw from plain values (words, numbers, flags) and return
//! what the person did; none of them reads or changes the app's state.
//! [`preview`] draws any of it to a picture without a window; [`scenes`]
//! lists everything there is a picture of.

pub mod button;
pub mod card;
pub mod delay;
pub mod gallery;
pub mod icon;
pub mod inputs;
pub mod look;
pub mod menu;
pub mod notice;
pub mod preview;
pub mod row;
pub mod text;
pub mod theme;
pub mod volume;

/// Add a widget at `rect`, inside space the caller has already taken, without
/// moving the caller's cursor (which `Ui::put` does).
pub(crate) fn inside<R>(ui: &mut egui::Ui, rect: egui::Rect, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
    add(&mut child)
}

/// Keep the system's contrast colours in a disabled group of controls.
pub(crate) fn enabled_ui<R>(ui: &mut egui::Ui, enabled: bool, draw: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if !enabled && theme::Theme::of(ui.ctx()).mode.contrast().is_some() {
        ui.scope_builder(egui::UiBuilder::new().disabled(), draw).inner
    } else {
        ui.add_enabled_ui(enabled, draw).inner
    }
}

/// Every scene the preview can draw. Each surface adds its own here.
pub fn scenes() -> Vec<preview::Scene> {
    let mut all = Vec::new();
    all.extend(gallery::scenes());
    // The panel and the tray.
    all.extend(crate::surface::scenes::scenes());
    all.extend(crate::shell::scenes::scenes());
    all.extend(crate::settings::scenes());
    all
}
