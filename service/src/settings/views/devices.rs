//! The lines about a device that asked for a speaker's sound: one that
//! privacy refused, with what allowing it does and the button that does
//! it, and one allowed since, with the way to take that back. *Can't hear
//! it?* and the speaker's page say them in the same words.

use egui::Ui;

use crate::model::text::Lang;
use crate::settings::port::{ListeningScope, Seen};
use crate::settings::widgets::{check_line, fitting, Found};
use crate::settings::words::{self, w};
use crate::ui::button::Button;
use crate::ui::theme::{size, space, Theme};

/// How a page makes its buttons.
pub(super) type MakeButton = for<'a> fn(&'a str) -> Button<'a>;

/// A device as the lines name it: its name where the search knows one,
/// and its address.
pub(super) struct Device<'a> {
    pub name: Option<&'a str>,
    pub address: &'a str,
    pub scope: ListeningScope,
    pub ambiguous: bool,
    pub part_of: bool,
    mode: crate::user_config::ListeningMode,
    other_permission: Option<String>,
    speaker_address: bool,
    blocked: bool,
}

impl Device<'_> {
    /// As a button names it: by its name, or else its address.
    fn short(&self) -> &str {
        if self.ambiguous { self.address } else { self.name.unwrap_or(self.address) }
    }
}

pub(super) fn device<'a>(name: Option<&'a str>, address: &'a str, speaker: &str, allowed: bool, p: &crate::settings::port::PrivacyView, snap: &crate::model::Snapshot) -> Device<'a> {
    let ambiguous = name.is_some_and(|name| snap.scene.speakers.iter().any(|s| s.name == name)
        || p.refused.iter().flatten().any(|r| r.address != address && r.name.as_deref() == Some(name))
        || p.permissions.iter().any(|r| r.device.address != address && r.device.name.as_deref() == Some(name)));
    let scope = match p.permissions.iter().find(|r| allowed && r.speaker == speaker && r.device.address == address && !r.unsaved) {
        Some(r) => r.scope,
        None if p.refused.iter().flatten().any(|r| r.address == address && r.temporary
            && r.group_of.as_ref().map_or("", |(s,_)| s) == speaker) => ListeningScope::UntilClose,
        None => ListeningScope::Remembered,
    };
    let part_of = p.refused.iter().flatten().any(|r| r.part_of && r.address == address
        && r.group_of.as_ref().is_some_and(|(id, _)| id == speaker));
    let other_permission = p.permissions.iter().find(|r| r.speaker != speaker && r.device.address == address
        && !r.unsaved && r.scope != ListeningScope::AwaitingIdentity).map(|r| r.speaker_name.clone());
    let speaker_address = address.parse().is_ok_and(|ip| p.speaker_addresses.contains(&ip));
    let blocked = p.blocked.iter().any(|d| d.address == address);
    Device { name, address, scope, ambiguous, part_of, mode: p.mode, other_permission, speaker_address, blocked }
}

pub(super) fn listening_choices(ui: &mut Ui, port: &dyn crate::settings::SettingsPort, p: &crate::settings::port::PrivacyView) {
    use crate::user_config::ListeningMode::*;
    let lang = port.lang();
    super::parts::sentence(ui, &w!(lang, ListeningChoice));
    let choices = [(TellMe, w!(lang, ListeningTellMe)), (AlwaysAllow, w!(lang, ListeningAlwaysAllow)), (AlwaysBlock, w!(lang, ListeningAlwaysBlock))];
    let selected = choices.iter().position(|(mode, _)| *mode == p.mode).unwrap();
    let group = crate::ui::inputs::RadioGroup::new(ui, "listening-mode", selected, choices.len(), true);
    for (index, (mode, title)) in choices.into_iter().enumerate() {
        if crate::ui::inputs::Choice::new(mode == p.mode, &title).clicked(ui, Some((&group, index))) {
            port.act(crate::settings::port::Act::ListeningMode(mode));
        }
    }
    crate::settings::widgets::note(ui, &w!(lang, ListeningExplanation));
    if p.only_playing_unsaved { save_again(ui, port, &w!(lang, ListeningOnlyUnsaved)); }
}

/// A change that couldn't be saved: `why` and what follows from that, with
/// *Save again* beside it, as a permission taken back that couldn't be
/// saved is said.
pub(super) fn save_again(ui: &mut Ui, port: &dyn crate::settings::SettingsPort, why: &str) {
    let lang = port.lang();
    if super::parts::control_line(ui, why, None, |ui| super::parts::page_button(&w!(lang, ListeningRetry)).show(ui).clicked()) {
        port.act(crate::settings::port::Act::SaveAgain);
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

/// Whether the line [`refused`] draws for `device`, refused beside the
/// speaker with id `speaker` (none: beside no speaker), says allowing it
/// lasts until this app closes: what its button then allows.
pub(super) fn until_close(device: &Device, speaker: &str) -> bool {
    speaker.is_empty() || device.scope == ListeningScope::UntilClose
}

/// A device privacy refused beside `speaker`: who asked and when, that the
/// app refused it because only the picked speaker gets the sound, and what
/// allowing it does; then the button, which names the device. Whether it
/// was clicked.
pub(super) fn refused(ui: &mut Ui, lang: Lang, device: &Device, at: Seen, speaker: &str, button: MakeButton) -> bool {
    let when = when(lang, at);
    let title = match device.name {
        Some(name) if !(device.part_of && name.eq_ignore_ascii_case(speaker)) => w!(lang, SetCheckRefused, device = name, address = device.address, when = &when),
        _ => w!(lang, SetCheckRefusedUnnamed, address = device.address, when = &when),
    };
    let mut clicked = false;
    let scope = if speaker.is_empty() { w!(lang, ListeningRunScope) } else {
        let known = if device.part_of { w!(lang, ListeningReported, speaker = speaker) }
            else { w!(lang, SetCheckRefusedLine, speaker = speaker) };
        let grant = if device.scope == ListeningScope::UntilClose { w!(lang, ListeningTempScope, speaker = speaker) }
            else { w!(lang, ListeningScope, speaker = speaker) };
        format!("{known} {grant}")
    };
    ui.push_id(("refused", speaker, device.address), |ui| check_line(ui, Found::Info, &title, Some(&scope), |ui| {
        let label = w!(lang, SetAllowNamed, who = device.short());
        let short = w!(lang, SetAllow);
        clicked = button(if device.ambiguous { &label } else { fitting(ui, &label, &short) }).accessible_name(&label).show(ui).clicked();
    }));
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
    let who = match device.name {
        Some(name) => w!(lang, ListeningNamed, name = name, address = device.address),
        None => w!(lang, ListeningAtAddress, address = device.address),
    };
    let title = if speaker.is_empty() { w!(lang, ListeningRunAllowed, device = &who) } else if device.scope == ListeningScope::UntilClose {
        w!(lang, ListeningTempAllowed, device = &who, speaker = speaker)
    } else if device.scope == ListeningScope::AwaitingIdentity {
        w!(lang, ListeningUnconfirmed, device = &who, speaker = speaker)
    } else { title };
    use crate::user_config::ListeningMode::*;
    let remaining = match device.mode {
        _ if device.blocked => None,
        AlwaysAllow => Some(w!(lang, SetListeningStillAllowed, mode = &w!(lang, ListeningAlwaysAllow))),
        TellMe => Some(w!(lang, SetListeningStillAllowed, mode = &w!(lang, ListeningTellMe))),
        AlwaysBlock if device.speaker_address => Some(w!(lang, SetListeningStillGrouped)),
        AlwaysBlock => device.other_permission.as_ref().map(|other| if other.is_empty() {
            w!(lang, ListeningRunAllowed, device = &who)
        } else {
            w!(lang, SetListeningStillBeside, speaker = other)
        }),
    };
    let detail = match (detail, remaining) {
        (Some(line), Some(remaining)) => Some(format!("{line} {remaining}")),
        (line, remaining) => remaining.or_else(|| line.map(str::to_owned)),
    };
    let mut clicked = AllowedClick::Nothing;
    ui.push_id(("allowed", speaker, device.address), |ui| check_line(ui, Found::Good, &title, detail.as_deref(), |ui| {
        let label = w!(lang, SetStopAllowingNamed, who = device.short());
        let short = w!(lang, SetStopAllowing);
        // The two buttons are alternatives: they share a line, the second
        // one without the device's name when the line can't hold it.
        let room = ui.available_width() - first.map_or(0.0, |f| width(ui, f) + BUTTON_GAP);
        let shown = if device.ambiguous || width(ui, &label) <= room { &label } else { &short };
        super::parts::buttons(ui, |ui| {
            if first.is_some_and(|f| button(f).max_width(ui.max_rect().width()).show(ui).clicked()) {
                clicked = AllowedClick::First;
            }
            if button(shown).accessible_name(&label).show(ui).clicked() {
                clicked = AllowedClick::StopAllowing;
            }
        });
    }));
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
