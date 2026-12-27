//! The dialogs that keep a window of their own, on a settings port (the
//! running app's, or the scripted one), and what each request to open
//! something outside the panel's views does.

use std::sync::Arc;

use egui::Vec2;

use super::{Ask, Contents, WindowContent};
use crate::model::command::Open;
use crate::model::Snapshot;
use crate::model::state::{Secret, SpeakerId};
use crate::settings::port::Wanted;
use crate::settings::{Act, Dialog, PasswordDialog, SettingsPort};

/// A page of Windows' own settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsPage {
    Sound,
    VolumeMixer,
    Network,
    Security,
}

impl WindowsPage {
    /// The address that opens it.
    pub fn uri(self) -> &'static str {
        match self {
            WindowsPage::Sound => "ms-settings:sound",
            WindowsPage::VolumeMixer => "ms-settings:apps-volume",
            WindowsPage::Network => "ms-settings:network-status",
            WindowsPage::Security => "ms-settings:windowsdefender",
        }
    }
}

/// Whether `id` is the speaker that waits for its password now.
fn wants_password(snap: &Snapshot, id: &SpeakerId) -> bool {
    snap.scene.situation.secret_for(id) == Some(Secret::Password)
}

/// What a request to pair opens when it comes from outside the app's
/// windows (a notification): the speaker's view, where *Enter code…*
/// starts it, because only a pick in the app's window may connect. A
/// password is asked for in its dialog wherever the request comes from.
pub fn pair_from_outside(open: &Open, snap: &Snapshot, from_window: bool) -> Option<Open> {
    match open {
        Open::Pair(id) if !from_window && !wants_password(snap, id) => Some(Open::SpeakerSettings(id.clone())),
        _ => None,
    }
}

/// Resolve a view and perform the action that opens it. Both the panel and
/// ordinary window use this route.
#[cfg(any(windows, test))]
pub(super) fn open_view(views: &dyn super::Views, contents: &dyn Contents, open: &Open, snap: &Snapshot,
    from_window: bool) -> Option<Box<dyn super::ViewContent>> {
    let view = views.view(open, snap)?;
    if matches!(open, Open::Update(_) | Open::InstallUpdate) { contents.open(open, snap, from_window); }
    Some(view)
}

/// The dialogs on `port`, and what opens outside the app.
pub struct SettingsContents {
    pub port: Arc<dyn SettingsPort>,
    /// Opens a page of Windows' settings.
    pub open_windows_page: fn(WindowsPage),
}

impl SettingsContents {
    fn dialog(&self, dialog: Dialog) -> Option<Box<dyn WindowContent>> {
        Some(Box::new(DialogWindow { dialog, port: self.port.clone() }))
    }
}

fn name_of(snap: &Snapshot, id: &SpeakerId) -> String {
    snap.scene.speaker_name(id)
}

fn password_id<'a>(snap: &'a Snapshot, id: &'a SpeakerId) -> &'a SpeakerId {
    snap.scene.speaker(id).and_then(|s| s.airplay_id.as_ref()).unwrap_or(id)
}

fn password_to_connect(snap: &Snapshot, id: &SpeakerId) -> PasswordDialog {
    let target = password_id(snap, id);
    let mut dialog = PasswordDialog::to_connect(target.as_str(), &name_of(snap, id));
    dialog.wrong = snap.scene.situation.secret_failure(id) == Some(crate::model::situation::PickWhy::WrongSecret(Secret::Password));
    dialog
}

/// The checked place also cancels a local password prompt, which precedes
/// any engine attempt. Keep both sets of rows in agreement for this frame.
#[cfg(any(windows, test))]
pub(super) fn with_connection_prompt(snap: &mut Arc<Snapshot>) {
    use crate::model::Command;
    let snap = Arc::make_mut(snap);
    let list = &mut snap.panel.list;
    if list.this_pc.marked {
        list.this_pc.command = Some(Command::CancelSwitch);
    }
    for row in list.rows.iter_mut().filter(|r| r.marked) {
        row.command = Some(Command::CancelSwitch);
    }
    snap.tray = crate::model::by_clock::tray_for_pick(&snap.scene, true);
}

/// Navigation to the app itself and credential prompts run on the shell;
/// neither needs a reply from the engine.
#[cfg(any(windows, test))]
pub(super) enum ShellAction {
    Window,
    Quit,
    Password(Box<dyn WindowContent>),
    Dispatch(crate::model::Command),
}

#[cfg(any(windows, test))]
pub(super) fn shell_action(contents: &dyn Contents, from: crate::model::Surface, command: crate::model::Command, snap: &Snapshot) -> ShellAction {
    use crate::model::{Command, Place, Surface};
    let (speaker, way) = match &command {
        Command::Open(Open::Panel) => return ShellAction::Window,
        Command::Quit => return ShellAction::Quit,
        Command::Switch { place: Place::Speaker(id), way } => (id, *way),
        Command::PlayTakingOver(id) | Command::TryAgain(id) => (id, None),
        _ => return ShellAction::Dispatch(command),
    };
    // An instance that announces another speaker's identity still needs an
    // explicit pick in the window. The engine owns that refusal.
    if matches!(from, Surface::Panel | Surface::Settings) ||
        (from == Surface::Tray && !crate::airplay::discovery::is_instance_id(password_id(snap, speaker).as_str())) {
        if let Some(dialog) = contents.before_play(speaker, way, snap) {
            // At the welcome's first step a retry from the app's windows is
            // the test chime again (the engine makes it one): the password
            // the speaker asks for goes on to the chime, not to the sound.
            let chime = matches!(command, Command::TryAgain(_))
                && matches!(from, Surface::Panel | Surface::Settings)
                && snap.scene.situation.first_run == Some(crate::model::situation::FirstRunStep::One);
            let welcome = chime.then(|| contents.open(&Open::WelcomePassword(speaker.clone()), snap, true)).flatten();
            return ShellAction::Password(welcome.unwrap_or(dialog));
        }
    }
    ShellAction::Dispatch(command)
}

impl Contents for SettingsContents {
    fn open(&self, open: &Open, snap: &Snapshot, from_window: bool) -> Option<Box<dyn WindowContent>> {
        match open {
            // A speaker that asks for its password: the dialog that
            // connects with it once the person types it. Otherwise a
            // pairing with a code, from the window: it starts at once (its
            // dialog then opens by itself). From elsewhere the shell opens
            // the speaker's view instead (see [`pair_from_outside`]).
            Open::Pair(id) if wants_password(snap, id) => {
                self.dialog(Dialog::Password(password_to_connect(snap, id)))
            }
            Open::WelcomePassword(id) if from_window => {
                let mut dialog = password_to_connect(snap, id);
                dialog.after = crate::settings::port::AfterPassword::Chime(id.clone());
                self.dialog(Dialog::Password(dialog))
            }
            Open::Pair(id) if from_window => {
                self.port.act(Act::PairAgain(id.as_str().to_string()));
                None
            }
            Open::Donate => {
                self.port.act(Act::Donate);
                None
            }
            // The notice line's links do what About's buttons do.
            Open::WhatsNew => {
                self.port.act(Act::ReleaseNotes);
                None
            }
            Open::DownloadPage => {
                self.port.act(Act::WhatsNew);
                None
            }
            Open::Update(version) => {
                self.port.act(Act::UpdateNow(Some(version.clone())));
                None
            }
            Open::InstallUpdate => { self.port.act(Act::Install); None }
            Open::CancelUpdate => { self.port.act(Act::CancelInstall); None }
            Open::CheckForUpdates => { self.port.act(Act::CheckNow); None }
            Open::SettingsFolder | Open::ShowSettingsCopy => {
                self.port.act(if *open == Open::SettingsFolder { Act::OpenSettingsFolder } else { Act::ShowSettingsCopy });
                None
            }
            Open::ReportProblem => self.dialog(Dialog::Report(crate::settings::ReportDialog::for_speaker(snap.scene.situation.place_speaker()))),
            Open::SoundSettings => {
                (self.open_windows_page)(WindowsPage::Sound);
                None
            }
            Open::VolumeMixer => {
                (self.open_windows_page)(WindowsPage::VolumeMixer);
                None
            }
            Open::NetworkSettings => {
                (self.open_windows_page)(WindowsPage::Network);
                None
            }
            Open::WindowsSecurity => {
                (self.open_windows_page)(WindowsPage::Security);
                None
            }
            _ => None,
        }
    }

    fn before_play(&self, speaker: &SpeakerId, way: Option<crate::model::situation::WayChoice>, snap: &Snapshot) -> Option<Box<dyn WindowContent>> {
        // A click plays by the row's way: its AirPlay identity only when that way is AirPlay.
        let row = snap.scene.speaker(speaker)?;
        let native_twin = way.unwrap_or(row.way) == crate::model::situation::WayChoice::Native &&
            row.airplay_id.as_ref().is_some_and(|airplay| airplay != speaker);
        if native_twin || !row.needs_airplay_password {
            return None;
        }
        let dialog = Dialog::Password(password_to_connect(snap, speaker));
        Some(Box::new(DialogWindow { dialog, port: self.port.clone() }))
    }

    fn wanted(&self) -> Option<(String, Box<dyn WindowContent>)> {
        let key = match self.port.wanted_dialog()? {
            Wanted::PairingCode(a) => format!("code {}", a.id),
            Wanted::Password(a) => format!("password {}", a.id),
            Wanted::SendspinCode(a) => format!("sendspin {}", a.id),
            Wanted::MaCode(m) => format!("music assistant {}", m.code),
        };
        let dialog = Dialog::wanted(self.port.as_ref())?;
        Some((key, Box::new(DialogWindow { dialog, port: self.port.clone() })))
    }
}

/// A dialog of Settings, in a window of its own.
pub struct DialogWindow {
    dialog: Dialog,
    port: Arc<dyn SettingsPort>,
}

impl DialogWindow {
    /// `dialog` on `port`, for [`super::Ask::Dialog`].
    pub fn new(dialog: Dialog, port: Arc<dyn SettingsPort>) -> Self {
        DialogWindow { dialog, port }
    }
}

impl WindowContent for DialogWindow {
    fn title(&self, _snap: &Snapshot) -> String {
        Dialog::window_title(self.port.lang())
    }

    fn sizes(&self) -> (Vec2, Vec2) {
        let s = Vec2::from(self.dialog.size());
        (s, s)
    }

    fn show(&mut self, ctx: &egui::Context, _snap: &Snapshot, _ask: &mut dyn FnMut(Ask)) -> bool {
        !self.dialog.show(ctx, self.port.as_ref())
    }

    fn connection_prompt(&self) -> bool {
        match &self.dialog {
            Dialog::Code(_) | Dialog::Sendspin(_) => true,
            Dialog::Password(p) => !matches!(p.after, crate::settings::port::AfterPassword::Save),
            _ => false,
        }
    }

    fn credential(&self) -> bool {
        self.connection_prompt() || matches!(self.dialog, Dialog::MaCode(_))
    }

    fn closed(&mut self) {
        self.dialog.cancel(self.port.as_ref());
    }

    fn request_close(&mut self) -> bool {
        self.dialog.request_close(self.port.as_ref())
    }
}

/// Decides when the dialog the app wants opens by itself: when no dialog
/// is open, and not again for the same request once it was closed by hand.
#[derive(Debug, Default)]
pub struct WantedGate {
    /// The request of the dialog that is open now, if it opened by itself.
    open: Option<String>,
    /// A request whose dialog was closed while the app still wanted it.
    declined: Option<String>,
}

impl WantedGate {
    /// The app wants the dialog for `key` (or none): whether to open it,
    /// given whether a dialog is open.
    pub fn admit(&mut self, key: Option<&str>, dialog_open: bool) -> bool {
        if self.declined.as_deref() != key {
            self.declined = None;
        }
        match key {
            Some(k) if !dialog_open && self.declined.as_deref() != Some(k) => {
                self.open = Some(k.to_string());
                true
            }
            _ => false,
        }
    }

    /// A connection waiting for a code takes precedence over an unrelated
    /// dialog, including a Music Assistant server code.
    #[cfg(any(windows, test))]
    pub(super) fn blocks_request(&self, key: &str, current: &dyn WindowContent, next: &dyn WindowContent) -> bool {
        if next.connection_prompt() {
            return current.connection_prompt() && self.open.as_deref() == Some(key);
        }
        current.credential() || !next.credential()
    }

    /// An explicit open can recover even a previously dismissed request.
    pub fn reopen(&mut self) { self.declined = None; }

    /// The open dialog closed; `still_wanted` is the app's request now.
    pub fn closed(&mut self, still_wanted: Option<&str>) {
        if let Some(k) = self.open.take() {
            if still_wanted == Some(k.as_str()) {
                self.declined = Some(k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::port::Port;
    use crate::model::fake::ScriptedEngine;
    use crate::settings::port::{CodeAsk, CodeStage};
    use crate::settings::scripted::ScriptedSettings;
    use std::sync::Mutex;

    static OPENED: Mutex<Vec<WindowsPage>> = Mutex::new(Vec::new());

    fn record(p: WindowsPage) {
        OPENED.lock().unwrap().push(p);
    }

    fn contents() -> (SettingsContents, Arc<ScriptedSettings>) {
        let s = Arc::new(ScriptedSettings::new());
        (SettingsContents { port: s.clone(), open_windows_page: record }, s)
    }

    fn snap(s: &str) -> Arc<Snapshot> {
        ScriptedEngine::new(s).snapshot()
    }

    #[test]
    fn each_request_for_settings_opens_a_view_of_the_panel_not_a_window() {
        use crate::shell::Views;
        let (c, s) = contents();
        let views = crate::settings::views::SettingsViews::new(s.clone());
        let playing = snap("kitchen-playing");
        for (open, title) in [
            (Open::Settings, "Settings"),
            (Open::SpeakerSettings(SpeakerId::new("kitchen")), "Kitchen"),
            (Open::MusicAssistantSettings, "Music Assistant"),
            (Open::MusicAssistantHowTo, "Music Assistant"),
            (Open::CantHear(None), "Can’t hear it?"),
            (Open::SpeakerMissing(None), "Speaker missing?"),
            (Open::AddByAddress, "Speaker missing?"),
        ] {
            let view = views.view(&open, &playing).unwrap_or_else(|| panic!("{open:?}: no view"));
            assert_eq!(view.bar(&playing).title, title, "{open:?}");
            assert!(c.open(&open, &playing, true).is_none(), "{open:?}: no window");
        }
        for open in [Open::Donate, Open::WhatsNew, Open::DownloadPage] {
            assert!(views.view(&open, &playing).is_none(), "{open:?}");
        }
    }

    #[test]
    fn update_now_in_the_panel_starts_the_update_and_opens_about() {
        let (c, s) = contents();
        let views = crate::settings::views::SettingsViews::new(s.clone());
        let snap = snap("notice-update-here");
        let line = crate::model::panel::panel(&snap.scene).notice.unwrap();
        let crate::model::Command::Open(open) = line.link.unwrap().command else { panic!("update link") };
        // A background check can replace the offer between pointer down and up.
        let mut refreshed = (*snap).clone();
        refreshed.scene.notices.update.as_mut().unwrap().version = "0.3.0".into();
        let view = open_view(&views, &c, &open, &refreshed, true).expect("a view");
        assert_eq!(view.bar(&snap).title, "About");
        assert_eq!(s.take_acts(), vec![Act::UpdateNow(Some("0.2.1".into()))]);
        let mut snap = (*snap).clone();
        snap.scene.notices.update.as_mut().unwrap().progress = crate::update_install::Progress::Ready { version: "0.2.1".into() };
        let link = crate::model::panel::panel(&snap.scene).notice.unwrap().link.unwrap();
        assert_eq!(link.label, "Install");
        let crate::model::Command::Open(open) = link.command else { panic!("Install link") };
        assert_eq!(open_view(&views, &c, &open, &snap, true).unwrap().bar(&snap).title, "About");
        assert_eq!(s.take_acts(), vec![Act::Install]);
    }

    #[test]
    fn a_folded_sonos_row_opens_the_password_for_its_airplay_identity() {
        let engine = ScriptedEngine::new("pc-office-needs-password");
        let mut scene = engine.snapshot().scene.clone();
        let id = SpeakerId::new("office");
        let row = scene.speakers.iter_mut().find(|s| s.id == id).unwrap();
        row.kind = crate::model::facts::SpeakerKind::Sonos;
        row.airplay_id = Some(SpeakerId::new("airplay:office"));
        // A click on the row plays by Sonos: no AirPlay password is asked first.
        row.way = crate::model::situation::WayChoice::Native;
        engine.publish(scene.clone());
        let (c, _) = contents();
        assert!(c.before_play(&id, None, &engine.snapshot()).is_none());
        // By AirPlay, the password of its AirPlay identity is asked first.
        scene.speakers.iter_mut().find(|s| s.id == id).unwrap().way = crate::model::situation::WayChoice::AirPlaySteady;
        engine.publish(scene);
        let snap = engine.snapshot();
        assert!(c.before_play(&id, None, &snap).is_some());
        assert!(wants_password(&snap, &id));
        assert_eq!(password_to_connect(&snap, &id).id, "airplay:office");
        assert!(password_to_connect(&snap, &id).wrong);
        let mut scene = snap.scene.clone();
        scene.situation.pick_failed.as_mut().unwrap().why = crate::model::situation::PickWhy::NeedsSecret(Secret::Password);
        engine.publish(scene);
        assert!(!password_to_connect(&engine.snapshot(), &id).wrong);
    }

    #[test]
    fn pairing_asks_for_the_password_or_starts_from_the_window_and_windows_pages_open_outside() {
        let (c, s) = contents();
        // The scripted engine's speaker that asks for a password.
        let needs = snap("pc-den-needs-code");
        assert!(c.open(&Open::Pair(SpeakerId::new("den")), &needs, true).is_none());
        assert_eq!(s.take_acts(), vec![Act::PairAgain("den".into())]);
        // Another speaker (a pairing the speaker forgot): pair again from
        // the window.
        assert!(c.open(&Open::Pair(SpeakerId::new("den-tv")), &snap("kitchen-playing"), true).is_none());
        assert_eq!(s.take_acts(), vec![Act::PairAgain("den-tv".into())]);
        // From elsewhere (a notification): the speaker's view, nothing
        // started; a password is asked for wherever the request comes from.
        assert_eq!(
            pair_from_outside(&Open::Pair(SpeakerId::new("den-tv")), &snap("kitchen-playing"), false),
            Some(Open::SpeakerSettings(SpeakerId::new("den-tv")))
        );
        assert_eq!(pair_from_outside(&Open::Pair(SpeakerId::new("den-tv")), &snap("kitchen-playing"), true), None);
        let engine = ScriptedEngine::new("pc-office-needs-password");
        let asking = engine.snapshot();
        assert_eq!(pair_from_outside(&Open::Pair(SpeakerId::new("office")), &asking, false), None);
        assert!(c.open(&Open::Pair(SpeakerId::new("office")), &asking, false).is_some(), "the password dialog");
        assert!(s.take_acts().is_empty());
        assert!(c.open(&Open::Donate, &snap("kitchen-playing"), true).is_none());
        assert_eq!(s.take_acts(), vec![Act::Donate]);
        // The notice line's links: the version's notes, and what About's
        // buttons do for a newer version.
        for (open, act) in [(Open::SettingsFolder, Act::OpenSettingsFolder), (Open::ShowSettingsCopy, Act::ShowSettingsCopy), (Open::WhatsNew, Act::ReleaseNotes), (Open::DownloadPage, Act::WhatsNew), (Open::Update("0.2.1".into()), Act::UpdateNow(Some("0.2.1".into())))] {
            assert!(c.open(&open, &snap("notice-update"), true).is_none());
            assert_eq!(s.take_acts(), vec![act]);
        }
        assert!(c.open(&Open::ReportProblem, &snap("restart-needed"), true).is_some());
        OPENED.lock().unwrap().clear();
        let pages = vec![WindowsPage::Sound, WindowsPage::VolumeMixer, WindowsPage::Network, WindowsPage::Security];
        for open in [Open::SoundSettings, Open::VolumeMixer, Open::NetworkSettings, Open::WindowsSecurity] {
            assert!(c.open(&open, &snap("kitchen-playing"), true).is_none());
        }
        assert_eq!(*OPENED.lock().unwrap(), pages);
        assert!(pages.iter().all(|p| p.uri().starts_with("ms-settings:")));
    }

    #[test]
    fn a_speaker_with_a_password_and_none_kept_asks_for_it_before_it_plays() {
        let (c, s) = contents();
        let playing = snap("pc-office-needs-password");
        assert!(c.before_play(&SpeakerId::new("kitchen"), None, &playing).is_none());
        let d = c.before_play(&SpeakerId::new("office"), None, &playing).expect("the password dialog");
        assert_eq!(d.title(&playing), Dialog::window_title(s.lang()));
        assert!(s.take_acts().is_empty(), "nothing is started before it is typed");
    }

    #[test]
    fn both_speaker_lists_open_the_same_password_dialog_and_leave_navigation_available() {
        use crate::model::{Command, Place, Surface};
        let (c, settings) = contents();
        let mut snap = snap("pc-office-needs-password");
        let office = Place::Speaker(SpeakerId::new("office"));
        let panel_pick = snap.panel.list.rows.iter().find(|r| r.place == office).unwrap().command.clone().unwrap();
        let tray_pick = snap.tray.menu.iter().find(|r| r.command == Some(panel_pick.clone())).unwrap().command.clone().unwrap();
        for (from, pick) in [(Surface::Tray, tray_pick), (Surface::Panel, panel_pick)] {
            let ShellAction::Password(dialog) = shell_action(&c, from, pick, &snap) else { panic!("password preflight on {from:?}") };
            assert!(dialog.connection_prompt());
            assert_eq!(dialog.title(&snap), Dialog::window_title(settings.lang()));
            assert!(matches!(shell_action(&c, from, Command::Open(Open::Panel), &snap), ShellAction::Window));
            assert!(matches!(shell_action(&c, from, Command::Quit, &snap), ShellAction::Quit));
        }
        let pc = Command::Switch { place: Place::ThisPc, way: None };
        assert!(matches!(shell_action(&c, Surface::Tray, pc.clone(), &snap), ShellAction::Dispatch(command) if command == pc));
        assert!(settings.take_acts().is_empty());
        with_connection_prompt(&mut snap);
        assert_eq!(snap.panel.list.this_pc.command, Some(Command::CancelSwitch));
        assert!(snap.tray.menu.iter().any(|r| r.checked && r.command == Some(Command::CancelSwitch)));
    }

    /// The rule the welcome keeps on the way through the shell: at its
    /// first step, trying a speaker again from the app's windows is its
    /// test chime again. Where the speaker asks for its password first,
    /// the password goes on to the chime, as on the welcome's own row, and
    /// not to a connection that moves the PC's sound.
    #[test]
    fn a_retry_in_the_welcome_asks_the_password_for_the_chime_not_for_the_sound() {
        use crate::model::{situation::FirstRunStep, Command, Place, Surface};
        use crate::settings::port::AfterPassword;
        let office = SpeakerId::new("office");
        // The password typed into the dialog the shell opens, and Enter.
        let submitted = |from: Surface, command: Command, welcome: Option<FirstRunStep>| {
            let (contents, settings) = contents();
            let engine = ScriptedEngine::new("pc-office-needs-password");
            let mut scene = engine.snapshot().scene.clone();
            scene.situation.first_run = welcome;
            engine.publish(scene);
            let snap = engine.snapshot();
            let ShellAction::Password(mut dialog) = shell_action(&contents, from, command, &snap) else { panic!("no password asked from {from:?}") };
            assert!(dialog.connection_prompt());
            let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
            let mut passes = crate::shell::passes::Passes::default();
            for frame in 0..8 {
                let mut input = crate::ui::preview::input(dialog.sizes().0, 1.0, frame as f64 * 0.05);
                match frame {
                    3 => input.events.push(egui::Event::Text("secret".into())),
                    5 => input.events.push(egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true,
                        repeat: false, modifiers: egui::Modifiers::NONE }),
                    _ => {}
                }
                let _ = ctx.run(input, |ctx| crate::shell::passes::dialog_pass(ctx, &mut passes, dialog.as_mut(), &snap));
            }
            match settings.take_acts().as_slice() {
                [Act::SubmitPassword { password, after, .. }] if password == "secret" => after.clone(),
                acts => panic!("the password wasn't submitted once: {acts:?}"),
            }
        };
        let retry = || Command::TryAgain(office.clone());
        for from in [Surface::Settings, Surface::Panel] {
            assert_eq!(submitted(from, retry(), Some(FirstRunStep::One)), AfterPassword::Chime(office.clone()),
                "Try Office again in the welcome, from {from:?}, connects Office and moves the sound");
            // With the welcome over, trying again connects, as before.
            assert_eq!(submitted(from, retry(), None), AfterPassword::Connect, "{from:?}");
        }
        // The engine makes a chime only of a retry from the app's windows,
        // at the first step: everything else asks as it did.
        assert_eq!(submitted(Surface::Tray, retry(), Some(FirstRunStep::One)), AfterPassword::Connect);
        let two = FirstRunStep::Two { speaker: SpeakerId::new("kitchen"), level: Some(25), limit: 100 };
        assert_eq!(submitted(Surface::Settings, retry(), Some(two)), AfterPassword::Connect);
        let pick = Command::Switch { place: Place::Speaker(office.clone()), way: None };
        assert_eq!(submitted(Surface::Panel, pick, Some(FirstRunStep::One)), AfterPassword::Connect);
    }

    #[test]
    fn escape_closes_a_local_password_and_cancels_a_wanted_tv_code() {
        use crate::model::{Command, Place, Surface};
        let (contents, settings) = contents();
        let snap = snap("pc-office-needs-password");
        for from in [Surface::Tray, Surface::Panel] {
            let pick = Command::Switch { place: Place::Speaker(SpeakerId::new("office")), way: None };
            let ShellAction::Password(password) = shell_action(&contents, from, pick, &snap) else { panic!("expected a password") };
            settings.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk {
                id: "tv".into(), name: "TV".into(), stage: CodeStage::Showing, seconds_left: Some(90),
            })));
            let (_, code) = contents.wanted().unwrap();
            for mut dialog in [password, code] {
                let ctx = crate::ui::preview::context(crate::fonts::definitions(&[], &mut |_| None).0, crate::ui::theme::Mode::Light);
                let mut input = crate::ui::preview::input(dialog.sizes().0, 1.0, 0.0);
                input.events.push(egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true,
                    repeat: false, modifiers: egui::Modifiers::NONE });
                let mut passes = crate::shell::passes::Passes::default();
                let _ = ctx.run(input, |ctx| crate::shell::passes::dialog_pass(ctx, &mut passes, dialog.as_mut(), &snap));
                assert!(passes.ends_the_window());
            }
            assert_eq!(settings.take_acts(), [Act::CancelPairing("tv".into())]);
        }
    }

    #[test]
    fn the_current_tv_code_replaces_a_different_credential_window() {
        let (contents, settings) = contents();
        let mut gate = WantedGate::default();
        let show = |id: &str| {
            settings.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk {
                id: id.into(), name: id.into(), stage: CodeStage::Showing, seconds_left: Some(90),
            })));
            contents.wanted().unwrap()
        };
        let (old_key, old) = show("office");
        assert!(gate.admit(Some(&old_key), false));
        let (key, next) = show("den");
        assert!(!gate.blocks_request(&key, old.as_ref(), next.as_ref()));
        assert!(gate.admit(Some(&key), false));
        assert!(gate.blocks_request(&key, next.as_ref(), next.as_ref()));
    }

    #[test]
    fn the_dialog_the_app_wants_opens_by_itself_once() {
        let (c, s) = contents();
        assert!(c.wanted().is_none());
        s.set(|st| st.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den-tv".into(), name: "Den TV".into(), stage: CodeStage::Showing, seconds_left: Some(90) })));
        let (key, _) = c.wanted().unwrap();
        // The countdown doesn't make it another request.
        s.set(|st| st.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den-tv".into(), name: "Den TV".into(), stage: CodeStage::Showing, seconds_left: Some(80) })));
        assert_eq!(c.wanted().unwrap().0, key);

        let mut g = WantedGate::default();
        assert!(g.admit(Some(&key), false));
        // Open: nothing more opens.
        assert!(!g.admit(Some(&key), true));
        // Closed by hand while still wanted: not again for the same request.
        g.closed(Some(&key));
        assert!(!g.admit(Some(&key), false));
        // Open from the icon, the menu or a second launch can recover a
        // still-wanted dialog that is no longer visible.
        g.reopen();
        assert!(g.admit(Some(&key), false));
        g.closed(Some(&key));
        // Once the app stops asking, the next request opens.
        assert!(!g.admit(None, false));
        assert!(g.admit(Some(&key), false));
        // Closed because the app no longer wants it: the next one opens.
        g.closed(None);
        assert!(g.admit(Some("code other"), false));
        // Another dialog is open: it waits.
        let mut g = WantedGate::default();
        assert!(!g.admit(Some(&key), true));
        assert!(g.admit(Some(&key), false));
    }
}
