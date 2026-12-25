//! Windows' observations and the app's protocol ids for each speaker.

use super::*;
use crate::delay::DelayChoice;
use crate::engine::facts;
use crate::model::facts::{Presence, SpeakerFacts, SpeakerKind};
use crate::model::situation::ConnKind;
use crate::platform::{Player, PlayerStatus as Status};
use crate::sendspin_app::MA_OUTPUT_ID;

#[derive(Clone)]
pub(super) struct Ids {
    pub id: SpeakerId,
    pub native: Option<String>,
    pub airplay: Option<String>,
}

impl Ids {
    pub fn has(&self, app_id: &str) -> bool {
        self.native.as_deref() == Some(app_id) || self.airplay.as_deref() == Some(app_id)
    }

    /// One speaker, listed with and without its other way.
    fn shares_a_way(&self, other: &Ids) -> bool {
        (self.native.is_some() && self.native == other.native) || (self.airplay.is_some() && self.airplay == other.airplay)
    }

    fn for_way(&self, way: WayChoice) -> &str {
        let preferred = match way {
            WayChoice::Native => self.native.as_ref(),
            _ => self.airplay.as_ref(),
        };
        preferred.or(self.native.as_ref()).or(self.airplay.as_ref()).map_or(self.id.as_str(), String::as_str)
    }
}

fn airplay(s: &SpeakerFacts) -> bool {
    matches!(s.kind, SpeakerKind::HomePod | SpeakerKind::HomePodPair | SpeakerKind::AppleTv | SpeakerKind::AirPlay)
}

fn upnp(s: &SpeakerFacts) -> bool {
    matches!(s.kind, SpeakerKind::Sonos | SpeakerKind::SonosPair | SpeakerKind::SonosGroup | SpeakerKind::Other { .. })
}

/// A pair keeps the UPnP row's place in the list, even when its AirPlay
/// announcement came first.
pub(super) fn fold(list: &[SpeakerFacts], mut choice: impl FnMut(&str) -> Option<DelayChoice>) -> Vec<(Ids, SpeakerWorld)> {
    let mut rows = Vec::new();
    for s in list {
        let twin = s.twin.as_ref().and_then(|id| list.iter().find(|t| t.id == *id));
        if airplay(s) && twin.is_some_and(upnp) {
            continue;
        }
        let ap = if airplay(s) { Some(s) } else { twin.filter(|t| upnp(s) && airplay(t)) };
        let mut ways = Vec::new();
        if !airplay(s) {
            ways.push(WayChoice::Native);
        }
        if let Some(t) = ap.filter(|t| t.presence == Presence::Found) {
            use WayChoice::{AirPlayShort, AirPlaySteady};
            match choice(t.id.as_str()) {
                Some(DelayChoice::Short) => ways.extend([AirPlayShort, AirPlaySteady]),
                Some(DelayChoice::Steady) => ways.extend([AirPlaySteady, AirPlayShort]),
                None => ways.push(AirPlayShort),
            }
        }
        rows.push((
            Ids {
                id: s.id.clone(),
                native: (!airplay(s)).then(|| s.id.as_str().into()),
                airplay: ap.map(|t| t.id.as_str().into()),
            },
            SpeakerWorld {
                found: s.presence != Presence::NotFound || ap.is_some_and(|t| t.presence != Presence::NotFound),
                ways,
                shows_doing: upnp(s),
                can_chime: (upnp(s) && s.presence == Presence::Found) || ap.is_some_and(|t| t.presence == Presence::Found),
                level_unreadable: airplay(s),
                pair_waiting: match s.presence {
                    Presence::WaitingForPair { found, of } => Some((found, of)),
                    _ => None,
                },
                ..SpeakerWorld::found(s.id.as_str())
            },
        ));
    }
    rows
}

pub(super) struct Observation {
    pub world: World,
    pub players: Vec<Player>,
    pub ours: Option<PcOutputId>,
    pub outputs: Vec<crate::model::facts::PcOutput>,
    pub airplay: HashMap<String, crate::delay::DelayStatus>,
    /// This PC's connections with what Windows says of each network.
    pub networks: Vec<crate::model::facts::NetworkSeen>,
}

impl PlaceDriver {
    pub(super) fn app_id(&self, speaker: &SpeakerId, way: WayChoice) -> String {
        if speaker.is_music_assistant() {
            return MA_OUTPUT_ID.into();
        }
        self.ids.iter().find(|s| s.id == *speaker).map_or(speaker.as_str(), |s| s.for_way(way)).into()
    }

    pub(super) fn speaker_of(&self, id: &str) -> SpeakerId {
        if let Some((_, _, speaker)) = self.bound_as.as_ref().filter(|(_, bound, _)| bound == id) {
            return speaker.clone();
        }
        if id == MA_OUTPUT_ID {
            return SpeakerId::music_assistant();
        }
        self.ids
            .iter()
            .find(|s| s.has(id))
            .or_else(|| self.bound_ids.as_ref().filter(|s| s.has(id)))
            .map_or_else(|| SpeakerId::new(id), |s| s.id.clone())
    }

    pub(super) fn bound(&self) -> Option<(String, u64)> {
        self.app.session.lock().unwrap().as_ref().map(|s| (s.stable_id(), self.app.session_number()))
    }

    pub(super) fn session_of(&self, speaker: &SpeakerId) -> Option<(String, u64)> {
        self.bound().filter(|(id, _)| self.speaker_of(id) == *speaker)
    }

    pub(super) fn observe(&mut self, clock: Clock, remember_network: bool) -> Observation {
        let app = &self.app;
        if self.list_at.is_none_or(|at| clock.mono_ms.saturating_sub(at) >= 1000) {
            self.list = facts::speaker_list(app);
            self.grouped = facts::grouped_members(app);
            self.list_at = Some(clock.mono_ms);
        }
        let binding = app.session.lock().unwrap().as_ref().map(|session| {
            let start_volume_known = match session {
                crate::app::ActiveSession::AirPlay(s) => s.start_volume_known,
                crate::app::ActiveSession::AirPlay2(s) => s.start_volume_known,
                _ => false,
            };
            (session.stable_id(), app.session_number(), start_volume_known, matches!(session, crate::app::ActiveSession::Sendspin(s) if !s.accepts_volume()))
        });
        if self.bound_as.as_ref().is_some_and(|(n, _, _)| binding.as_ref().is_none_or(|(_, current, _, _)| current != n)) {
            self.bound_as = None;
        }
        let local_level = binding.as_ref().is_some_and(|(_, _, _, local)| *local);
        let start_volume_known = binding.as_ref().is_some_and(|(_, _, read, _)| *read);
        let bound = binding.map(|(id, _, _, _)| id);
        let bound_place = self.bound_as.as_ref().map(|(_, _, speaker)| speaker);
        let seen = self.platform.network.connections();
        let networks = seen
            .iter()
            .map(|c| crate::model::facts::NetworkSeen { adapter: c.adapter.clone(), name: c.name.clone(), private: c.private, kind: c.kind, vpn: c.vpn })
            .collect();
        let connections: Vec<_> = seen.into_iter().map(|c| Connection { net: NetId(c.id), name: c.name, kind: c.kind }).collect();
        let mut airplay = HashMap::new();
        let mut rows = fold(&self.list, |id| {
            let status = app.delay_status_of(id);
            let choice = status.choice;
            airplay.insert(id.to_owned(), status);
            choice
        });
        let (ma_found, ma_playing) = match app.sendspin_source_state() {
            Some(crate::sendspin::source::SourceState::Connected { streaming, .. }) => (true, streaming),
            _ => (false, false),
        };
        if app.is_sendspin_source_enabled() {
            rows.push((
                Ids { id: SpeakerId::music_assistant(), native: Some(MA_OUTPUT_ID.into()), airplay: None },
                SpeakerWorld { shows_doing: false, can_chime: false, found: ma_found, ..SpeakerWorld::found(MA_OUTPUT_ID) },
            ));
        }
        // The speaker this PC's stream is bound to keeps its row, and stays
        // found, until that stream ends. A search can miss a speaker, or
        // one of the two ways to it, at any time; the stream it takes says
        // more about it than a search does, and one that broke says so
        // itself. (A dock whose UPnP side answered only some searches lost
        // its AirPlay stream at each change, and its row changed its id.)
        // Music Assistant is not found by a search: its row says whether
        // its server is connected, which is all its stream is.
        let was = self.bound_row.as_ref().filter(|(ids, _)| bound.as_deref().is_some_and(|id| ids.has(id)));
        let place = bound_place.cloned().or_else(|| was.map(|(ids, _)| ids.id.clone())).filter(|k| !k.is_music_assistant());
        if let (Some(app_id), Some(place)) = (bound.as_deref(), place) {
            let was = was.filter(|(ids, _)| ids.id == place);
            // Its row now: under its id, or, when one of its two ways came
            // or went, under the id of the way that is listed.
            let at = rows.iter().position(|(ids, _)| ids.id == place).or_else(|| {
                rows.iter().position(|(ids, _)| ids.has(app_id) || was.is_some_and(|(w, _)| w.shares_a_way(ids)))
            });
            match (at, was) {
                (Some(at), was) => {
                    rows[at].0.id = place.clone();
                    rows[at].1.id = place;
                    // Listed without the way the stream goes by, or as a
                    // speaker that cannot play now (a search missed one
                    // HomePod of its pair, say): its row as it was.
                    if let Some(row) = was.filter(|_| !rows[at].0.has(app_id) || !rows[at].1.available()) {
                        rows[at] = row.clone();
                    }
                }
                // No search lists it now. (A Sonos room that another
                // room's group took in is told apart further down.)
                (None, Some(row)) if !self.grouped.contains_key(&place) => rows.push(row.clone()),
                _ => {}
            }
        }
        let kept = self.core.kept();
        self.ids.clear();
        let mut speakers = Vec::new();
        for (ids, mut s) in rows {
            s.only_from_window = ids.airplay.as_deref().is_some_and(|id| app.is_airplay_newcomer(id));
            let plays_here =
                bound_place.map_or_else(|| bound.as_deref().is_some_and(|id| ids.has(id)), |k| *k == ids.id);
            if plays_here && bound.is_some() && s.available() {
                self.bound_row = Some((ids.clone(), s.clone()));
            }
            if let Some(id) = bound.as_deref().filter(|_| plays_here) {
                // Music Assistant can play a chime only while it plays
                // this PC's sound.
                s.can_chime |= self.core.connected_speaker() == Some(&ids.id) && (!s.id.is_music_assistant() || ma_playing);
                // A fixed player starts at full scale on its first session.
                // Later sessions use the level kept for this speaker.
                s.level_unreadable |= local_level && kept.levels.contains_key(&s.id);
                self.bound_ids = Some(ids.clone());
                s.level = if s.id.is_music_assistant() {
                    Some(app.ma_level())
                } else {
                    app.current_volume().map(|v| v.min(100) as u8)
                };
                if ids.airplay.as_deref() == Some(id) {
                    s.shows_doing = false;
                    s.level_unreadable = !start_volume_known;
                }
            }
            self.ids.push(ids);
            speakers.push(s);
        }
        if bound.is_none() {
            self.bound_ids = None;
            self.bound_row = None;
        }
        let bound_speaker = bound.as_deref().map(|id| self.speaker_of(id));
        let net = connections.iter().find(|c| c.kind != ConnKind::Other).map(|c| &c.net);
        // Music Assistant's network is the one this PC was on when its
        // server connected, the same server connecting again included. A
        // connection can outlast a change of network by some seconds, so
        // being connected doesn't say it is on this network.
        let ma_now = ma_found.then(|| app.sendspin_source_arrivals());
        let ma_arrived = remember_network && ma_found && self.ma_connected != ma_now;
        if remember_network && (net.is_some() || !ma_found) {
            self.ma_connected = ma_now;
        }
        let settings = {
            let mut cfg = app.user_config.lock().unwrap();
            let mut changed = false;
            for (s, ids) in speakers.iter_mut().zip(&self.ids) {
                let key = s.id.as_str();
                // A discovery announcement alone doesn't make this a previously used speaker.
                let used = cfg.speaker_settings.contains_key(key) || cfg.last_speaker_id.as_deref() == Some(key);
                let here = if s.id.is_music_assistant() { ma_arrived } else { remember_network && s.found && used };
                if let Some(net) = net.filter(|_| here) {
                    let entry = cfg.speaker_settings.entry(key.into()).or_default();
                    if entry.network.as_ref() != Some(net) {
                        entry.network = Some(net.clone());
                        changed = true;
                    }
                }
                // The name it is listed under, for its row and notes while it
                // isn't found.
                if remember_network && s.found && used && !s.id.is_music_assistant() {
                    let own = self.list.iter().find(|f| f.id == s.id).map(|f| f.own_name.trim()).filter(|n| !n.is_empty());
                    if let Some(own) = own {
                        let entry = cfg.speaker_settings.entry(key.into()).or_default();
                        if entry.seen_name.as_deref() != Some(own) {
                            entry.seen_name = Some(own.to_string());
                            changed = true;
                        }
                    }
                }
                s.follows_airplay_clock = ids.airplay.as_ref().and_then(|id| cfg.speaker_settings.get(id))
                    .is_some_and(|s| s.airplay_clock_mode == Some(crate::airplay::ap2_ptp::ClockMode::Follow));
                s.network = cfg.speaker_settings.get(key).and_then(|v| v.network.clone());
                let active = bound.as_deref().filter(|id| ids.has(id)).unwrap_or(key);
                s.max_level = cfg
                    .speaker_settings
                    .get(active)
                    .and_then(|v| v.volume_limit)
                    .or_else(|| cfg.speaker_settings.get(key).and_then(|v| v.volume_limit));
            }
            // A speaker absent on this network still needs its last network
            // in the world for the core's minute after a change of network.
            let mut absent: Vec<_> = cfg.speaker_settings.iter().filter(|(_, s)| s.network.is_some())
                .map(|(k, _)| k.as_str())
                .chain(kept.place.iter().chain(kept.named.iter()).map(SpeakerId::as_str))
                .filter(|id| !self.ids.iter().any(|s| s.has(id) || s.id.as_str() == *id) && *id != MA_OUTPUT_ID)
                .collect();
            absent.sort_unstable();
            absent.dedup();
            for id in absent {
                let saved = cfg.speaker_settings.get(id);
                // A Sonos room inside another room's group is on the
                // network, reached through that room: it has no way of its
                // own until it leaves the group.
                let grouped_with = self.grouped.get(&SpeakerId::new(id)).cloned();
                speakers.push(SpeakerWorld {
                    found: grouped_with.is_some(),
                    grouped_with,
                    can_chime: self.core.connected_speaker().is_some_and(|k| k.as_str() == id && bound_speaker.as_ref() == Some(k)),
                    level_unreadable: local_level && bound_speaker.as_ref().is_some_and(|k| k.as_str() == id && kept.levels.contains_key(k)),
                    ways: Vec::new(),
                    follows_airplay_clock: saved.is_some_and(|s| s.airplay_clock_mode == Some(crate::airplay::ap2_ptp::ClockMode::Follow)),
                    network: saved.and_then(|s| s.network.clone()),
                    max_level: saved.and_then(|s| s.volume_limit),
                    ..SpeakerWorld::found(id)
                });
            }
            // The HomePod pairs seen, for the next run.
            if let Some(pairs) = app.airplay_discovery.as_ref().map(|a| a.pair_memory()) {
                if cfg.homepod_pairs != pairs {
                    cfg.homepod_pairs = pairs;
                    changed = true;
                }
            }
            if changed {
                cfg.save();
            }
            SettingsWorld {
                switch_back_after_quiet: cfg.switch_back_after_quiet,
                notes: cfg.notes_by_clock,
                only_some_apps: cfg.only_some_apps,
            }
        };
        let outputs = &self.platform.outputs;
        let ours = outputs.our_output();
        let output_turned_off = ours.is_none() && self.platform.device.turned_off();
        let players = self.platform.players.list();
        let enabled: Vec<_> = outputs.list().iter().filter(|o| Some(&o.id) != ours.as_ref()).map(|o| o.to_model()).collect();
        let world = World {
            speakers,
            outputs: enabled.iter()
                .map(|o| OutputWorld { id: o.id.clone(), name: o.name.clone(), kind: o.kind })
                .collect(),
            default_output: outputs.default_output().map(|o| output_ref(o, &ours)),
            multimedia_output: outputs.default_for(crate::platform::Role::Multimedia).map(|o| output_ref(o, &ours)),
            our_device: ours.is_some(),
            can_repair: ours.is_none() && !output_turned_off && self.platform.device.can_repair(),
            output_turned_off,
            players: players
                .iter()
                .map(|p| PlayerWorld {
                    id: PlayerId::new(&p.id),
                    app: AppKey::new(p.app.as_deref().unwrap_or(&p.id)),
                    name: p.name.clone(),
                    status: match p.status {
                        Status::Playing => PlayerStatus::Playing,
                        Status::Paused => PlayerStatus::Paused,
                        Status::Stopped => PlayerStatus::Stopped,
                        Status::Other => PlayerStatus::Other,
                    },
                })
                .collect(),
            connections,
            settings,
            popup_settings: self.platform.desk.popup_settings(),
            screen_reader: self.platform.desk.screen_reader(),
            panel_open: self.panel_open,
            music_assistant_playing: ma_playing,
            sound_unreadable: app.sound_input_lost(),
        };
        Observation { world, players, ours, outputs: enabled, airplay, networks }
    }
}

pub(super) fn output_ref(id: PcOutputId, ours: &Option<PcOutputId>) -> OutputRef {
    if Some(&id) == ours.as_ref() {
        OutputRef::Ours
    } else {
        OutputRef::Pc(id)
    }
}
