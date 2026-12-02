//! Commands whose effect also belongs to the app or Windows.

use super::*;
use crate::airplay::record::{Heard, Stream};
use crate::engine::driver::refusal;
use crate::model::command::{DelayOutcome, DelayStep, NoticeKind, Open, VolumeOwner};

/// After *Donate*, the line doesn't ask again for this many days.
const DONATION_AFTER_DONATE_DAYS: u64 = 365;

const REALTIME_RECOVERY_MS: u64 = 30_000;

impl PlaceDriver {
    pub(super) fn command_id(&self, speaker: &SpeakerId) -> String {
        self.session_of(speaker).map(|(id, _)| id).unwrap_or_else(|| {
            let way = self.core.kept().ways.get(speaker).copied().unwrap_or(WayChoice::Native);
            self.app_id(speaker, way)
        })
    }

    pub(crate) fn command(&mut self, from: Surface, cmd: &Command) -> Result<Effect, Refusal> {
        let cmd = match cmd {
            Command::PhoneControl { target, command } => {
                let scene = self.scene_and_output().0;
                if crate::model::phone::control_target(&scene, command).as_ref() != Some(target) {
                    return Err(Refusal::ControlChanged);
                }
                command.as_ref()
            }
            cmd => cmd,
        };
        if *cmd == Command::Quit { self.platform.ending.begin(); }
        let now = self.clock();
        let obs = self.observe(now, false);
        let app = self.app.clone();
        // Older entry points can name the AirPlay ID of a speaker with two ways.
        let wish;
        let waiting = matches!(cmd, Command::PlayWhenListed { .. });
        let cmd = match cmd {
            Command::PlayWhenListed { picks_seen, .. } | Command::PlayAfterPairing { picks_seen, .. }
                if app.user_pick_count() != *picks_seen => return Ok(Effect::Done),
            Command::PlayWhenListed { speaker, picks_seen } => {
                wish = Command::PlayWhenListed { speaker: self.speaker_of(speaker.as_str()), picks_seen: *picks_seen };
                &wish
            }
            Command::PlayAfterPairing { speaker, .. } => {
                wish = Command::Switch { place: crate::model::Place::of_speaker(speaker), way: None };
                &wish
            }
            _ => cmd,
        };
        let canonical;
        let cmd = if let Command::Switch { place: crate::model::Place::Speaker(id), way } = cmd {
            let speaker = self.speaker_of(id.as_str());
            let way = way.or_else(|| {
                let status = obs.airplay.get(id.as_str()).filter(|_| speaker != *id)?;
                self.core.kept().ways.get(&speaker).copied().filter(|w| *w != WayChoice::Native)
                    .or(Some(match status.choice {
                        Some(crate::delay::DelayChoice::Short) => WayChoice::AirPlayShort,
                        _ => WayChoice::AirPlaySteady,
                    }))
            });
            canonical = Command::Switch { place: crate::model::Place::of_speaker(&speaker), way };
            &canonical
        } else if let Command::UseDelayChoice { speaker, choice } = cmd {
            let way = match choice {
                crate::model::facts::DelayChoice::Short => WayChoice::AirPlayShort,
                crate::model::facts::DelayChoice::Steady => WayChoice::AirPlaySteady,
            };
            canonical = Command::ChooseWay { speaker: speaker.clone(), way };
            &canonical
        } else { cmd };
        if from == Surface::Phone {
            if let Some(speaker) = crate::model::phone::busy_target(&self.core.situation(&obs.world, now), cmd) {
                return Err(Refusal::OnlyFromWindow { speaker });
            }
        }
        let mut switched_to_realtime = false;
        if let Command::ChooseWay { speaker, way } = cmd {
            let available = obs.world.speakers.iter().any(|s| s.id == *speaker && s.ways.contains(way));
            if !available { return Err(Refusal::ControlChanged); }
            let previous = self.core.situation(&obs.world, now).speaker(speaker).map(|s| s.way);
            switched_to_realtime = *way == WayChoice::AirPlayShort && previous != Some(*way);
            if self.core.place_speaker() != Some(speaker) && *way != WayChoice::Native {
                let id = self.app_id(speaker, *way);
                if app.delay_status_of(&id).choice.is_some() {
                    let choice = if *way == WayChoice::AirPlayShort { crate::delay::DelayChoice::Short } else { crate::delay::DelayChoice::Steady };
                    app.store_delay_choice(&id, choice, false).map_err(|why| refusal(why, speaker))?;
                }
            }
        }
        if matches!(cmd, Command::FirstRunAction(crate::model::command::FirstRunAction::Heard)) {
            use crate::http_server::ChimeEvidence;
            use crate::model::situation::FirstRunStep;
            if let Some(FirstRunStep::Two { speaker, level: Some(_), .. }) = self.core.situation(&obs.world, now).first_run {
                let attempt = app.hub.chime.lock().unwrap().as_ref().filter(|a| a.speaker == speaker).map(|a| a.evidence);
                if let Some(ChimeEvidence::AirPlay { way, realtime_choice, .. }) = attempt {
                    let id = self.app_id(&speaker, WayChoice::AirPlayShort);
                    app.record_airplay_answer(&id, Some(way), realtime_choice, Heard::Plays);
                    if realtime_choice { self.realtime_until.remove(&speaker); }
                }
            }
        }
        match cmd {
            Command::HeardAirPlay { speaker, connection } => {
                let (id, way) = app.airplay_way_now().filter(|(id, _)| self.speaker_of(id) == *speaker
                    && app.session_number() == *connection).ok_or(Refusal::ControlChanged)?;
                let realtime = way.stream == Stream::Realtime && app.delay_status_of(&id).choice != Some(crate::delay::DelayChoice::Steady);
                app.record_airplay_answer(&id, Some(way), realtime, Heard::Plays);
                if realtime { self.realtime_until.remove(speaker); }
                Ok(Effect::Done)
            }
            Command::BackToBuffered(speaker) => {
                if !self.realtime_until.get(speaker).is_some_and(|until| now.mono_ms < *until) {
                    return Err(Refusal::ControlChanged);
                }
                let id = self.app_id(speaker, WayChoice::AirPlayShort);
                let situation = self.core.situation(&obs.world, now);
                let on_short = situation.place_speaker() == Some(speaker)
                    && situation.speaker(speaker).is_some_and(|s| s.way == WayChoice::AirPlayShort)
                    && !situation.picking.as_ref().is_some_and(|p| &p.speaker == speaker);
                let actual = app.airplay_way_now().filter(|(active, way)| on_short && active == &id
                    && way.stream == Stream::Realtime).map(|(_, way)| way);
                app.record_airplay_answer(&id, actual, true, Heard::Silent);
                self.realtime_until.remove(speaker);
                self.command(from, &Command::ChooseWay { speaker: speaker.clone(), way: WayChoice::AirPlaySteady })
            }
            Command::ResetCarriedDelay(speaker) => {
                app.reset_carried_delay(&self.app_id(speaker, WayChoice::AirPlayShort));
                Ok(Effect::Done)
            }
            Command::SetVolume { owner, level } => {
                self.set_volume(owner, Some(*level), None);
                if matches!(owner, VolumeOwner::Speaker(_)) {
                    let (result, actions) = self.core.command(from, cmd, &obs.world, now);
                    self.execute(actions);
                    return result;
                }
                Ok(Effect::Done)
            }
            Command::SetMuted { owner, muted } => {
                self.set_volume(owner, None, Some(*muted));
                Ok(Effect::Done)
            }
            Command::ChangeDelay { speaker, step } => {
                let request = match *step {
                    DelayStep::Remove(ms) => crate::delay::Request::Remove(ms),
                    DelayStep::Add(ms) => crate::delay::Request::Add(ms),
                    DelayStep::SetTotal(total) => crate::delay::Request::Set(total),
                    DelayStep::Reset => crate::delay::Request::Set(0),
                };
                match app.change_delay(Some(&self.command_id(speaker)), request) {
                    Ok(o) => Ok(Effect::Delay(DelayOutcome {
                        speaker: speaker.clone(),
                        step: *step,
                        before_ms: o.from_ms,
                        after_ms: o.to_ms,
                        stopped_at_limit: o.clamped,
                    })),
                    Err(why) => Err(refusal(why, speaker)),
                }
            }
            Command::Reconnect(id) => {
                if self.core.connected_speaker() == Some(id) && self.session_of(id).is_some() {
                    app.reconnect_speaker();
                }
                Ok(Effect::Done)
            }
            Command::HideFromList(speaker) => {
                let id = speaker.as_str();
                let mut settings = app.speaker_settings(id);
                settings.hidden = true;
                app.set_speaker_settings(id, settings);
                self.list_at = None;
                Ok(Effect::Done)
            }
            Command::SearchAgain => { app.trigger_rescan(); Ok(Effect::Done) }
            Command::SearchAllNetworks => { app.set_discovery_adapter(None); Ok(Effect::Done) }
            Command::DonationShown => {
                if !self.donation_showing && app.should_show_donation_prompt() {
                    self.donation_showing = true;
                    app.snooze_donation_prompt(30);
                }
                Ok(Effect::Done)
            }
            Command::DismissNotice(NoticeKind::SettingsLoad) => {
                app.dismiss_settings_notice();
                Ok(Effect::Done)
            }
            Command::DismissNotice(NoticeKind::Donation) => {
                self.donation_showing = false;
                app.dismiss_donation_prompt();
                Ok(Effect::Done)
            }
            Command::Open(o) => {
                match o {
                    // Whoever followed the link isn't asked again for a
                    // long while: the app can't know whether they gave.
                    Open::Donate => {
                        self.donation_showing = false;
                        app.snooze_donation_prompt(DONATION_AFTER_DONATE_DAYS);
                    }
                    // The line about the update has done its job.
                    Open::WhatsNew => app.version_seen(),
                    _ => {}
                }
                let open = self.opener.lock().unwrap().take().ok_or(Refusal::WindowOnly)?;
                open(from, o.clone());
                self.opener.lock().unwrap().get_or_insert(open);
                Ok(Effect::Done)
            }
            Command::Listening { session, address, action } => {
                if app.listening_action(*session, *address, *action) { Ok(Effect::Done) } else { Err(Refusal::ControlChanged) }
            }
            Command::DismissNotice(NoticeKind::Updated) => {
                app.version_seen();
                Ok(Effect::Done)
            }
            Command::HideUpdate(version) => {
                app.snooze_update_banner(version);
                Ok(Effect::Done)
            }
            Command::DismissNotice(crate::model::command::NoticeKind::MissedPopup) => {
                self.core.dismiss_missed_popup();
                Ok(Effect::Done)
            }
            Command::DismissNotice(_) => Ok(Effect::Done),
            Command::UseBufferedOffer(speaker) => {
                let id = self.command_id(speaker);
                let status = app.delay_status_of(&id);
                if status.offer.is_none() || status.choice != Some(crate::delay::DelayChoice::Short)
                    || self.core.place_speaker() != Some(speaker)
                    || !obs.world.speakers.iter().any(|s| &s.id == speaker && s.ways.contains(&WayChoice::AirPlaySteady)) {
                    return Err(Refusal::ControlChanged);
                }
                let result = self.command(from, &Command::ChooseWay { speaker: speaker.clone(), way: WayChoice::AirPlaySteady });
                if result.is_ok() { app.close_delay_offer(&id); }
                result
            }
            Command::DelayOffer { speaker, take } => {
                let id = self.command_id(speaker);
                if *take {
                    app.take_delay_offer(&id);
                } else {
                    app.close_delay_offer(&id);
                }
                Ok(Effect::Done)
            }
            Command::SetDelay { speaker, ms } => app
                .set_delay_to(&self.command_id(speaker), *ms)
                .map(|_| Effect::Done)
                .map_err(|why| refusal(why, speaker)),
            Command::UseDefaultDelay(speaker) => app
                .use_default_delay(&self.command_id(speaker))
                .map(|_| Effect::Done)
                .map_err(|why| refusal(why, speaker)),
            _ => {
                let (result, actions) = self.core.command(from, cmd, &obs.world, now);
                if result.is_ok() {
                    if !waiting && (matches!(cmd, Command::Switch { .. } | Command::StayOnThisPc | Command::SwitchOutput(_)
                        | Command::TryAgain(_) | Command::PlayTakingOver(_) | Command::CancelSwitch)
                        || actions.iter().any(Do::starts_pick)) {
                        app.note_user_pick();
                    }
                    match cmd {
                        Command::ChooseWay { speaker, .. } if switched_to_realtime => {
                            self.realtime_until.retain(|_, until| now.mono_ms < *until);
                            self.realtime_until.insert(speaker.clone(), now.mono_ms + REALTIME_RECOVERY_MS);
                        }
                        Command::ChooseWay { speaker, way } if *way != WayChoice::AirPlayShort => { self.realtime_until.remove(speaker); }
                        Command::PanelShown(open) => {
                            self.panel_open = *open;
                            if !open { self.donation_showing = false; }
                        }
                        Command::Quit => {
                            self.stop_shortcuts();
                            self.quitting = true;
                            let pc = self.core.situation(&obs.world, now).pc_output;
                            *self.windows_decision.lock().unwrap() += 1;
                            self.prepare_handback(pc, obs.ours.clone(), self.lang);
                        }
                        Command::Release { for_update: true } | Command::ReleaseWindows { for_update: true, .. } => {
                            let mut cfg = app.user_config.lock().unwrap();
                            cfg.closed_for_update = true;
                            cfg.save();
                        }
                        _ => {}
                    }
                }
                self.execute(actions);
                if matches!(cmd, Command::Quit) {
                    let deadline = self.platform.ending.begin();
                    for done in self.releases.drain(..) {
                        let _ = done.recv_deadline(deadline);
                    }
                    self.platform.ending.finish(|| self.platform.handback.hand_back_now());
                }
                self.follow_calls(&obs.world);
                if result.is_ok() {
                    if let Command::RemoveSpeaker(k) | Command::ResetSpeaker(k) = cmd {
                        let mut ids = vec![self.app_id(k, WayChoice::Native)];
                        let ap = self.app_id(k, WayChoice::AirPlaySteady);
                        if !ids.contains(&ap) {
                            ids.push(ap);
                        }
                        for id in ids {
                            if matches!(cmd, Command::RemoveSpeaker(_)) && app.find_manual_speaker(&id).is_some() {
                                app.remove_manual_speaker(&id);
                            } else {
                                // Devices allowed for it are refused again at
                                // once, also while it plays, as its page no
                                // longer lists them.
                                app.forget_allowed(&id);
                                let mut cfg = app.user_config.lock().unwrap();
                                if cfg.speaker_settings.remove(&id).is_some() {
                                    cfg.save();
                                }
                            }
                        }
                        self.list_at = None;
                    }
                }
                result
            }
        }
    }

    fn set_volume(&mut self, owner: &VolumeOwner, level: Option<u8>, muted: Option<bool>) {
        match owner {
            VolumeOwner::Speaker(id) => {
                if self.core.connected_speaker() != Some(id) || self.session_of(id).is_none() {
                    return;
                }
                if let Some(level) = level {
                    self.app.set_speaker_volume(level.min(100) as u32);
                }
                if let Some(muted) = muted {
                    self.app.set_speaker_muted(muted);
                }
            }
            VolumeOwner::PcOutput(id) => {
                let (old, was_muted) = self.platform.outputs.volume(id).unwrap_or((0, false));
                if let Err(e) = self.platform.outputs.set_volume(id, level.unwrap_or(old), muted.unwrap_or(was_muted)) {
                    debug!("couldn't set this PC's level: {}", e);
                }
            }
            VolumeOwner::MusicAssistant => {
                if let Some(level) = level {
                    self.ma_before_mute = None;
                    self.app.set_ma_level(level);
                }
                if muted == Some(true) && self.ma_before_mute.is_none() {
                    self.ma_before_mute = Some(self.app.ma_level());
                    self.app.set_ma_level(0);
                } else if muted == Some(false) {
                    if let Some(level) = self.ma_before_mute.take().filter(|_| self.app.ma_level() == 0) {
                        self.app.set_ma_level(level);
                    }
                }
            }
        }
    }
}
