//! A sample-backed port for rendering the shell and exercising its controls.
use super::{
    command::{ticket, Outcome},
    samples,
    scene::Scene,
    view::view,
    Command, Effect, Port, PortCore, Snapshot, Surface, Ticket, Watch, Watcher,
};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Mutex};

pub struct ScriptedEngine {
    port: PortCore,
    commands: Mutex<Vec<(Surface, Command)>>,
    close_explained: AtomicBool,
    popup_seq: AtomicU64,
    close_popup_at: Mutex<Option<std::time::Instant>>,
    /// The welcome step whose test chime nobody answered when the window
    /// closed: it is back when the window opens.
    welcome_left: Mutex<Option<super::situation::FirstRunStep>>,
}

fn latest_seq(scene: &Scene) -> u64 {
    let sit = &scene.situation;
    [sit.popups.popup.as_ref().map(|p| p.seq), sit.popups.confirmation.as_ref().map(|q| q.seq),
        sit.confirm_in_panel.as_ref().map(|q| q.seq)].into_iter().flatten().max().unwrap_or(0)
}

impl ScriptedEngine {
    pub fn new(sample: &str) -> Self {
        let scene = samples::named(sample);
        Self {
            popup_seq: AtomicU64::new(latest_seq(&scene)),
            port: PortCore::new(view(scene, None, false, 1)),
            commands: Mutex::default(),
            close_explained: false.into(),
            close_popup_at: Mutex::default(),
            welcome_left: Mutex::default(),
        }
    }

    pub fn publish(&self, scene: Scene) {
        self.popup_seq.fetch_max(latest_seq(&scene), Ordering::Relaxed);
        self.port
            .publish(view(scene, None, false, self.port.next_version()));
    }

    /// Advance the one timed popup raised by a scripted shell action.
    pub fn tick(&self) {
        let mut at = self.close_popup_at.lock().unwrap();
        if at.is_some_and(|until| std::time::Instant::now() >= until) {
            *at = None;
            drop(at);
            let mut scene = self.snapshot().scene.clone();
            if scene.situation.popups.popup.as_ref().is_some_and(|p| p.what == super::situation::Popup::WindowClosed) {
                scene.situation.popups.popup = None;
                self.publish(scene);
            }
        }
    }

    fn first_run(&self, command: &Command) {
        use super::{command::FirstRunAction as Act, situation::{Confirm, FirstRunStep as Step, RowState, Spot}};
        let mut scene = self.snapshot().scene.clone();
        let sit = &mut scene.situation;
        match (command, sit.first_run.clone()) {
            (Command::FirstRunAction(Act::ShowAgain), _) => {
                sit.first_run = Some(Step::One);
                sit.confirm_in_panel = None;
            }
            (Command::FirstRunAction(Act::Chime(id)), Some(Step::One)) => {
                sit.confirm_in_panel = None;
                if let Some(row) = sit.speaker(id).filter(|r| !r.state.grey()) {
                    if !row.can_chime || matches!(row.state, RowState::Plain | RowState::MayBeInUse) {
                        sit.first_run = Some(Step::Two { speaker: id.clone(), level: row.can_chime.then_some(25), limit: 100 });
                    } else if row.state == RowState::PlayingElse {
                        sit.confirm_in_panel = Some(super::situation::Shown {
                            seq: self.popup_seq.fetch_add(1, Ordering::Relaxed) + 1, since_ms: 0, what: Confirm::ChimeBusy { speaker: id.clone(), who: None },
                        });
                    }
                }
            }
            (Command::Confirm { seq, yes }, Some(Step::One)) => {
                if let Some(Confirm::ChimeBusy { speaker, .. }) = sit.confirm_in_panel.take_if(|q| q.seq == *seq).map(|q| q.what) {
                    if *yes {
                        if let Some(row) = sit.speakers.iter_mut().find(|s| s.id == speaker) { row.state = RowState::Plain; }
                        sit.first_run = Some(Step::Two { speaker, level: Some(25), limit: 100 });
                    }
                }
            }
            (Command::FirstRunAction(Act::ChimeVolume(v)), Some(Step::Two { speaker, limit, level: Some(_) })) => {
                sit.first_run = Some(Step::Two { speaker, level: Some((*v).min(limit)), limit });
            }
            (Command::FirstRunAction(Act::Heard | Act::UseWithoutChecking), Some(Step::Two { speaker, level, .. })) => {
                for row in &mut sit.speakers { row.is_place = row.id == speaker; }
                sit.spot = Spot::Speaker(speaker.clone());
                scene.volume.place = level.map(super::facts::Level::at);
                sit.first_run = Some(Step::Three { speaker });
                sit.heard_at_welcome = level.is_some() && matches!(command, Command::FirstRunAction(Act::Heard));
            }
            (Command::FirstRunAction(Act::ChooseAnother), Some(Step::Two { .. })) => sit.first_run = Some(Step::One),
            (Command::FirstRunAction(Act::StartAtSignIn(on)), _) => scene.start_at_sign_in = *on,
            (Command::FirstRunAction(Act::Close | Act::Done), _) => {
                sit.first_run = None;
                sit.confirm_in_panel = None;
            }
            _ => return,
        }
        self.publish(scene);
    }

    pub fn received(&self) -> Vec<(Surface, Command)> {
        self.commands.lock().unwrap().clone()
    }
}

impl Port for ScriptedEngine {
    fn snapshot(&self) -> Arc<Snapshot> {
        self.port.snapshot()
    }
    fn watch(&self, watcher: Watcher) -> Watch {
        self.port.watch(watcher)
    }
    fn send(&self, from: Surface, command: Command) -> Ticket {
        use super::situation::{FirstRunStep, Popup, Shown};
        // A test chime that waits for the window waits no longer once the
        // person chooses where the sound plays, or acts in a welcome.
        if matches!(command, Command::Switch { .. } | Command::SwitchOutput(_) | Command::StayOnThisPc | Command::FirstRunAction(_))
            && self.welcome_left.lock().unwrap().take().is_some() {
            let mut scene = self.snapshot().scene.clone();
            scene.situation.welcome_waits = false;
            self.publish(scene);
        }
        match (&command, from) {
            (Command::WindowClosed, Surface::Panel) => {
                let mut scene = self.snapshot().scene.clone();
                // The window closed with the welcome open: the welcome ends,
                // and a chime that played and nobody answered waits for the
                // window.
                let welcome = scene.situation.first_run.take();
                let closed_welcome = welcome.is_some();
                if closed_welcome {
                    scene.situation.confirm_in_panel = None;
                    let left = welcome.filter(|step| matches!(step, FirstRunStep::Two { level: Some(_), .. }));
                    scene.situation.welcome_waits = left.is_some();
                    *self.welcome_left.lock().unwrap() = left;
                }
                let explain = !self.close_explained.swap(true, Ordering::Relaxed);
                if explain {
                    let seq = self.popup_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    scene.situation.popups.popup = Some(Shown { what: Popup::WindowClosed, seq, since_ms: 0 });
                    *self.close_popup_at.lock().unwrap() = Some(std::time::Instant::now() + std::time::Duration::from_millis(crate::engine::place::numbers::POPUP_WITH_BUTTON_MS));
                }
                if explain || closed_welcome { self.publish(scene); }
            }
            (Command::WindowOpened, Surface::Panel) => {
                if let Some(step) = self.welcome_left.lock().unwrap().take() {
                    let mut scene = self.snapshot().scene.clone();
                    scene.situation.first_run = Some(step);
                    scene.situation.welcome_waits = false;
                    self.publish(scene);
                }
            }
            (Command::PanelShown(true), Surface::Panel) | (Command::ClosePopup, Surface::Notification) => {
                let mut scene = self.snapshot().scene.clone();
                scene.situation.popups.popup = None;
                self.publish(scene);
            }
            (Command::FirstRunAction(_) | Command::Confirm { .. }, Surface::Panel | Surface::Settings) => self.first_run(&command),
            (Command::DismissNotice(_) | Command::HideUpdate(_), _) => {
                use super::command::NoticeKind;
                let mut scene = self.snapshot().scene.clone();
                let n = &mut scene.notices;
                match command {
                    Command::HideUpdate(ref v) if n.update.as_ref().is_some_and(|u| u.version == *v) => n.update = None,
                    Command::DismissNotice(NoticeKind::MissedPopup) => scene.situation.popups.missed = None,
                    Command::DismissNotice(NoticeKind::SettingsLoad) => n.settings_load = None,
                    Command::DismissNotice(NoticeKind::Updated) => n.updated_to = None,
                    Command::DismissNotice(NoticeKind::Donation) => n.donation_due = false,
                    _ => {}
                }
                self.publish(scene);
            }
            _ => {}
        }
        self.commands.lock().unwrap().push((from, command));
        let (reply, ticket) = ticket();
        reply.send(Outcome {
            result: Ok(Effect::Done),
            snapshot: self.snapshot(),
        });
        ticket
    }
    fn level(&self) -> f32 {
        self.port.level()
    }
}
