//! The state a control is drawn in: resting, pointed at, pressed, focused
//! from the keyboard, or disabled.
//!
//! Every part asks [`look`] (or [`look_as`]) instead of reading the response
//! itself, so the preview can show a control in a state the pointer can't
//! put several controls in at once (one pointed at, the one beside it
//! pressed).

use std::collections::HashMap;

use egui::{Id, Rect, Response, Ui};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
    pub enabled: bool,
}

/// A state the preview puts a control in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Force {
    Hover,
    Press,
    Focus,
}

/// The states the preview forces: by widget id, or by the start of a
/// control's accessible name within an area.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Forced {
    pub by_id: HashMap<Id, Vec<Force>>,
    pub by_name: Vec<(Rect, String, Force)>,
}

pub(crate) fn forced_id() -> Id {
    Id::new("stream_to_speaker::ui::look::forced")
}

/// How the control behind `response` looks now.
pub fn look(ui: &Ui, response: &Response) -> Look {
    look_as(ui, response, "")
}

/// As [`look`], for a control whose accessible name is `name`.
pub fn look_as(ui: &Ui, response: &Response, name: &str) -> Look {
    resolve(ui, response, name, false)
}

/// For nested actions whose name starts with the row name ("Office’s settings").
pub(crate) fn look_as_exact(ui: &Ui, response: &Response, name: &str) -> Look {
    resolve(ui, response, name, true)
}

fn resolve(ui: &Ui, response: &Response, name: &str, exact: bool) -> Look {
    let enabled = response.enabled();
    let mut l = Look {
        hovered: enabled && response.hovered(),
        pressed: enabled && response.is_pointer_button_down_on(),
        focused: response.has_focus() && focus_visible(ui.ctx()),
        enabled,
    };
    let forces: Vec<Force> = ui.ctx().data(|d| {
        let Some(f) = d.get_temp::<Forced>(forced_id()) else { return Vec::new() };
        let mut out = f.by_id.get(&response.id).cloned().unwrap_or_default();
        if !name.is_empty() {
            for (area, prefix, force) in &f.by_name {
                let matches = if exact { name == prefix } else { name.starts_with(prefix.as_str()) };
                if matches && area.contains_rect(response.rect) {
                    out.push(*force);
                }
            }
        }
        out
    });
    for f in forces {
        match f {
            Force::Hover => l.hovered = enabled,
            Force::Press => {
                l.hovered = enabled;
                l.pressed = enabled;
            }
            Force::Focus => l.focused = true,
        }
    }
    l
}

fn focus_visible_id(ctx: &egui::Context) -> Id {
    Id::new(("stream_to_speaker::ui::look::focus_visible", ctx.viewport_id()))
}

/// Whether the keyboard focus ring shows. As in Windows, it shows once the
/// keyboard is used and hides again after a click; until a window says
/// otherwise it shows.
pub fn focus_visible(ctx: &egui::Context) -> bool {
    let id = focus_visible_id(ctx);
    ctx.data(|d| d.get_temp::<bool>(id)).unwrap_or(true)
}

pub fn set_focus_visible(ctx: &egui::Context, visible: bool) {
    let id = focus_visible_id(ctx);
    ctx.data_mut(|d| d.insert_temp(id, visible));
}

/// Show the focus ring after a key press and hide it after a click; call
/// once per frame in a window that does this.
pub fn follow_input(ctx: &egui::Context) {
    let (key, click) = ctx.input(|i| {
        let key = i.events.iter().any(|e| matches!(e, egui::Event::Key { pressed: true, .. }));
        (key, i.pointer.any_pressed())
    });
    if key {
        set_focus_visible(ctx, true);
    } else if click {
        set_focus_visible(ctx, false);
    }
}
