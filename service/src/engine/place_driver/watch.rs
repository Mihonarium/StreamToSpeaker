//! Changes since the previous look. A system notice takes the same
//! observations immediately, between the regular sound samples.

use super::*;
use crate::app::ActiveSession;
use crate::delay::Progress;
use crate::engine::place::sound::Level;
use crate::engine::{driver, signals};
pub(super) use driver::Buttons;
use world::Observation;

fn output_changes(before: &World, now: &World, at_ms: u64) -> Vec<Event> {
    let mut events = Vec::new();
    for o in &now.outputs {
        if !before.outputs.iter().any(|p| p.id == o.id) {
            events.push(Event::Output(OutputEvent::Added {
                id: o.id.clone(),
                kind: o.kind,
                name: o.name.clone(),
                at_ms,
            }));
        }
    }
    for o in &before.outputs {
        if !now.outputs.iter().any(|p| p.id == o.id) {
            events.push(Event::Output(OutputEvent::Removed { id: o.id.clone(), at_ms }));
        }
    }
    if before.our_device != now.our_device {
        events.push(Event::Output(OutputEvent::DeviceChanged { present: now.our_device, at_ms }));
    }
    if before.default_output != now.default_output || before.multimedia_output != now.multimedia_output {
        events.push(Event::Output(OutputEvent::DefaultChanged { at_ms }));
    }
    events
}

fn changes(old: &Observation, obs: &Observation, at_ms: u64) -> Vec<Event> {
    let (before, now) = (&old.world, &obs.world);
    let mut events = output_changes(before, now, at_ms);
    for (p, raw) in now.players.iter().zip(&obs.players) {
        match old.players.iter().find(|r| r.id == raw.id) {
            Some(r) if r.status == raw.status => {
                if r.title != raw.title {
                    events.push(Event::Player(PlayerEvent::Other { id: p.id.clone() }));
                }
            }
            _ => events.push(Event::Player(PlayerEvent::Status { id: p.id.clone(), status: p.status })),
        }
    }
    for p in &before.players {
        if !now.players.iter().any(|r| r.id == p.id) {
            events.push(Event::Player(PlayerEvent::Status { id: p.id.clone(), status: PlayerStatus::Stopped }));
        }
    }
    if before.connections != now.connections {
        events.push(Event::Network);
    }
    for (from, to, signal) in [(before, now, SpeakerSignal::Announced), (now, before, SpeakerSignal::Unannounced)] {
        for s in to.speakers.iter().filter(|s| s.available()) {
            if !from.speakers.iter().any(|p| p.id == s.id && p.available()) {
                events.push(Event::Speaker { id: s.id.clone(), signal: signal.clone() });
            }
        }
    }
    events.extend(group_changes(before, now));
    events
}

/// A Sonos room taken into another room's group, and one listed on its
/// own again after it left a group.
fn group_changes(before: &World, now: &World) -> Vec<Event> {
    let mut events = Vec::new();
    for s in &now.speakers {
        let was = before.speakers.iter().find(|p| p.id == s.id).and_then(|p| p.grouped_with.as_ref());
        let signal = match (&s.grouped_with, was) {
            (Some(with), was) if was != Some(with) => SpeakerSignal::GroupedInto { with: with.clone() },
            (None, Some(_)) if s.found => SpeakerSignal::LeftGroup,
            _ => continue,
        };
        events.push(Event::Speaker { id: s.id.clone(), signal });
    }
    events
}

/// What the world at the app's start says of rooms that are inside
/// another room's group already.
pub(super) fn grouped_at_start(now: &World) -> Vec<Event> {
    now.speakers
        .iter()
        .filter_map(|s| {
            let with = s.grouped_with.clone()?;
            Some(Event::Speaker { id: s.id.clone(), signal: SpeakerSignal::GroupedInto { with } })
        })
        .collect()
}

#[derive(Default)]
pub(super) struct SessionWatch {
    number: u64,
    dead: bool,
    fetch: Option<UpnpFetch>,
}

struct UpnpFetch {
    given_at: Instant,
    played_ms: u64,
    seen_ms: Option<u64>,
    reported: bool,
    state: Option<String>,
    uri: Option<String>,
    group: Option<Vec<String>>,
    /// The units of the other rooms it played with, as last known.
    members: Vec<String>,
    /// The rooms of them asked whether this PC's stream plays on there.
    asked: Vec<String>,
    /// A stop that arrived before the room reported who leads its group now.
    pending_stop: Option<PendingStop>,
    /// The asking under way.
    following: Option<Following>,
}

/// A genuine stop needn't change the group or produce a group event.
#[derive(Default)]
struct PendingStop {
    read: Option<std::sync::mpsc::Receiver<Vec<crate::sonos::ZoneGroup>>>,
    next_ask_ms: u64,
}

impl PendingStop {
    /// Ask off the driver thread while waiting for the room's next event.
    /// The receiver belongs to this stream and is dropped if the stop is superseded.
    fn groups(&mut self, app: &Arc<App>, number: u64, now: Clock) -> Option<Vec<crate::sonos::ZoneGroup>> {
        if let Some(read) = &self.read {
            match read.try_recv() {
                Ok(groups) => {
                    self.read = None;
                    return Some(groups);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.read = None,
            }
        }
        if now.mono_ms < self.next_ask_ms {
            return None;
        }
        self.next_ask_ms = now.mono_ms.saturating_add(signals::ASK_EVERY_AT_FIRST.as_millis() as u64);
        let (tell, read) = std::sync::mpsc::channel();
        let app = Arc::clone(app);
        let started = std::thread::Builder::new().name("stream-to-speaker-stop-topology".into()).spawn(move || {
            if let Some(groups) = app.groups_after_stop(number) {
                let _ = tell.send(groups);
            }
        });
        if started.is_ok() {
            self.read = Some(read);
        }
        None
    }
}

/// Asking a room of the group whether the sound goes on there now (see
/// `signals::new_leader`). Until it answers, what the room that played
/// says is held: if the sound moved, it no longer counts.
struct Following {
    /// The place whose room played.
    from: SpeakerId,
    /// The id of the room the session moved to, if it did.
    answer: std::sync::mpsc::Receiver<Option<String>>,
    /// The room's transport signals meanwhile.
    held: Vec<SpeakerSignal>,
    /// What the group change says of the room if the sound didn't move.
    otherwise: Option<SpeakerSignal>,
}

impl PlaceDriver {
    /// Process output changes already visible when a decision is made, even if
    /// their Windows notification is still waiting in the event queue.
    pub(super) fn observe_pending_outputs(&mut self, world: &World, now: Clock) {
        let Some(before) = &mut self.seen else { return };
        let events = output_changes(&before.world, world, now.mono_ms);
        if events.is_empty() { return; }
        before.world.outputs.clone_from(&world.outputs);
        before.world.our_device = world.our_device;
        before.world.default_output.clone_from(&world.default_output);
        before.world.multimedia_output.clone_from(&world.multimedia_output);
        for e in events { self.event(e, world, now); }
    }

    pub(super) fn compare(&mut self, system: Option<SystemEvent>) {
        let now = self.clock();
        let obs = self.observe(now, true);
        let w = &obs.world;
        if let Some(before) = &self.seen {
            if before.world.connections != w.connections && self.app.current_discovery_scope() == crate::discovery_net::Resolved::All {
                self.app.discovery_network_changed();
            } else if before.networks != obs.networks {
                if let Some(choice) = self.app.user_config.lock().unwrap().discovery_adapter.as_ref() {
                    let on_adapter = |n: &&crate::model::facts::NetworkSeen| n.adapter.as_deref().is_some_and(|id|
                        id.trim_matches(['{', '}']).eq_ignore_ascii_case(choice.key.trim_matches(['{', '}'])));
                    if before.networks.iter().filter(on_adapter).map(|n| &n.name)
                        .ne(obs.networks.iter().filter(on_adapter).map(|n| &n.name)) {
                        self.app.discovery_network_changed();
                    }
                }
            }
            for e in changes(before, &obs, now.mono_ms) {
                self.event(e, w, now);
            }
        }
        // Only the most recent request owns a receiver. A slow open or replay
        // superseded by another output cannot change this one's retry state.
        if let Some(result) = &self.pass_result {
            let opened = match result.try_recv() {
                Ok(opened) => Some(opened),
                Err(crossbeam_channel::TryRecvError::Disconnected) => Some(false),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
            };
            if let Some(opened) = opened {
                self.pass_result = None;
                if let Some(output) = self.passing.clone() {
                    self.event(Event::PassOpened { output, opened }, w, now);
                }
            }
        }
        if matches!(system, Some(SystemEvent::OutputsChanged | SystemEvent::DefaultOutputChanged)) {
            self.event(Event::OutputsChanged, w, now);
        }
        let power = match system {
            Some(SystemEvent::Suspending) => Some(PowerEvent::Suspending),
            Some(SystemEvent::Resumed) => Some(PowerEvent::Resumed),
            Some(SystemEvent::SessionEnding) => Some(PowerEvent::SigningOut),
            _ => None,
        };
        if let Some(p) = power {
            self.event(Event::Power(p), w, now);
        }
        if !w.playback_on_pc() || obs.ours.is_none() {
            self.apps_on_ours = None;
        }
        if system.is_none() {
            let sessions = self.platform.sessions.sessions();
            if let Some(ours) = obs.ours.as_ref().filter(|_| w.playback_on_pc()) {
                let mut names: Vec<_> = sessions.iter().filter(|s| !s.system_sounds && s.output == *ours)
                    .map(|s| s.app.clone()).collect();
                names.sort();
                names.dedup();
                self.apps_on_ours = Some(names);
            }
            *self.app.sounding_apps.lock().unwrap() = sessions.iter()
                .filter(|s| !s.system_sounds && Some(&s.output) == obs.ours.as_ref()
                    && s.peak > place::numbers::LEVEL_THRESHOLD)
                .map(|s| s.key.clone())
                .collect();
            for s in sessions.iter().filter(|s| !s.system_sounds) {
                if self.app_names.get(&s.key) != Some(&s.app) {
                    self.app_names.insert(s.key.clone(), s.app.clone());
                }
            }
            let levels = sessions
                .into_iter()
                .map(|s| Level {
                    app: AppKey::new(&s.key),
                    output: world::output_ref(s.output, &obs.ours),
                    peak: s.peak,
                    system: s.system_sounds,
                })
                .collect::<Vec<_>>();
            if levels.is_empty() {
                let actions = self.core.tick(w, now);
                self.execute(actions);
            } else {
                self.event(Event::Sound(levels), w, now);
            }
        }
        for h in self.app.signals.take() {
            self.event(Event::Speaker { id: self.speaker_of(&h.speaker), signal: h.signal }, w, now);
        }
        for e in self.session_events(now) {
            self.event(e, w, now);
        }
        if self.app.listening_mode() == crate::user_config::ListeningMode::TellMe {
            if let Some((key, session)) = self.app.listening_connection() {
                let speaker = self.speaker_of(&key);
                if self.core.place_speaker() == Some(&speaker) {
                    for row in self.app.listening_requests().into_iter().filter(|r| r.session == session && r.playing && !r.hidden && !r.stopped) {
                        if !self.app.stream_gate.grants_peer(row.address) && self.notified_devices.insert(row.address) {
                            let popup = crate::model::situation::Popup::OtherDevicePlaying {
                                reading: self.app.hub.listeners().contains(&row.address),
                                speaker: speaker.clone(), name: (row.name != row.address.to_string()).then_some(row.name), address: row.address,
                            };
                            self.core.raise_popup(popup, w, now);
                            break;
                        }
                    }
                }
            }
        }
        Buttons::follow(&self.app, &mut self.buttons);
        self.remember_playback(w, now);
        self.follow_calls(w);
        self.seen = Some(obs);
    }

    /// History belongs to the folded row. The protocol sessions also read
    /// their own saved starting level before the core sees the connection.
    pub(super) fn remember_playback(&mut self, w: &World, now: Clock) {
        let playing = self.core.connected_speaker().filter(|id| self.session_of(id).is_some()
            && self.parked.as_ref().is_none_or(|p| p.speaker != **id)).cloned();
        let delivered = playing.as_ref().filter(|_| {
            match self.app.session.lock().unwrap().as_ref() {
                Some(ActiveSession::AirPlay(s)) => s.loss_counts().sounding > 0,
                Some(ActiveSession::AirPlay2(s)) => s.loss_counts().sounding > 0 || s.samples.has_delivered(),
                Some(ActiveSession::Upnp(s)) => s.samples.has_delivered(),
                Some(ActiveSession::Sendspin(s)) => s.volume_control().samples().has_delivered(),
                Some(ActiveSession::MusicAssistant(_)) => matches!(self.app.sendspin_source_state(),
                    Some(crate::sendspin::source::SourceState::Connected { streaming: true, .. })),
                None => false,
            }
        });
        let seconds = now.wall.0.max(0) as u64 / 1000;
        if delivered.is_some() && self.core.sounding_at_speaker(now) {
            let mut cfg = self.app.user_config.lock().unwrap();
            if crate::app::App::start_donation_wait(&mut cfg, seconds) { cfg.save(); }
        }
        if self.played.as_ref() != delivered {
            if let Some(id) = delivered {
                if !crate::airplay::discovery::is_instance_id(id.as_str()) {
                    let mut cfg = self.app.user_config.lock().unwrap();
                    let s = cfg.speaker_settings.entry(id.as_str().into()).or_default();
                    s.last_played = Some(seconds);
                    // Music Assistant's network is recorded when its server
                    // connects: its output starts with no server connected,
                    // on whatever network this PC is on.
                    let net = w.connections.iter().find(|c| c.kind != crate::model::situation::ConnKind::Other);
                    if let Some(net) = net.filter(|_| !id.is_music_assistant()) {
                        s.network = Some(net.net.clone());
                    }
                    cfg.save();
                    self.list_at = None;
                }
            }
            self.played = delivered.cloned();
        }
        let Some((id, level)) = playing.filter(|id| !id.is_music_assistant()).zip(self.app.current_volume()) else {
            self.level = None;
            return;
        };
        let level = level.min(100) as u8;
        let since = match &self.level {
            Some((speaker, value, since)) if *speaker == id && *value == level => *since,
            _ => {
                self.level = Some((id, level, now.mono_ms));
                return;
            }
        };
        if now.mono_ms.saturating_sub(since) < place::numbers::LEVEL_SAVED_AFTER_MS || !self.core.sounding_at_speaker(now) {
            return;
        }
        let ids = self.ids.iter().find(|s| s.id == id).or(self.bound_ids.as_ref().filter(|s| s.id == id));
        let mut cfg = self.app.user_config.lock().unwrap();
        let mut changed = false;
        for key in std::iter::once(id.as_str()).chain(ids.and_then(|s| s.airplay.as_deref()).filter(|k| *k != id.as_str())) {
            if crate::airplay::discovery::is_instance_id(key) { continue; }
            let saved = cfg.speaker_settings.entry(key.to_owned()).or_default();
            if saved.level != Some(level) || saved.level_at.is_none_or(|at| seconds.saturating_sub(at) >= 60) {
                saved.level = Some(level);
                saved.level_at = Some(seconds);
                changed = true;
            }
        }
        if changed {
            cfg.save();
            drop(cfg);
            // Keep the rules' shared starting level current when the change
            // came from Windows or the speaker instead of a panel command.
            let cmd = Command::SetVolume { owner: crate::model::command::VolumeOwner::Speaker(id), level };
            let (_, actions) = self.core.command(Surface::Panel, &cmd, w, now);
            self.execute(actions);
        }
    }

    fn session_events(&mut self, now: Clock) -> Vec<Event> {
        let app = &self.app;
        // An event on another session's subscription (the speaker played
        // before a switch) is that session's, not the bound one's.
        let of = |bound: Option<&String>, change: Option<(Option<String>, crate::gena::TransportChange)>| {
            change.filter(|(sid, _)| sid.as_ref().is_none_or(|sid| Some(sid) == bound)).map(|(_, c)| c)
        };
        let change = app.take_transport_change();
        let groups = app.take_topology();
        if of(app.bound_transport_sid().as_ref(), change.clone()).as_ref().and_then(|c| c.state.as_deref()).is_some_and(|s| s.eq_ignore_ascii_case("TRANSITIONING")) {
            app.delay.catch_up().speaker_rebuffered();
        }
        let mut events = Vec::new();
        let Some(place) = self.core.connected_speaker().cloned() else { return events };
        // A room of the place's group answered: the place follows the
        // sound there, or what the room that played said meanwhile counts,
        // while that room is still the place.
        if let Some((from, answer)) = self.followed().filter(|(from, _)| *from == place) {
            match answer {
                Ok(to) => {
                    let to = self.speaker_of(&to);
                    events.push(Event::Speaker { id: from, signal: SpeakerSignal::MovedTo { to } });
                    return events;
                }
                Err(said) => events.extend(said.into_iter().map(|signal| Event::Speaker { id: from.clone(), signal })),
            }
        }
        let app = &self.app;
        let (id, number, dead, send_failed, ended, fault, upnp, transport) = {
            let guard = app.session.lock().unwrap();
            let Some(s) = guard.as_ref() else { return events };
            let id = s.stable_id();
            let number = app.session_number();
            if self.speaker_of(&id) != place || self.parked.as_ref().is_some_and(|p| p.number == number) {
                return events;
            }
            let upnp = match s {
                ActiveSession::Upnp(r) => Some((
                    r.stream_given_at,
                    r.played_at,
                    r.renderer.udn.clone(),
                    driver::upnp_info(s),
                    // The rooms it played to when it connected: a change
                    // after that is news even when the room's first event
                    // came before the session was bound.
                    r.renderer.zone_name.clone().map(|room| std::iter::once(room).chain(r.renderer.group_members.iter().cloned()).collect::<Vec<_>>()),
                    r.renderer.group_member_ids.iter().map(|m| m.trim_start_matches("uuid:").to_string()).collect::<Vec<_>>(),
                )),
                _ => None,
            };
            let transport = match s {
                ActiveSession::Upnp(r) => r.transport.as_ref().and_then(|t| t.sid()),
                _ => None,
            };
            let dead = s.is_dead();
            let fault = match s { ActiveSession::AirPlay2(a) => a.fault(), _ => None };
            let send_failed = dead && match s {
                ActiveSession::AirPlay(s) => s.send_failed(),
                _ => fault.as_ref().is_some_and(|f| f.code == "media_send_timeout"),
            };
            (id, number, dead, send_failed, s.ended_by_speaker(), fault, upnp, transport)
        };
        let change = of(transport.as_ref(), change);
        // What an AirPlay session showed of its way of sending goes into
        // the speaker's record first: the reconnect after a refused anchor
        // then goes straight to the realtime stream.
        app.learn_from_airplay_session();
        app.watch_airplay_loss(number, &id, std::time::Instant::now());
        if self.session.number != number {
            self.session = SessionWatch { number, ..Default::default() };
        }
        let reconnecting = matches!(app.delay_status_of(&id).progress, Progress::Reconnecting { .. });
        let mut say = |signal| events.push(Event::Speaker { id: place.clone(), signal });
        if dead && !self.session.dead && !reconnecting {
            self.session.dead = true;
            // A pair's first sounding slot could arrive before the next
            // player poll. Its retired media session needs a new connection
            // even if the engine still believes all players are quiet.
            let (signal, cut_out) = ended_signal(ended.as_deref(), fault.as_ref(), send_failed);
            if cut_out {
                app.note_cut_out(&id);
            }
            say(signal);
        }
        let Some((given_at, played_at, uuid, ours, connected_group, members)) = upnp else { return events };
        if self.session.fetch.as_ref().is_none_or(|u| u.given_at != given_at) {
            self.session.fetch = Some(UpnpFetch {
                given_at,
                played_ms: now.mono_ms.saturating_sub(played_at.elapsed().as_millis() as u64),
                seen_ms: None,
                reported: false,
                state: None,
                uri: None,
                group: connected_group,
                members,
                asked: Vec::new(),
                pending_stop: None,
                following: None,
            });
        }
        let u = self.session.fetch.as_mut().expect("the bound UPnP stream");
        let mut signal = change.and_then(|mut change| {
            if let Some(state) = &change.state {
                u.state = Some(state.to_ascii_uppercase());
            }
            if let Some(uri) = &change.uri {
                u.uri = Some(uri.clone());
            } else {
                change.uri.clone_from(&u.uri);
            }
            ours.and_then(|ours| signals::upnp_transport(&change, &ours))
        });
        if u.state.as_deref() == Some("TRANSITIONING")
            || signal.as_ref().is_some_and(|s| *s != SpeakerSignal::StoppedAtSpeaker)
        {
            u.pending_stop = None;
        }
        // Prefer the room's event if the independent read finished in the same look.
        let groups = groups.or_else(|| u.pending_stop.as_mut()?.groups(app, number, now));
        let room = groups.as_ref().zip(uuid.as_deref()).and_then(|(groups, uuid)| {
            signals::sonos_group(groups, uuid, u.group.as_deref().unwrap_or_default())
        });
        if room.is_some() && u.pending_stop.take().is_some() {
            signal = Some(SpeakerSignal::StoppedAtSpeaker);
        }
        // The rooms it played with go on under one of them: does this PC's
        // stream play on there? That room is asked, once.
        let leader = match (&groups, &uuid) {
            (Some(groups), Some(uuid)) if u.following.is_none() => {
                signals::new_leader(groups, uuid, &u.members).filter(|l| !u.asked.contains(l))
            }
            _ => None,
        };
        if let (Some(leader), Some(groups)) = (leader, &groups) {
            u.asked.push(leader.clone());
            let (tell, answer) = std::sync::mpsc::channel();
            let (app, groups) = (Arc::clone(app), groups.clone());
            let asking = std::thread::Builder::new()
                .name("stream-to-speaker-sonos-follow".into())
                .spawn(move || {
                    let _ = tell.send(app.follow_sound_to(number, &leader, &groups));
                });
            if asking.is_ok() {
                u.following = Some(Following { from: place.clone(), answer, held: Vec::new(), otherwise: None });
            }
        }
        if let Some(signal) = signal {
            if let Some(f) = &mut u.following {
                f.held.push(signal);
            } else if signal == SpeakerSignal::StoppedAtSpeaker && room.is_none() && !u.members.is_empty() {
                u.pending_stop.get_or_insert_with(PendingStop::default);
            } else {
                say(signal);
            }
        }
        if let (Some(groups), Some(uuid)) = (groups, uuid) {
            match room {
                Some(signals::SonosRoom::TakenInto { with }) => match u.following.as_mut() {
                    Some(f) => f.otherwise = Some(SpeakerSignal::GroupedInto { with }),
                    None => say(SpeakerSignal::GroupedInto { with }),
                },
                Some(signals::SonosRoom::Leads { members, joined }) => {
                    if u.group.replace(members).is_some() {
                        for room in joined {
                            say(SpeakerSignal::JoinedGroup { room });
                        }
                    }
                }
                None => {}
            }
            // The rooms it leads now are those it plays with.
            let unit = uuid.trim_start_matches("uuid:");
            if let Some(g) = groups.iter().find(|g| g.coordinator_uuid == unit) {
                u.members = g.members.iter().filter(|m| m.uuid != unit && !m.invisible).map(|m| m.uuid.clone()).collect();
            }
        }
        if app.session_has_reader(&id) {
            u.seen_ms = Some(now.mono_ms);
            u.reported = false;
        } else if !u.reported
            && !reconnecting
            && u.following.is_none()
            && !matches!(u.state.as_deref(), Some("STOPPED" | "PAUSED_PLAYBACK" | "NO_MEDIA_PRESENT"))
        {
            let (since, wait) =
                u.seen_ms.map_or((u.played_ms, driver::UPNP_NOT_TAKING_AFTER), |ms| (ms, driver::UPNP_GONE_AFTER));
            if now.mono_ms.saturating_sub(since) >= wait.as_millis() as u64 {
                app.note_cut_out(&id);
                u.reported = true;
                say(SpeakerSignal::NotResponding);
            }
        }
        events
    }
}

impl PlaceDriver {
    /// The answer of a room asked whether the sound goes on there, once it
    /// came, with the place whose room played: the id of the room the
    /// session moved to, or else what the room that played said meanwhile.
    fn followed(&mut self) -> Option<(SpeakerId, Result<String, Vec<SpeakerSignal>>)> {
        let u = self.session.fetch.as_mut()?;
        let moved = match u.following.as_ref()?.answer.try_recv() {
            Ok(moved) => moved,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        let f = u.following.take()?;
        Some((f.from, match moved {
            Some(to) => Ok(to),
            None => Err(f.held.into_iter().chain(f.otherwise).collect()),
        }))
    }
}

/// The engine transition and whether this interruption counts toward a delay offer.
fn ended_signal(ended: Option<&str>, fault: Option<&crate::airplay::ap2_health::Ap2Fault>, send_failed: bool) -> (SpeakerSignal, bool) {
    use crate::airplay::ap2_realtime::{PAIR_IDLE_RESUME, PTP_FOLLOW_RECEIVER};
    match ended {
        Some(crate::app::ENDED_WHILE_REACHABLE) => (SpeakerSignal::EndedStream { reachable: true }, false),
        Some("another_server") => (SpeakerSignal::PlayingElse { who: None }, false),
        Some("user_request") => (SpeakerSignal::StoppedAtSpeaker, false),
        Some(_) => (SpeakerSignal::EndedStream { reachable: false }, true),
        None => match fault.map(|f| f.code) {
            Some("authentication_failed") if fault.is_some_and(|f| !f.retryable) => (SpeakerSignal::AsksSecret(Secret::Code), false),
            Some(PTP_FOLLOW_RECEIVER) => (SpeakerSignal::FollowAirPlayClock, false),
            Some(PAIR_IDLE_RESUME) => (SpeakerSignal::AirPlaySendFailed, false),
            _ if send_failed => (SpeakerSignal::AirPlaySendFailed, true),
            _ => (SpeakerSignal::NotResponding, true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::ap2_health::{Ap2Fault, FaultChannel};

    #[test]
    fn retired_pair_media_uses_the_reconnect_schedule_even_while_players_seem_quiet() {
        let fault = Ap2Fault::new(crate::airplay::ap2_realtime::PAIR_IDLE_RESUME, FaultChannel::Media, true, "resumed");
        assert_eq!(ended_signal(None, Some(&fault), false), (SpeakerSignal::AirPlaySendFailed, false));
        assert_eq!(ended_signal(None, None, true), (SpeakerSignal::AirPlaySendFailed, true));
    }

    #[test]
    fn following_the_receiver_is_a_connection_change_without_a_cut_out() {
        let fault = Ap2Fault::new(crate::airplay::ap2_realtime::PTP_FOLLOW_RECEIVER, FaultChannel::Control, true, "PTP grandmaster changed");
        assert_eq!(ended_signal(None, Some(&fault), false), (SpeakerSignal::FollowAirPlayClock, false));
    }

    #[test]
    fn only_refused_authentication_asks_for_a_code() {
        for (code, channel, signal) in [
            ("authentication_failed", FaultChannel::Feedback, SpeakerSignal::AsksSecret(Secret::Code)),
            ("anchor_failed", FaultChannel::Media, SpeakerSignal::NotResponding),
        ] {
            let fault = Ap2Fault::new(code, channel, false, "session ended");
            assert_eq!(ended_signal(None, Some(&fault), false).0, signal);
        }
    }
}
