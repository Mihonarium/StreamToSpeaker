//! About, update checks, and the welcome screen.

use std::sync::Arc;

use egui::Ui;

use crate::model::Snapshot;
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::ui::theme::size;

use super::parts::{page_button, page_link, gap, plain, sentence, switch_line};
use crate::settings::port::*;
use crate::settings::words::{self, w};
use crate::settings::SettingsPort;

pub struct AboutView {
    port: Arc<dyn SettingsPort>,
}

impl AboutView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        AboutView { port }
    }
}

impl ViewContent for AboutView {
    fn bar(&self, _snap: &Snapshot) -> ViewBar {
        ViewBar { title: w!(self.port.lang(), SetNavAbout), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, _snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 8.0;
        let v = self.port.about();
        crate::settings::widgets::strong(ui, &w!(lang, SetAppVersion, version = &v.version), size::TITLE);
        updates(ui, lang, &v.updates, self.port.as_ref());
        if let Some(daily) = v.updates.daily {
            // The switch sits level with its words, as on the Settings page.
            if let Some(on) = switch_line(ui, &w!(lang, SetDailyCheck), daily) {
                self.port.act(Act::DailyUpdateCheck(on));
            }
            crate::settings::widgets::note(ui, &w!(lang, SetDailyCheckLine));
        }
        gap(ui);
        if page_link(&w!(lang, SetLicences)).show(ui).clicked() { self.port.act(Act::LicenceAndSource); }
        if page_button(&w!(lang, SetShowWelcome)).show(ui).clicked() {
            ask(Ask::Command(crate::model::Command::FirstRunAction(crate::model::command::FirstRunAction::ShowAgain)));
        }
    }
}

pub(crate) struct UpdateWords {
    pub title: String,
    lines: Vec<UpdateLine>,
    pub buttons: Vec<(String, Act)>,
}

enum UpdateLine {
    Interruption(String),
    Stopped(String),
    Detail(String),
}

impl UpdateWords {
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(|line| match line {
            UpdateLine::Interruption(s) | UpdateLine::Stopped(s) | UpdateLine::Detail(s) => s.as_str(),
        })
    }

    pub fn panel_text(&self) -> String {
        let interruption = self.lines.iter().find_map(|line| match line {
            UpdateLine::Interruption(s) => Some(s.as_str()),
            _ => None,
        });
        let stopped = self.lines.iter().find_map(|line| match line {
            UpdateLine::Stopped(s) => Some(s.as_str()),
            _ => None,
        });
        std::iter::once(self.title.as_str()).chain(interruption).chain(stopped).collect::<Vec<_>>().join(" ")
    }
}

pub(crate) fn update_words(lang: crate::model::text::Lang, u: &Updates) -> UpdateWords {
    use crate::model::text::Key::*;
    use UpdateLine::{Detail, Interruption, Stopped};
    use UpdateState as State;
    use UpdateStopped as Stop;
    let sound = || Interruption(match &u.speaker {
        Some(s) => w!(lang, SetClosesForSetup, speaker = s),
        None => w!(lang, SetClosesForSetupPc),
    });
    let offered = match &u.state {
        State::Available { version, .. } => Some(version.clone()),
        _ => None,
    };
    let now = (SetUpdateNow, Act::UpdateNow(offered));
    let page = (SetOpenDownloadPage, Act::WhatsNew);
    let skip = |version: &str| (SetSkipVersion, Act::SkipVersion(version.to_owned()));
    let check = (SetCheckNow, Act::CheckNow);
    let install = (SetInstall, Act::Install);
    let discard = (DiscardUpdate, Act::CancelInstall);
    let cancel = (SetCancel, Act::CancelInstall);
    let mut lines = Vec::new();
    let (title, mut buttons) = match &u.state {
        State::DevBuild => (w!(lang, SetDevBuild), vec![]),
        State::NeverChecked => (w!(lang, SetNotChecked), vec![check.clone()]),
        State::Skipped { version } => (w!(lang, SetSkippedVersion, version = version), vec![check.clone()]),
        State::Checking => (w!(lang, SetChecking), vec![]),
        State::UpToDate { at } => {
            lines.push(Detail(w!(lang, SetCheckedAt, when = &words::seen(lang, *at))));
            (w!(lang, SetUpToDate), vec![check.clone()])
        }
        State::Failed { why } => {
            lines.push(Stopped(why.clone()));
            (w!(lang, SetUpdateFailed), vec![check.clone()])
        }
        State::Available { version, at } => {
            let buttons = if u.installs_here {
                lines.extend([sound(), Detail(w!(lang, SetUpdateHow))]);
                vec![now.clone(), (SetWhatsNew, Act::WhatsNew), skip(version)]
            } else {
                if let Some(at) = at {
                    lines.push(Detail(w!(lang, SetCheckedAt, when = &words::seen(lang, *at))));
                }
                vec![page.clone(), skip(version)]
            };
            (w!(lang, SetUpdateAvailable, version = version), buttons)
        }
        State::Downloading { version, received, size } => {
            let title = match (version, size) {
                (Some(v), Some(n)) => {
                    let mb = |n: u64| format!("{:.1}", n as f64 / 1_000_000.0);
                    w!(lang, SetDownloadBytes, version = v, got = &mb(*received), size = &mb(*n))
                }
                _ => w!(lang, SetDownloading),
            };
            (title, vec![cancel.clone()])
        }
        State::CheckingSignature { version } => (w!(lang, SetCheckingSignature, version = version), vec![cancel.clone()]),
        State::ReadyToInstall { version } => {
            lines.extend([sound(), Detail(w!(lang, SetInstallHow))]);
            (w!(lang, NoticeUpdate, version = version), vec![install.clone(), discard.clone()])
        }
        State::Starting { version } => (w!(lang, SetStartingSetup, version = version), vec![cancel.clone()]),
        State::SetupOpen { version } => {
            lines.extend([Detail(w!(lang, SetSetupHow)), sound()]);
            (w!(lang, SetSetupOpen, version = version), vec![])
        }
        State::NotSigned { version } => {
            lines.push(Detail(w!(lang, SetNotSignedLine)));
            (w!(lang, SetNotSigned, version = version), vec![check.clone(), skip(version)])
        }
    };
    if let Some(stop) = &u.stopped {
        let retry = || vec![now.clone(), page.clone()];
        let (line, choices) = match stop {
            Stop::CantReach { why } => (w!(lang, SetUpdateCantReach, why = why), retry()),
            Stop::RateLimited => (w!(lang, SetUpdateRateLimited), retry()),
            Stop::CantRead => (w!(lang, SetUpdateCantRead), retry()),
            Stop::CantDownload { version } => (w!(lang, SetUpdateCantDownload, version = version), retry()),
            Stop::OtherHost { address } => (w!(lang, SetUpdateOtherHost, address = address), vec![page]),
            Stop::BrokeOff => (w!(lang, SetUpdateBrokeOff), vec![now]),
            Stop::DiskFull { drive, mb } => (w!(lang, SetUpdateDiskFull, drive = drive, mb = *mb), vec![now]),
            Stop::CantSave { why } => (w!(lang, SetUpdateCantSave, why = why), retry()),
            Stop::NoThread => (w!(lang, SetUpdateNoThread), buttons),
            Stop::Withdrawn { version } => (w!(lang, SetUpdateWithdrawn, version = version), buttons),
            Stop::NoSetup { version } => (w!(lang, SetUpdateNoSetup, version = version), vec![page]),
            Stop::Replaced { version } => (w!(lang, SetUpdateReplaced, version = version), vec![now]),
            Stop::Damaged => (w!(lang, SetUpdateDamaged), vec![now]),
            Stop::OtherPublisher { version } => (w!(lang, SetOtherPublisher, version = version), vec![page, skip(version)]),
            Stop::CouldntCheck { why } => (w!(lang, SetUpdateCouldntCheck, why = why), retry()),
            Stop::WrongVersion { version } => (w!(lang, SetUpdateWrongVersion, version = version), vec![check]),
            Stop::SetupDidntStart { why } => (w!(lang, SetSetupDidntStart, why = why), vec![install, discard]),
            Stop::SetupCancelled => (w!(lang, SetSetupCancelled), vec![install, discard]),
            Stop::SetupStoppedEarly { code } => (w!(lang, SetSetupStoppedEarly, code = &code.to_string()), vec![install, discard]),
            Stop::SetupFailed { code: Some(code) } => (w!(lang, SetSetupFailed, code = &code.to_string()), vec![install, discard, page]),
            Stop::SetupFailed { code: None } => (w!(lang, SetSetupUnknown), vec![install, discard]),
        };
        lines = vec![Stopped(line)];
        if choices.iter().any(|(_, act)| matches!(act, Act::UpdateNow(_) | Act::Install)) {
            lines.push(sound());
            if choices.iter().any(|(_, act)| matches!(act, Act::UpdateNow(_))) {
                lines.push(Detail(w!(lang, SetUpdateHow)));
            }
        }
        buttons = choices;
    }
    UpdateWords { title, lines, buttons: buttons.into_iter().map(|(k, act)| (words::tr(lang, k, &[]), act)).collect() }
}

pub(super) fn repaint_update(ui: &Ui, state: &UpdateState) {
    if matches!(
        state,
        UpdateState::Checking
            | UpdateState::Downloading { .. }
            | UpdateState::CheckingSignature { .. }
            | UpdateState::Starting { .. }
            | UpdateState::SetupOpen { .. }
    ) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    }
}

fn updates(ui: &mut Ui, lang: crate::model::text::Lang, u: &Updates, port: &dyn SettingsPort) {
    let words = update_words(lang, u);
    repaint_update(ui, &u.state);
    plain(ui, &words.title);
    for line in words.lines() {
        sentence(ui, line);
    }
    if words.buttons.is_empty() {
        return;
    }
    super::parts::buttons(ui, |ui| {
        for (label, act) in words.buttons {
            let mut button = page_button(&label);
            if act == Act::CheckNow {
                button = button.accessible_name(w!(lang, SetCheckUpdatesNow));
            }
            if button.show(ui).clicked() {
                port.act(act);
            }
        }
    });
}
