//! The app behind the phone page and the API routes it uses: what the
//! panel shows now, and the panel's own commands, sent to the engine as any
//! other surface sends them.

use std::sync::Arc;

use crate::app::App;
use crate::http_server::{Declined, DelayAsk, Remote};
use crate::model::{phone, Command, Surface};

/// The phone page's way into `app`.
pub fn for_app(app: Arc<App>) -> Arc<dyn Remote> {
    Arc::new(AppRemote(app))
}

struct AppRemote(Arc<App>);

impl Remote for AppRemote {
    fn status(&self) -> Option<phone::Status> {
        self.0.engine_view().map(|view| phone::status_for_run(&view, self.0.has_window()))
    }

    fn has_window(&self) -> bool {
        self.0.has_window()
    }

    fn select(&self, id: &str, from_phone: bool) -> Result<(), Declined> {
        self.0.switch_from_remote_surface(id, if from_phone { Surface::Phone } else { Surface::Api })
    }

    fn volume(&self, place: Option<&str>, level: Option<u8>, muted: Option<bool>) -> Result<(), Declined> {
        let view = self.0.engine_view().ok_or_else(not_running)?;
        volume_commands(&view, place, level, muted)?.into_iter().try_for_each(|cmd| self.0.command_and_wait(Surface::Api, phone::guarded(&view.scene, cmd)))
    }

    fn delay(&self, speaker: Option<&str>, connection: Option<&str>, ask: DelayAsk) -> Result<(), Declined> {
        let view = self.0.engine_view().ok_or_else(not_running)?;
        let speaker = match speaker {
            // An id from the status, or one that names a way of reaching a
            // speaker (the API's speaker list).
            Some(id) => crate::engine::place_driver::speaker_for_pick(&self.0, id),
            None => match view.scene.situation.place_speaker() {
                Some(id) => id.clone(),
                None => {
                    let why = crate::model::view::refusal_text(view.lang, &crate::model::Refusal::NoDelayHere, &view);
                    return Err(Declined::Refused(why));
                }
            },
        };
        let cmd = delay_command(&view, speaker.clone(), ask)?;
        if let Some(target) = connection {
            if view.scene.situation.place_speaker() != Some(&speaker) || target != phone::delay_connection(&view.scene) {
                return Err(Declined::Refused(phone::act_gone(view.lang)));
            }
            self.0.command_and_wait(Surface::Phone, phone::guarded(&view.scene, cmd))
        } else { self.0.command_and_wait(Surface::Api, cmd) }
    }

    fn act(&self, act: &str, from_phone: bool) -> Result<(), Declined> {
        let view = self.0.engine_view().ok_or_else(not_running)?;
        // Sent as what it came from: the engine decides what each may do.
        let from = if from_phone { Surface::Phone } else { Surface::Api };
        match phone::act(&view, act) {
            Some(command) => self.0.command_and_wait(from, command),
            None => Err(Declined::Refused(phone::act_gone(view.lang))),
        }
    }
}

fn not_running() -> Declined {
    Declined::Failed(format!("{} isn't running.", crate::PRODUCT_NAME))
}

/// Translate a delay requested by the phone editor or the scripting API.
fn delay_command(view: &crate::model::Snapshot, speaker: crate::model::SpeakerId, ask: DelayAsk) -> Result<Command, Declined> {
    Ok(match ask {
        DelayAsk::Step(step) => Command::ChangeDelay { speaker, step },
        DelayAsk::To(ms) => Command::SetDelay { speaker, ms },
        DelayAsk::Heard(ms) => {
            let way = view.scene.speaker(&speaker).and_then(|s| s.ways.iter().find(|w| w.way == s.way))
                .ok_or_else(|| Declined::Refused(phone::act_gone(view.lang)))?;
            Command::ChangeDelay { speaker, step: way.delay.exact_step(ms) }
        }
        DelayAsk::Default => Command::UseDefaultDelay(speaker),
    })
}

/// The commands that set the place's volume as asked, for `place` (the
/// place the asker saw). A stale gesture receives a conflict.
fn volume_commands(
    view: &crate::model::Snapshot,
    place: Option<&str>,
    level: Option<u8>,
    muted: Option<bool>,
) -> Result<Vec<Command>, Declined> {
    if place.is_some_and(|p| p != phone::volume_owner(&view.scene) && p != phone::place_id(view)) {
        return Err(Declined::Refused(phone::act_gone(view.lang)));
    }
    let Some(volume) = view.panel.place.volume.as_ref().filter(|v| !v.dimmed) else {
        return Err(Declined::Refused(view.status.clone()));
    };
    let Some(owner) = volume.owner.clone() else {
        return Err(Declined::Refused(view.status.clone()));
    };
    let mut commands = Vec::new();
    if let Some(muted) = muted {
        commands.push(Command::SetMuted { owner: owner.clone(), muted });
    }
    if let Some(level) = level {
        let level = level.min(volume.limit.unwrap_or(100)).min(100);
        commands.push(Command::SetVolume { owner, level });
    }
    Ok(commands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{samples, view::view, DelayStep, VolumeOwner};

    fn snapshot(sample: &str) -> crate::model::Snapshot {
        view(samples::named(sample), Some(&samples::kitchen()), false, 1)
    }

    /// The paused-speaker button goes to the engine from where it was
    /// pressed: the phone page as the phone, a script as a script.
    #[test]
    fn the_paused_speaker_button_is_sent_from_where_it_was_pressed() {
        use crate::model::{command::ticket, Effect, Outcome, PortCore, situation::Standing};
        for (from_phone, surface) in [(true, Surface::Phone), (false, Surface::Api)] {
            let mut scene = samples::named("kitchen-playing");
            let kitchen = samples::kitchen();
            scene.situation.standing.push(Standing::PausedAtSpeaker { speaker: kitchen.clone() });
            let port = Arc::new(PortCore::new(view(scene, None, false, 1)));
            let app = App::for_tests();
            assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
            let snapshot = port.snapshot();
            app.set_command_sink(Box::new(move |from, cmd| {
                assert_eq!((from, cmd), (surface, Command::PlayOnSpeaker(kitchen.clone())));
                let (reply, ticket) = ticket();
                reply.send(Outcome { result: Ok(Effect::Done), snapshot: snapshot.clone() });
                ticket
            }));
            let page = for_app(app);
            let buttons = page.status().unwrap().message.unwrap().offers.buttons;
            assert_eq!(buttons.len(), 1);
            assert_eq!(buttons[0].label, "Play on Kitchen");
            page.act(&buttons[0].act, from_phone).unwrap();
        }
    }

    #[test]
    fn a_phone_connected_to_a_windowless_app_has_a_way_to_pair() {
        use crate::model::PortCore;
        let app = App::for_tests();
        let port = Arc::new(PortCore::new(snapshot("pc-den-needs-code")));
        assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
        // Like the headless launch, provide the remote and no window opener.
        let note = for_app(app).status().unwrap().message.unwrap();
        let guidance = format!("{} {}", note.text, note.offers.on_pc.as_deref().unwrap_or_default());
        assert!(!note.offers.buttons.is_empty() || ["headless", "service", "without a window", "stop", "restart"]
            .iter().any(|word| guidance.to_lowercase().contains(word)),
            "windowless pairing instruction: {guidance}");
    }

    /// The page is made for the run it is served by: with the app's window,
    /// what only the window does is named for the PC; without one, the page
    /// says so. The same note, both ways.
    #[test]
    fn the_phone_is_sent_to_the_window_only_in_a_run_that_has_one() {
        use crate::model::PortCore;
        for has_window in [true, false] {
            let config = crate::app::AppConfig { has_window, ..App::test_config() };
            let app = App::with_settings(config, crate::user_config::UserConfig::in_memory(), None, None);
            let port = Arc::new(PortCore::new(snapshot("pc-den-needs-code")));
            assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
            // The engine refuses every pick here as one for the window.
            let (kitchen, refused) = (samples::kitchen(), port.snapshot());
            let speaker = kitchen.clone();
            app.set_command_sink(Box::new(move |_, _| {
                let (reply, ticket) = crate::model::command::ticket();
                let result = Err(crate::model::Refusal::OnlyFromWindow { speaker: speaker.clone() });
                reply.send(crate::model::Outcome { result, snapshot: refused.clone() });
                ticket
            }));
            let remote = for_app(app);
            assert_eq!(remote.has_window(), has_window);
            let name = port.snapshot().scene.speaker_name(&kitchen);
            for from_phone in [true, false] {
                let why = remote.select(kitchen.as_str(), from_phone).unwrap_err();
                let expected = if has_window {
                    format!("To play on “{name}”, pick it in the Stream To Speaker window.")
                } else {
                    format!("This run of Stream To Speaker has no window (it was started with --headless). To play on “{name}”, stop it, start it without --headless and pick “{name}” in the window.")
                };
                assert_eq!(why, Declined::Refused(expected));
            }
            let said = remote.status().unwrap().message.unwrap().offers.on_pc.unwrap();
            let expected = if has_window {
                "On the PC, choose “Enter the code…”."
            } else {
                "This run of Stream To Speaker has no window (it was started with --headless). To choose “Enter the code…”, stop it and start it without --headless."
            };
            assert_eq!(said, expected);
        }
    }

    #[test]
    fn the_volume_goes_to_the_place_the_asker_saw_and_nowhere_else() {
        let v = snapshot("kitchen-playing");
        let kitchen = VolumeOwner::Speaker(samples::kitchen());
        assert_eq!(
            volume_commands(&v, Some(samples::kitchen().as_str()), Some(40), None).unwrap(),
            [Command::SetVolume { owner: kitchen.clone(), level: 40 }]
        );
        let headphones = snapshot("pc-headphones-connected");
        let output = phone::volume_owner(&headphones.scene);
        assert!(output.starts_with("pc-output:"));
        let mut moved = headphones.scene.clone();
        moved.situation.spot = crate::model::situation::Spot::ThisPc(Some(moved.outputs[0].id.clone()));
        let moved = view(moved, None, false, 2);
        assert!(matches!(volume_commands(&moved, Some(&output), None, Some(true)), Err(Declined::Refused(_))));
        // Without a place: the place now.
        assert_eq!(
            volume_commands(&v, None, None, Some(true)).unwrap(),
            [Command::SetMuted { owner: kitchen, muted: true }]
        );
        // The place changed since the page drew: nothing changes.
        assert!(volume_commands(&v, Some(phone::THIS_PC_ID), Some(40), None).is_err());
    }

    #[test]
    fn a_volume_limit_caps_what_a_phone_asks_for() {
        let v = snapshot("kitchen-volume-limit");
        let limit = v.panel.place.volume.as_ref().and_then(|v| v.limit).expect("the sample has a limit");
        let commands = volume_commands(&v, None, Some(100), None).unwrap();
        assert!(matches!(commands.as_slice(), [Command::SetVolume { level, .. }] if *level == limit), "{commands:?}");
    }

    #[test]
    fn the_delay_typed_in_and_the_default_are_the_panels_commands() {
        let k = samples::kitchen();
        assert_eq!(
            delay_command(&snapshot("kitchen-playing"), k.clone(), DelayAsk::Step(DelayStep::Remove(25))).unwrap(),
            Command::ChangeDelay { speaker: k.clone(), step: DelayStep::Remove(25) }
        );
        assert_eq!(delay_command(&snapshot("kitchen-playing"), k.clone(), DelayAsk::To(180)).unwrap(), Command::SetDelay { speaker: k.clone(), ms: 180 });
        assert_eq!(delay_command(&snapshot("kitchen-playing"), k.clone(), DelayAsk::Default).unwrap(), Command::UseDefaultDelay(k));
    }
}
