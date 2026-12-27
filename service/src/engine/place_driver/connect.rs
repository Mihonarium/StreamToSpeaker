//! One cancellable worker for each connection the core asks for.

use super::*;
use crate::app::{HeldStream, TakenOff, CODE_WINDOW_CLOSED, SUPERSEDED};
use crate::delay::{DelayChoice, Progress};
use crate::engine::{cancel, driver};

pub(super) struct Attempt {
    pub binding: Arc<cancel::Binding>,
    pub speaker: SpeakerId,
    pub resumes: bool,
    pub(super) realtime_start: bool,
    switching: bool,
    mixed_chime: Mutex<Option<u64>>,
}

impl PlaceDriver {
    pub(super) fn supersede(&mut self, gen: u64) {
        if let Some(speaker) = self.cancel_job(gen) {
            if self.core.connected_speaker() == Some(&speaker) {
                let _ = self.tx.send(PlaceInput::Released(speaker));
            }
        }
    }

    pub(super) fn cancel_job(&mut self, gen: u64) -> Option<SpeakerId> {
        let job = self.jobs.remove(&gen)?;
        let (released, thread) = self.app.release_job(&job.binding);
        self.wait_ended(job.speaker.clone(), gen, None);
        self.threads.extend(thread);
        if let Some(number) = job.mixed_chime.lock().unwrap().take() {
            self.app.stop_test_sound_on(number);
        }
        released.then(|| job.speaker.clone())
    }

    fn released_speaker(&self, id: &str, number: u64) -> SpeakerId {
        self.recent_bindings.iter().find(|(n, _)| *n == number)
            .map_or_else(|| self.speaker_of(id), |(_, speaker)| speaker.clone())
    }

    /// Connection `gen` to `speaker` ended (`None`: a newer choice took its
    /// place). Whoever waits for it is told once this turn is published.
    pub(super) fn wait_ended(&mut self, speaker: SpeakerId, gen: u64, ended: Option<Ended>) {
        if !self.waited.iter().any(|(_, known, _)| *known == gen) {
            self.waited.push((speaker, gen, ended));
        }
    }

    /// Tell whoever waits for a connection (a select call) how it ended,
    /// from what the engine made of it and has published as `view`: `Ok`
    /// once the speaker is the place every surface shows, with its volume
    /// control, so that their next command reaches it; else the reason the
    /// status names, in its words. What the connection itself said is in
    /// the log. `last`: the engine stops, and nobody is left waiting.
    pub(super) fn tell_waiting(&mut self, view: &crate::model::view::View, last: bool) {
        let reading_level = !last && self.app.reading_level_on_connect();
        for (speaker, gen, ended) in std::mem::take(&mut self.waited) {
            let result = match &ended {
                None => Err(SUPERSEDED.into()),
                Some(Ended::Ready) if !takes_the_next_command(view, &speaker, reading_level) => {
                    // Told on a later turn: the engine looks again by itself.
                    self.waited.push((speaker, gen, ended));
                    continue;
                }
                Some(ended) => waiting_result(view, &speaker, ended),
            };
            self.app.engine_connect_ended(speaker.as_str(), gen, result);
        }
    }

    pub(super) fn finished(&mut self, gen: u64, ended: Ended, released: Vec<(String, u64)>, superseded: bool) {
        let job = self.jobs.get(&gen);
        let ended = if job.is_some_and(|j| j.realtime_start) && ended == Ended::Refused {
            Ended::RealtimeFailed
        } else { ended };
        let failed_switch = ended != Ended::Ready && job.is_some_and(|job| job.switching);
        let target = job.map(|job| job.speaker.clone());
        let released: Vec<_> = released.into_iter().map(|(id, n)| self.released_speaker(&id, n)).collect();
        if let Some(speaker) = target.clone().filter(|_| superseded) {
            self.wait_ended(speaker, gen, None);
        }
        if target.is_some() {
            self.input(PlaceInput::Event(Event::Connected { gen, ended: ended.clone() }));
        }
        for speaker in released {
            if Some(&speaker) != target.as_ref() {
                self.input(PlaceInput::Released(speaker));
            } else if failed_switch {
                self.input(PlaceInput::WayFinished { speaker, ended: ended.clone() });
            }
        }
    }

    pub(super) fn connect(&mut self, job: Job) {
        let gen = job.gen;
        if job.purpose == Purpose::Chime {
            *self.app.hub.chime.lock().unwrap() = Some(crate::http_server::ChimeAttempt {
                samples: Default::default(),
                gen, speaker: job.speaker.clone(), evidence: crate::http_server::ChimeEvidence::Unknown, fetched: false,
                level: None, muted: None,
            });
        }
        let id = self.app_id(&job.speaker, job.way);
        let app = self.app.clone();
        let tx = self.tx.clone();
        let platform = self.platform.clone();
        let own = self.session_of(&job.speaker);
        let chime_here = own.as_ref().filter(|_| self.core.connected_speaker() == Some(&job.speaker)).map(|(_, n)| *n);
        let parked = self.parked.clone().filter(|p| p.speaker == job.speaker && job.purpose != Purpose::Chime);
        let answers = tx.clone();
        let mut binding = cancel::Binding::new(job.speaker.clone(), job.welcome_level, app.user_pick_count(), move || {
            let _ = answers.send(PlaceInput::Answered(gen));
        });
        let pairing = tx.clone();
        binding.pairing = Some(Box::new(move |asking| { let _ = pairing.send(PlaceInput::Pairing { gen, asking }); }));
        let binding = Arc::new(binding);
        let switching = matches!(job.purpose, Purpose::Way | Purpose::Switch | Purpose::TryAgain | Purpose::Resume);
        let attempt = Arc::new(Attempt { realtime_start: job.way == WayChoice::AirPlayShort && job.purpose != Purpose::Chime, binding, speaker: job.speaker.clone(), resumes: parked.is_some(), switching, mixed_chime: Mutex::new(None) });
        self.jobs.insert(gen, attempt.clone());
        let speaker = job.speaker.clone();
        self.app.engine_connect_started(speaker.as_str(), gen);
        let server_wait_ms =
            if speaker.is_music_assistant() { self.core.server_wait_ms(job.purpose, self.clock()) } else { None };
        let welcome_chime = self.core.welcome_chime(gen);
        let worker = Worker { app, target: id.clone(), job, own, chime_here, parked, attempt, server_wait_ms, welcome_chime };
        let spawned = std::thread::Builder::new().name("stream-to-speaker-connect".into()).spawn(move || {
            worker.run(&platform, tx);
        });
        match spawned {
            Ok(t) => self.threads.push(t),
            Err(e) => {
                warn!("couldn't start the connection to {id}: {e}");
                let _ = self.tx.send(PlaceInput::Event(Event::Connected { gen, ended: Ended::CouldntStart }));
            }
        }
    }
}

/// Whether `speaker`, whose connection got ready, takes a caller's next
/// command as `view` shows it. Not yet while it is the place and its level
/// is still being read as the session starts (`reading_level`): until the
/// answer is in there is no volume control, and a volume command would be
/// refused. A speaker that gives no level has none to wait for.
pub(super) fn takes_the_next_command(view: &crate::model::view::View, speaker: &SpeakerId, reading_level: bool) -> bool {
    !(reading_level && view.scene.situation.place_speaker() == Some(speaker) && view.scene.volume.place.is_none())
}

/// What a caller waiting for a connection to `speaker` is told when it
/// ended as `ended`: the reason as the note about it names it (*Kitchen
/// didn't respond*), never the connection's own error.
pub(super) fn waiting_result(view: &crate::model::view::View, speaker: &SpeakerId, ended: &Ended) -> Result<(), String> {
    match ended {
        Ended::Ready => Ok(()),
        Ended::Busy { who } => Err(crate::model::view::busy_reply(view.lang, &view.scene.speaker_name(speaker), who.as_deref())),
        ended => {
            let why = ended.why().expect("a connection that got ready is told above");
            Err(crate::model::notes::didnt_get_ready(&view.scene, speaker, &why).0)
        }
    }
}

struct Worker {
    app: Arc<App>,
    target: String,
    job: Job,
    own: Option<(String, u64)>,
    chime_here: Option<u64>,
    parked: Option<Arc<super::carry::Parked>>,
    attempt: Arc<Attempt>,
    /// For Music Assistant: how long to wait for its server before the
    /// connection ends as not found; `None` connects without one.
    server_wait_ms: Option<u64>,
    /// The welcome's test chime: once it plays, the speaker is asked for
    /// its own level and mute.
    welcome_chime: bool,
}

impl Worker {
    fn run(&self, platform: &Platform, tx: Sender<PlaceInput>) {
        let _scope = self.attempt.binding.enter();
        let (app, target, gen) = (&self.app, self.target.as_str(), self.job.gen);
        cancel::take_blocked_here();
        let connected = self.connect();
        // This PC refused a connection to the speaker, and no reply from
        // the speaker followed.
        let blocked_here = cancel::take_blocked_here();
        let (ended, result) = match connected {
            Ok(Ended::Ready) => (Ended::Ready, Ok(())),
            Ok(Ended::Busy { who }) => {
                let name = app.speaker_name(target).unwrap_or_else(|| target.to_string());
                let words = crate::model::view::busy_reply(crate::model::Lang::English, &name, who.as_deref());
                (Ended::Busy { who }, Err(words))
            }
            Ok(Ended::NotFound) if self.job.speaker.is_music_assistant() => {
                let ended = if platform.network.connections().is_empty() { Ended::NoNetwork } else { Ended::NotFound };
                (ended, Err("Music Assistant isn’t connected to this PC.".into()))
            }
            Ok(Ended::NotResponding) if blocked_here => {
                (Ended::BlockedHere, Err(format!("This PC blocked the connection to the speaker {target}.")))
            }
            Ok(ended) => (ended, Err(format!("The speaker {target} didn't respond."))),
            Err(msg) => {
                let password_rejected = self.attempt.binding.password_rejected.get().copied();
                (ended_by(app, platform, target, password_rejected, blocked_here, &msg), Err(msg))
            }
        };
        let cancelled = cancel::cancelled();
        if cancelled || matches!(ended, Ended::NotResponding | Ended::BlockedHere) {
            // A late delay reconnect still belongs to this attempt.
            if let Some(t) = app.release_job(&self.attempt.binding).1 {
                let _ = t.join();
            }
        }
        // Whoever waits for this connection is told by the engine, once it
        // has taken this ending in and published it (`tell_waiting`): the
        // connection's own words stay here, in the log.
        if let (false, Err(words)) = (cancelled, &result) {
            warn!("the connection to {target} ended: {words}");
        }
        let released = {
            // A delay reconnect checks cancellation and takes its session under this lock.
            let _session = app.session.lock().unwrap();
            std::mem::take(&mut *self.attempt.binding.released.lock().unwrap())
        };
        let _ = tx.send(PlaceInput::Connected { gen, ended, released, superseded: cancelled });
    }

    fn connect(&self) -> Result<Ended, String> {
        let (app, target, job, own) = (&self.app, self.target.as_str(), &self.job, &self.own);
        if cancel::cancelled() {
            return Err(SUPERSEDED.into());
        }
        if !job.in_window && app.is_airplay_newcomer(target) {
            info!("not connecting to {} by itself: it announces another speaker's identity", target);
            let name = app.speaker_name(target).unwrap_or_else(|| target.to_string());
            return Err(format!("To play to “{name}”, pick it in the Stream To Speaker window."));
        }
        if let Some(number) = self.chime_here.filter(|_| job.purpose == Purpose::Chime) {
            if let Some(level) = job.welcome_level {
                if job.speaker.is_music_assistant() { app.set_ma_level(level); }
                else { app.apply_speaker_level(u32::from(level), false); }
            }
            let mut mixed = self.attempt.mixed_chime.lock().unwrap();
            if cancel::cancelled() { return Err(SUPERSEDED.into()); }
            let realtime_choice = app.delay_status_of(target).choice != Some(DelayChoice::Steady);
            {
                let guard = app.session.lock().unwrap();
                if let Some(s) = guard.as_ref().filter(|_| app.session_number() == number) {
                    if let Some(probe) = s.evidence_probe() {
                        app.hub.chime_evidence(job.gen, crate::http_server::ChimeEvidence::AirPlay {
                            way: probe.read().way, ip: s.ip(), reached: s.reached(),
                            realtime_choice: realtime_choice && probe.read().way.stream == crate::airplay::record::Stream::Realtime,
                        });
                    }
                }
            }
            app.play_test_sound_on(number);
            *mixed = Some(number);
            return Ok(Ended::Ready);
        }
        if job.look_first {
            if let Some(who) = driver::busy(app, target) {
                return Ok(Ended::Busy { who });
            }
        }
        if cancel::cancelled() {
            return Err(SUPERSEDED.into());
        }
        if job.purpose == Purpose::Resume {
            if let Some((_, number)) = own.as_ref().filter(|(id, _)| id == target) {
                match app.play_held_stream(*number) {
                    HeldStream::Played => return Ok(Ended::Ready),
                    // Someone started something else there meanwhile: the
                    // button that plays the paused speaker again never takes
                    // it from them.
                    HeldStream::OtherSource { who } => return Ok(Ended::Busy { who }),
                    HeldStream::NotPlayed => {}
                }
            }
            // What follows connects again, which would replace whatever
            // plays there: it doesn't, whatever the switch rules say.
            if !job.look_first {
                if let Some(who) = driver::busy(app, target) {
                    return Ok(Ended::Busy { who });
                }
            }
            if cancel::cancelled() {
                return Err(SUPERSEDED.into());
            }
        }
        if job.purpose == Purpose::Chime {
            app.chime_beside(target, !job.look_first, job.welcome_level, job.in_window, job.gen, self.welcome_chime)?;
            return Ok(Ended::Ready);
        }
        // Before anything is taken off the speaker that plays now: without
        // its server Music Assistant can't play, and nothing changes.
        if let Some(wait_ms) = self.server_wait_ms {
            let end = Instant::now() + Duration::from_millis(wait_ms);
            while !server_connected(app) {
                if cancel::cancelled() {
                    return Err(SUPERSEDED.into());
                }
                if Instant::now() >= end {
                    return Ok(Ended::NotFound);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let stopped = if let Some(parked) = &self.parked {
            // A sound can start while Stop is still on its way.
            while parked.done.recv_timeout(Duration::from_millis(100)).is_err_and(|e| e.is_timeout()) {
                if cancel::cancelled() {
                    return Err(SUPERSEDED.into());
                }
            }
            if cancel::cancelled() {
                return Err(SUPERSEDED.into());
            }
            (parked.how.get() == Some(&Some(TakenOff::Stopped))).then_some(parked.number)
        } else {
            None
        };
        if job.way != WayChoice::Native {
            let choice = if job.way == WayChoice::AirPlayShort { DelayChoice::Short } else { DelayChoice::Steady };
            let status = app.delay_status_of(target);
            if let Some(before) = status.choice {
                app.set_delay_choice(target, choice).map_err(|why| {
                    if let Some(view) = app.engine_view() {
                        return crate::model::view::refusal_text(view.lang, &driver::refusal(why, &job.speaker), &view);
                    }
                    let name = app.speaker_name(target).unwrap_or_else(|| target.to_owned());
                    format!("Can't change {name}'s delay now.")
                })?;
                if before != choice && own.as_ref().is_some_and(|(id, _)| id == target) {
                    return wait_for_delay(app, target, &self.attempt.binding);
                }
            }
        }
        if let Some((_, number)) = own.as_ref().filter(|(id, _)| id != target) {
            if let Some(t) = app.release_number_then(Some(*number), true, Box::new(|| {}), Some(&self.attempt.binding)) {
                let _ = t.join();
            }
        }
        if cancel::cancelled() {
            return Err(SUPERSEDED.into());
        }
        // First run sets the chosen volume before it hands the speaker its stream.
        if let Some(number) = stopped.filter(|_| job.welcome_level.is_none()) {
            if app
                .session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.stable_id() == target && app.session_number() == number)
            {
                app.restart_upnp_stream_number(Some(number))?;
                return Ok(Ended::Ready);
            }
        }
        app.engine_connect(target, job.ask_for_secret, job.in_window)?;
        Ok(if self.attempt.binding.number.load(Ordering::Acquire) != 0 { Ended::Ready } else { Ended::NotResponding })
    }
}

/// Whether Music Assistant's server is connected to this PC.
pub(super) fn server_connected(app: &App) -> bool {
    matches!(app.sendspin_source_state(), Some(crate::sendspin::source::SourceState::Connected { .. }))
}

fn wait_for_delay(app: &App, id: &str, job: &cancel::Binding) -> Result<Ended, String> {
    let end = Instant::now() + Duration::from_secs(20);
    while !cancel::cancelled() && Instant::now() < end {
        if !matches!(app.delay_status_of(id).progress, Progress::WillReconnect | Progress::Reconnecting { .. }) {
            if app.session.lock().unwrap().as_ref().is_some_and(|s| {
                s.stable_id() == id && !s.is_dead() && app.session_number() == job.number.load(Ordering::Acquire)
            }) {
                return Ok(Ended::Ready);
            }
            if let Some(why) = job.delay_failure.get() { return Err(why.clone()); }
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(Ended::NotResponding)
}

/// How a connection that failed with `msg` ended. `blocked_here`: this PC
/// refused a connection to the speaker during it and the speaker didn't
/// answer afterwards (see [`cancel::connect_failed`]).
fn ended_by(
    app: &App,
    platform: &Platform,
    id: &str,
    password_rejected: Option<bool>,
    blocked_here: bool,
    msg: &str,
) -> Ended {
    if cancel::binding().is_some_and(|job| job.receiver_refusal.get().is_some_and(|reason| reason == msg)) {
        return Ended::ReceiverRefusal(msg.to_owned());
    }
    if platform.network.connections().is_empty() {
        return Ended::NoNetwork;
    }
    // Before the search is asked whether it still finds the speaker: what
    // blocks the connection keeps the search from finding it, too.
    if blocked_here {
        return Ended::BlockedHere;
    }
    if msg == CODE_WINDOW_CLOSED {
        return Ended::NeedsSecret(Secret::Code);
    }
    if let Some(rejected) = password_rejected {
        return if rejected { Ended::WrongSecret(Secret::Password) } else { Ended::NeedsSecret(Secret::Password) };
    }
    if crate::app::needs_the_person(msg) {
        return Ended::NeedsSecret(Secret::Code);
    }
    // The message names the speaker, and a word of its name isn't what
    // went wrong: "Busy Room was too slow to answer" is no busy speaker.
    let lower = without_names(msg, &[app.speaker_name(id), app.speaker_own_name(id)]);
    if lower.contains("is busy with another source") || lower.contains("is playing something else") {
        return Ended::Busy { who: None };
    }
    if lower.contains("no thread") {
        return Ended::CouldntStart;
    }
    if id != crate::sendspin_app::MA_OUTPUT_ID
        && !crate::engine::facts::speaker_list(app)
            .iter()
            .any(|s| s.id.as_str() == id && s.presence == crate::model::facts::Presence::Found)
    {
        return Ended::NotFound;
    }
    if ["timed out", "too slow", "connection refused", "unreachable", "no route", "10060", "10061",
        "closed the connection", "can't be reached", "didn't answer within", "no answer to"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return Ended::NotResponding;
    }
    Ended::Refused
}

/// `msg` in lower case without the speaker's names: each is cut out where
/// it stands by itself, and left where it is part of a longer word.
fn without_names(msg: &str, names: &[Option<String>]) -> String {
    let mut text = msg.to_lowercase();
    for name in names.iter().flatten() {
        let name = name.trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        let mut cut = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find(&name) {
            let end = at + name.len();
            let in_a_word = rest[..at].chars().next_back().is_some_and(char::is_alphanumeric)
                || rest[end..].chars().next().is_some_and(char::is_alphanumeric);
            cut.push_str(&rest[..at]);
            if in_a_word {
                cut.push_str(&name);
            }
            rest = &rest[end..];
        }
        cut.push_str(rest);
        text = cut;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever waits for a connection gets what the engine made of its
    /// ending, in the words the status has for it: for every way a
    /// connection ends.
    #[test]
    fn a_waiting_caller_is_answered_in_the_words_the_status_has_for_each_ending() {
        use crate::model::samples;
        let view = crate::model::view::view(samples::named("pc-plain"), None, false, 1);
        let kitchen = samples::kitchen();
        let said = |ended: Ended| waiting_result(&view, &kitchen, &ended);
        assert_eq!(said(Ended::Ready), Ok(()));
        for (ended, words) in [
            (Ended::NotResponding, "Kitchen didn’t respond"),
            (Ended::BlockedHere, "This PC blocked the connection to Kitchen"),
            (Ended::NotFound, "Kitchen can’t be found"),
            (Ended::NoNetwork, "This PC isn’t connected to a network"),
            (Ended::NeedsSecret(Secret::Code), "Kitchen needs its code"),
            (Ended::NeedsSecret(Secret::Password), "Kitchen needs its password"),
            (Ended::WrongSecret(Secret::Code), "That code didn’t work"),
            (Ended::WrongSecret(Secret::Password), "That password didn’t work"),
            (Ended::CouldntStart, "Kitchen couldn’t start playing"),
            (Ended::RealtimeFailed, "AirPlay · Real time couldn’t start on Kitchen"),
            (Ended::Refused, "Kitchen refused the connection"),
            (Ended::ReceiverRefusal("Kitchen is locked by its owner".into()), "Kitchen is locked by its owner"),
            (Ended::Busy { who: None }, "Kitchen is playing something else right now."),
        ] {
            // The words are the title of the note the status shows for it.
            if let Some(why) = ended.why().filter(|_| !matches!(ended, Ended::Busy { .. })) {
                assert_eq!(crate::model::notes::didnt_get_ready(&view.scene, &kitchen, &why).0, words, "{ended:?}");
            }
            assert_eq!(said(ended.clone()), Err(words.to_string()), "{ended:?}");
        }
        // Music Assistant isn't looked for: the app connects to it.
        let ma = SpeakerId::new(crate::sendspin_app::MA_OUTPUT_ID);
        assert_eq!(waiting_result(&view, &ma, &Ended::NotFound), Err("Music Assistant isn’t connected".to_string()));
    }

    /// A connection that got ready is success for its caller once the
    /// speaker's volume control is there, when its level is being read.
    #[test]
    fn ready_is_told_once_the_speaker_takes_the_next_command() {
        use crate::model::samples;
        let kitchen = samples::kitchen();
        let playing = crate::model::view::view(samples::named("kitchen-playing"), None, false, 1);
        assert!(playing.scene.volume.place.is_some() && playing.scene.situation.place_speaker() == Some(&kitchen));
        let mut scene = samples::named("kitchen-playing");
        scene.volume.place = None;
        let no_level_yet = crate::model::view::view(scene, None, false, 1);
        assert!(no_level_yet.panel.place.volume.is_none());
        let elsewhere = crate::model::view::view(samples::named("pc-plain"), None, false, 1);
        for (view, reading, told, what) in [
            (&playing, false, true, "the level is known"),
            (&playing, true, true, "the level is known, another read is under way"),
            (&no_level_yet, true, false, "the level is being read"),
            (&no_level_yet, false, true, "the speaker gives no level"),
            (&elsewhere, true, true, "the sound has moved on"),
            (&elsewhere, false, true, "the sound has moved on"),
        ] {
            assert_eq!(takes_the_next_command(view, &kitchen, reading), told, "{what}");
        }
    }

    #[test]
    fn a_word_in_the_speakers_name_isnt_read_as_what_went_wrong() {
        let app = App::for_tests();
        let windows = crate::platform::fake::FakePlatform::new();
        let id = app.add_manual_speaker(crate::manual_speakers::ManualKind::AirPlay, "Busy Room", "192.0.2.40", "7000").unwrap();
        let slow = "Busy Room was too slow to answer, so Stream To Speaker stopped trying after 12 seconds.";
        assert!(!matches!(ended_by(&app, &windows.platform(), &id, None, false, slow), Ended::Busy { .. }));
        // What the speaker is doing still counts.
        let plays = ended_by(&app, &windows.platform(), &id, None, false, "Busy Room is playing something else");
        assert_eq!(plays, Ended::Busy { who: None });
        let busy = ended_by(&app, &windows.platform(), &id, None, false, "Busy Room is busy with another source right now");
        assert_eq!(busy, Ended::Busy { who: None });
        // A name is cut out where it stands by itself, whatever its case.
        let names = [Some("Busy Room".to_string()), None, Some("TV".to_string())];
        assert_eq!(without_names("BUSY ROOM was too slow; restart Busy Room. TV, hdtv", &names), " was too slow; restart . , hdtv");
        assert_eq!(without_names("Den is busy", &[Some(" ".to_string())]), "den is busy");
    }

    #[test]
    fn a_sendspin_pairing_prompt_from_the_window_means_the_speaker_needs_its_code() {
        let app = App::for_tests();
        let windows = crate::platform::fake::FakePlatform::new();
        let ended = ended_by(&app, &windows.platform(), "sendspin:den", None, false, "Den needs to be paired once — follow the prompt.");
        assert_eq!(ended, Ended::NeedsSecret(Secret::Code));
    }

    #[test]
    fn a_connection_this_pc_refused_ends_as_blocked_here_whatever_the_words_say() {
        let app = App::for_tests();
        let windows = crate::platform::fake::FakePlatform::new();
        // The search doesn't find this speaker: what blocks the connection
        // keeps the search from finding it, too.
        let unlisted = "upnp:kitchen";
        for msg in [
            "Kitchen can't be reached. Check that it's switched on and connected to the same network as this PC.",
            "connecting AirPlay 2 RTSP to 192.0.2.40:7000: An attempt was made to access a socket in a way forbidden by its access permissions. (os error 10013)",
        ] {
            assert_eq!(ended_by(&app, &windows.platform(), unlisted, None, true, msg), Ended::BlockedHere, "{msg}");
            assert_eq!(ended_by(&app, &windows.platform(), unlisted, None, false, msg), Ended::NotFound, "{msg}");
        }
        // With no network connection at all, that is what is said.
        windows.connect_to(Vec::new());
        assert_eq!(ended_by(&app, &windows.platform(), unlisted, None, true, "can't be reached"), Ended::NoNetwork);
    }
}
