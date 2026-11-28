//! The lines about a device that asked for a speaker's sound: one that
//! privacy refused, with what allowing it does and the button that does
//! it, and one allowed since, with the way to take that back. *Can't hear
//! it?* and the speaker's page say them in the same words.

use egui::Ui;

use crate::model::text::Lang;
use crate::settings::port::Seen;
use crate::settings::widgets::{check_line, fitting, Found};
use crate::settings::words::{self, w};
use crate::ui::button::Button;
use crate::ui::theme::{size, space, Theme};

/// How a page makes its buttons.
pub(super) type MakeButton = for<'a> fn(&'a str) -> Button<'a>;

/// A device as the lines name it: its name where the search knows one,
/// and its address.
#[derive(Clone, Copy)]
pub(super) struct Device<'a> {
    pub name: Option<&'a str>,
    pub address: &'a str,
}

impl Device<'_> {
    /// As a button names it: by its name, or else its address.
    fn short(&self) -> &str {
        self.name.unwrap_or(self.address)
    }
}

/// When a device asked, as the end of a sentence: *at 20:40*, *yesterday
/// at 22:10*, *on 3 October*. A refusal of an earlier day says its day, so
/// it isn't read as one of today's.
pub(super) fn when(lang: Lang, at: Seen) -> String {
    match at {
        Seen::Today(t) => w!(lang, SetAskedAt, time = &words::time(lang, t)),
        Seen::Yesterday(t) => w!(lang, SetAskedYesterday, time = &words::time(lang, t)),
        Seen::On(d) => w!(lang, SetAskedOn, date = &words::date(lang, d)),
    }
}

/// A device privacy refused beside `speaker`: who asked and when, that the
/// app refused it because only the picked speaker gets the sound, and what
/// allowing it does; then the button, which names the device. Whether it
/// was clicked.
pub(super) fn refused(ui: &mut Ui, lang: Lang, device: Device, at: Seen, speaker: &str, button: MakeButton) -> bool {
    let when = when(lang, at);
    let title = match device.name {
        Some(name) => w!(lang, SetCheckRefused, device = name, address = device.address, when = &when),
        None => w!(lang, SetCheckRefusedUnnamed, address = device.address, when = &when),
    };
    let mut clicked = false;
    check_line(ui, Found::Info, &title, Some(&w!(lang, SetCheckRefusedLine, speaker = speaker)), |ui| {
        let label = w!(lang, SetAllowNamed, who = device.short());
        let short = w!(lang, SetAllow);
        clicked = button(fitting(ui, &label, &short)).accessible_name(&label).show(ui).clicked();
    });
    clicked
}

/// What was clicked on an allowed device's line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AllowedClick {
    Nothing,
    /// The button the page put first.
    First,
    StopAllowing,
}

/// A device allowed for `speaker`: what it may do now, `detail` under that,
/// then a button labelled `first` where the page offers one, and the one
/// that takes the allowance back, which names the device where both fit on
/// one line.
pub(super) fn allowed(ui: &mut Ui, lang: Lang, device: Device, speaker: &str, detail: Option<&str>, button: MakeButton, first: Option<&str>) -> AllowedClick {
    let title = match device.name {
        Some(name) => w!(lang, SetAllowedNamed, device = name, address = device.address, speaker = speaker),
        None => w!(lang, SetAllowedUnnamed, address = device.address, speaker = speaker),
    };
    let mut clicked = AllowedClick::Nothing;
    check_line(ui, Found::Good, &title, detail, |ui| {
        let label = w!(lang, SetStopAllowingNamed, who = device.short());
        let short = w!(lang, SetStopAllowing);
        // The two buttons are alternatives: they share a line, the second
        // one without the device's name when the line can't hold it.
        let room = ui.available_width() - first.map_or(0.0, |f| width(ui, f) + BUTTON_GAP);
        let shown = if width(ui, &label) <= room { &label } else { &short };
        super::parts::buttons(ui, |ui| {
            if first.is_some_and(|f| button(f).max_width(ui.max_rect().width()).show(ui).clicked()) {
                clicked = AllowedClick::First;
            }
            if button(shown).accessible_name(&label).show(ui).clicked() {
                clicked = AllowedClick::StopAllowing;
            }
        });
    });
    clicked
}

/// The space between two buttons on a line (see `parts::buttons`).
const BUTTON_GAP: f32 = 8.0;

/// The width a button labelled `label` takes, as `widgets::fitting`
/// measures it.
fn width(ui: &Ui, label: &str) -> f32 {
    let t = Theme::of(ui.ctx());
    ui.painter().layout_no_wrap(label.to_owned(), t.font(size::CONTROL), egui::Color32::PLACEHOLDER).size().x + 2.0 * space::M + 24.0
}
