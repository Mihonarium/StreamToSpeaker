//! The rules and all the surfaces see the same outputs, speakers and clock.

use super::*;
use crate::delay::{self, DelayChoice, DelayStatus};
use crate::engine::facts::delay_range;
use crate::model::facts::{
    CutOutOffer, DelayFrom, DelaySteps, Level, NoticeFacts, Progress, SearchFacts, SearchPhase, SpeakerDelay, SpeakerKind,
    VolumeFacts,
};
const SEARCH_WINDOW: Duration = Duration::from_secs(10);
use crate::model::scene::{Scene, SpeakerSeen, WaySeen};
use crate::model::situation::SpeakerNow;
use crate::model::text::t;
use world::{Ids, Observation};

impl PlaceDriver {
    #[cfg(test)]
    pub(crate) fn scene(&mut self) -> Scene {
        self.scene_and_output().0
    }

    pub(super) fn scene_and_output(&mut self) -> (Scene, Option<PcOutputId>) {
        let now = self.clock();
        let obs = self.observe(now, false);
        let w = &obs.world;
        let mut situation = self.core.situation(w, now);
        // The rules know an app by the name of its program's file; people
        // read the name Windows shows for it.
        for s in &mut situation.standing {
            use crate::model::situation::Standing;
            let display_name = |app: &mut String| {
                if let Some(name) = self.app_names.get(app) { app.clone_from(name); }
            };
            match s {
                Standing::AppElsewhere { app, .. } => display_name(app),
                Standing::OnlySomeApps { apps, .. } => {
                    if apps.iter().any(String::is_empty) {
                        apps.clear();
                    } else {
                        apps.iter_mut().for_each(display_name);
                        apps.sort();
                        apps.dedup();
                    }
                }
                _ => {}
            }
        }
        // Until the pick commits, the old room may already have released its stream.
        // Use one binding for its playback state, volume and connection identity.
        let (connection, place_level, room_only) = self.place_controls(situation.place_speaker(), situation.picking.is_some());
        if situation.place_speaker().is_some() && connection == 0 && situation.doing == crate::model::situation::Doing::Playing {
            situation.doing = crate::model::situation::Doing::NothingPlaying;
        }
        let place = situation.place_speaker();
        // A Sonos room inside another room's group has no row of its own
        // (while it is still the place, line 1 names it by its row); a
        // note about it still names it.
        let mut unlisted = Vec::new();
        let mut speakers: Vec<_> = w
            .speakers
            .iter()
            .zip(&situation.speakers)
            .enumerate()
            .filter_map(|(i, (row, state))| {
                if row.grouped_with.is_some() && Some(&row.id) != place {
                    let name = self.app.speaker_name(row.id.as_str()).unwrap_or_else(|| t!(self.lang, KindSpeaker));
                    unlisted.push((row.id.clone(), name));
                    return None;
                }
                let keep = Some(&row.id) == place || Some(&row.id) == self.core.named();
                self.scene_row(self.ids.get(i), row, state, keep, &obs)
            })
            .collect();
        if let Some(room) = speakers.iter_mut().find(|s| Some(&s.id) == place) {
            let checking_short = situation.picking.as_ref().map_or(room.way == WayChoice::AirPlayShort,
                |pick| pick.speaker == room.id && pick.way == WayChoice::AirPlayShort);
            let id = self.app_id(&room.id, WayChoice::AirPlayShort);
            room.realtime.back_to_buffered = checking_short && room.offers(WayChoice::AirPlaySteady)
                && self.app.realtime_recovery.lock().unwrap().as_ref().is_some_and(|(of, until)| of == &id && now.mono_ms < *until);
        }
        let pc = situation
            .pc_volume_output()
            .and_then(|id| self.platform.outputs.volume(id))
            .map(|(value, muted)| Level {
                value,
                muted,
                limit: None,
            });
        let progress = place
            .and_then(|id| {
                let d = self
                    .app
                    .delay_status()
                    .filter(|d| self.speaker_of(&d.id) == *id)?;
                Some(match d.progress {
                    delay::Progress::Done => Progress::Settled,
                    delay::Progress::CatchingUp { ms_to_go } => Progress::Live { to_go_ms: ms_to_go },
                    delay::Progress::WillReconnect => Progress::ReconnectPending,
                    delay::Progress::Reconnecting { .. } => Progress::Reconnecting,
                })
            })
            .unwrap_or(Progress::Settled);
        let mut search = SearchFacts::default();
        if !self.app.speaker_search_enabled() {
            search.phase = SearchPhase::Off;
        } else {
            let status = self.app.search_status.lock().unwrap();
            search.searching = status.error.is_none() && (status.started.elapsed() < SEARCH_WINDOW
                || self.app.rescan_in_flight.load(std::sync::atomic::Ordering::Acquire));
            if !w.speakers.iter().any(|s| s.found && self.list.iter().any(|row| row.id == s.id && !row.hidden)) {
                search.phase = if search.searching { SearchPhase::Looking } else { SearchPhase::NoneFound };
            }
        }
        // Before the scene: its fields below hold the settings' lock until
        // the scene is made, and these facts take that lock too.
        let notices = self.notices();
        let playback_issue = if connection != 0 && situation.doing == crate::model::situation::Doing::Playing
            && !self.app.playback_starting(connection) {
            use crate::app::UpnpReception;
            use crate::model::scene::PlaybackIssue;
            let issue = if self.app.selected_session_dead()
                || place.is_some_and(SpeakerId::is_music_assistant) && !w.music_assistant_playing {
                Some(PlaybackIssue::Disconnected)
            } else {
                match self.app.upnp_reception(connection) {
                    Some(UpnpReception::NoReader) => Some(PlaybackIssue::NoReader),
                    Some(UpnpReception::Other(_)) => Some(PlaybackIssue::OtherReader),
                    None if matches!(self.app.speaker_reached_this_pc(), Some(crate::airplay::Reached::No { silent: true })) =>
                        Some(PlaybackIssue::ClockNotReached),
                    _ => None,
                }
            };
            if self.app.session_number() == connection { issue } else { Some(PlaybackIssue::Disconnected) }
        } else { None };
        let scene = Scene {
            connection, playback_issue,
            attempt: self.core.switch_generation(),
            lang: self.lang,
            start_at_sign_in: matches!(situation.first_run, Some(crate::model::situation::FirstRunStep::Three { .. })) && crate::autostart::is_enabled(),
            apps_on_ours: self.apps_on_ours.clone().filter(|_| w.playback_on_pc() && obs.ours.is_some()),
            situation,
            speakers,
            unlisted,
            outputs: obs.outputs,
            volume: VolumeFacts {
                room_only,
                pc,
                place: place_level,
            },
            progress,
            steps: DelaySteps::default(),
            search,
            networks: obs.networks,
            repair: self.core.repair_note(w),
            notices,
        };
        (scene, obs.ours)
    }

    fn place_controls(&self, place: Option<&SpeakerId>, switching: bool) -> (u64, Option<Level>, Option<String>) {
        let Some(id) = place else { return (0, None, None) };
        let session = self.app.session.lock().unwrap();
        let bound = session.as_ref().map(|s| s.stable_id()).filter(|key| self.speaker_of(key) == *id);
        let number = bound.as_ref().map_or(0, |_| self.app.session_number());
        if id.is_music_assistant() && (bound.is_some() || !switching) {
            let mut level = Level::at(self.app.ma_level());
            if let Some(before) = self.ma_before_mute.filter(|_| level.value == 0) {
                level.value = before;
                level.muted = true;
            }
            return (number, Some(level), None);
        }
        let Some(key) = bound else { return (0, None, None) };
        let level = self.app.current_volume().map(|value| (value.min(100) as u8, self.app.vsync.is_muted()));
        let room_only = match session.as_ref() {
            Some(crate::app::ActiveSession::Upnp(s)) if s.renderer.is_group() && s.renderer.group_volume_control_url().is_none() =>
                Some(s.renderer.room_name().to_owned()),
            _ => None,
        };
        drop(session);
        (number, level.map(|(value, muted)| Level {
            value, muted,
            limit: self.app.volume_limit(&key).or_else(|| self.app.volume_limit(id.as_str())),
        }), room_only)
    }

    /// What the notice line can say now.
    fn notices(&self) -> NoticeFacts {
        let app = &self.app;
        let (settings_save, settings_load) = app.panel_settings_attention(self.lang);
        NoticeFacts {
            settings_save, settings_load,
            listening: self.core.place_speaker().and_then(|id| {
                let (key, session) = app.listening_connection()?;
                (self.speaker_of(&key) == *id).then(|| app.listening_notice(id, &key, session)).flatten()
            }),
            adapter_off: match app.current_discovery_scope() {
                crate::discovery_net::Resolved::Paused { name } => Some(name),
                _ => None,
            },
            update: app.update_offer(),
            updated_to: app.updated_to(),
            donation_due: self.donation_showing || app.should_show_donation_prompt(),
        }
    }

    fn scene_row(
        &self,
        ids: Option<&Ids>,
        row: &SpeakerWorld,
        state: &SpeakerNow,
        keep: bool,
        obs: &Observation,
    ) -> Option<SpeakerSeen> {
        let id = &row.id;
        let lang = self.lang;
        let (name, kind, used_here, last_used, address) =
            if let Some(s) = self.list.iter().find(|s| s.id == *id) {
                if s.hidden && !keep {
                    return None;
                }
                (
                    s.name.clone(),
                    s.kind.clone(),
                    s.used_here,
                    s.last_used,
                    Some(s.address.clone()).filter(|a| !a.is_empty()),
                )
            } else {
                let saved = self.app.speaker_settings(id.as_str());
                let ma = id.is_music_assistant();
                let on_network = obs
                    .world
                    .connections
                    .iter()
                    .any(|c| Some(&c.net) == row.network.as_ref());
                // Music Assistant has a row before it has ever connected,
                // where its setup can say what is missing. Once it has, it
                // follows its network as a speaker does.
                let elsewhere = if ma { !row.found && row.network.is_some() && !on_network } else { !on_network };
                if !keep && (saved.hidden || elsewhere) {
                    return None;
                }
                // Its name, or the name it was last listed under; never its
                // id.
                let name = if ma {
                    t!(lang, MaName)
                } else {
                    self.app.speaker_name(id.as_str()).unwrap_or_else(|| t!(lang, KindSpeaker))
                };
                let kind = if ma {
                    SpeakerKind::Sendspin
                } else {
                    SpeakerKind::Other { maker: None }
                };
                (name, kind, true, saved.last_played, None)
            };
        let mut ways = Vec::new();
        let ap = ids
            .and_then(|s| s.airplay.as_ref())
            .and_then(|id| obs.airplay.get(id));
        for way in [
            WayChoice::Native,
            WayChoice::AirPlayShort,
            WayChoice::AirPlaySteady,
        ] {
            if !row.ways.contains(&way) {
                continue;
            }
            let status = match way {
                WayChoice::Native => {
                    // A Sonos group can bind its coordinator under another row.
                    // Read the same active setting that a delay press edits.
                    let bound = self.bound_as.as_ref().filter(|(_, _, row)| row == id && state.way == way);
                    let app_id = bound.map(|(_, bound, _)| bound.as_str()).or_else(|| ids?.native.as_deref())?;
                    self.app.delay_status_of(app_id)
                }
                _ => self.airplay_preview(ap?, way),
            };
            let mut delay = SpeakerDelay {
                own_ms: status.figure.own_ms,
                change_ms: status.change_ms,
                floor_ms: status.figure.floor_ms,
                from: match status.figure.from {
                    delay::FigureFrom::Asked => DelayFrom::Asked,
                    delay::FigureFrom::Reported => DelayFrom::Reported,
                },
            };
            if let Some(ms) = self.app.checked_delay_ms(&status, way, way == state.way) {
                delay.from = DelayFrom::Measured(ms);
            }
            // Music Assistant owns the setting. Its page can still show a listening check.
            let limits = delay_range(&status).or_else(|| (id.is_music_assistant() && matches!(delay.from, DelayFrom::Measured(_)))
                .then_some((crate::model::facts::DelayRange { max_removed_ms: 0, max_added_ms: 0 }, crate::model::facts::Applies::Fixed)));
            if let Some((range, applies)) = limits {
                ways.push(WaySeen {
                    way, delay,
                    adjustment_floor_ms: status.adjustment_floor_ms,
                    range,
                    applies,
                    offer: status.offer.map(|o| match o.what {
                        delay::Offered::Add(ms) => CutOutOffer::Add { ms },
                        delay::Offered::UseSteady => CutOutOffer::UseSteady,
                    }),
                });
            }
        }
        let airplay = ap.and_then(|d| d.choice).map(|c| match c {
            DelayChoice::Short => WayChoice::AirPlayShort,
            DelayChoice::Steady => WayChoice::AirPlaySteady,
        });
        let mut realtime = crate::model::scene::RealtimeSeen::default();
        let mut carried_delay = false;
        if let Some(ap) = ap {
            let settings = self.app.speaker_settings(&ap.id);
            // Buffered can use the same transport. Only an answer about the named
            // Real time choice belongs on its line.
            realtime.heard = settings.realtime_answer;
            realtime.failed = settings.realtime_start_failed;
            carried_delay = self.app.delay_carried_over(&ap.id, ap.kind);
        }
        let airplay_id = ids.and_then(|s| s.airplay.as_deref());
        let needs_airplay_password = airplay_id.is_some_and(|key| {
            self.app.asked_for_password(key) || (self.list.iter().any(|s| s.id.as_str() == key && s.advertises_password)
                && !self.app.user_config.lock().unwrap().airplay_passwords.contains_key(key))
        });
        Some(SpeakerSeen {
            realtime, carried_delay, needs_airplay_password,
            airplay_id: airplay_id.map(SpeakerId::new),
            id: id.clone(),
            way: state.way,
            ways,
            airplay,
            name,
            kind,
            used_here,
            last_used,
            address,
        })
    }

    /// The other AirPlay line previews a fresh connection with that
    /// choice. The active session's buffered flag belongs to its own way,
    /// and so does an offer after its sound cut out.
    fn airplay_preview(&self, current: &DelayStatus, way: WayChoice) -> DelayStatus {
        let choice = if way == WayChoice::AirPlayShort {
            DelayChoice::Short
        } else {
            DelayChoice::Steady
        };
        let mut status = current.clone();
        if current.choice.is_some_and(|c| c != choice) {
            let setting = self.app.delay_preview(&current.id, current.kind, choice);
            status.choice = setting.choice;
            status.own_delay_ms = setting.own_ms;
            status.delay_ms = setting.delay_ms();
            status.figure = setting.figure();
            status.adjustment_floor_ms = status.figure.floor_ms;
            status.change_ms = setting.change_ms;
            status.limits = setting.limits;
            status.applies = setting.applies;
            status.offer = None;
            status.loss = None;
            status.active_lead_ms = None;
        }
        status
    }
}
