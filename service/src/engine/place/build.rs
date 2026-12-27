//! The situation every surface shows, from the core's state and what the
//! engine observes.

use super::*;
use crate::model::situation::{Doing, Picking, Popups, RowState, Situation, SpeakerNow, Spot, Standing};
use crate::model::situation::{FirstRunStep, PickWhy};

impl Core {
    /// Where the sound is and why, at `now`.
    pub fn situation(&self, w: &World, now: Clock) -> Situation {
        let pc_output = self.pc_target(w);
        let spot = match &self.place {
            Some(k) if !self.device_missing => Spot::Speaker(k.clone()),
            _ => Spot::ThisPc(pc_output.clone()),
        };
        // *Playing* follows the sound at once; on a speaker only while the
        // speaker is connected, since what arrives before isn't heard there.
        let input_active = self.input_active(now);
        let doing = match &spot {
            Spot::ThisPc(None) => Doing::NothingToPlayOn,
            Spot::ThisPc(Some(id)) if self.pass.as_ref() == Some(id)
                && self.pass_failure.as_ref().is_some_and(|f| now.mono_ms >= f.visible_at) => Doing::OutputWontPlay,
            Spot::Speaker(_) => match self.stream {
                Stream::Trying(_) => Doing::Trying,
                Stream::Connecting { .. } | Stream::WaitNet { .. } => Doing::Connecting,
                Stream::On { .. } if input_active => Doing::Playing,
                _ => Doing::NothingPlaying,
            },
            Spot::ThisPc(Some(id)) if self.detector.active_on(&OutputRef::Pc(id.clone()), now.mono_ms) => Doing::Playing,
            _ => Doing::NothingPlaying,
        };
        let away = match (&spot, &self.stream) {
            (Spot::Speaker(k), Stream::Off | Stream::ShortWait { .. } | Stream::ShortOnPc { .. })
                if doing == Doing::NothingPlaying =>
            {
                self.known_away(k, w, now)
            }
            (Spot::Speaker(k), Stream::OnPc) => self.known_away(k, w, now),
            // Music Assistant's server left and the rules haven't heard of
            // it yet.
            (Spot::Speaker(k), Stream::On { .. }) if doing == Doing::NothingPlaying && k.is_music_assistant() => {
                self.known_away(k, w, now)
            }
            _ => None,
        };
        let note = self.note_now(w, now).map(|(note, _)| note);
        // The badge: sound isn't heard where it should be, or the app moved
        // it for a failure that still stands. A closed note changes neither.
        let unheard = self.implied_note(w, now).is_some_and(|n| n.ahead == Some(Ahead::Connecting));
        let mut standing = self.standing(w, now);
        if let Spot::ThisPc(Some(selected)) = &spot {
            if doing == Doing::NothingPlaying {
                if let Some(other) = w.outputs.iter().find(|o| &o.id != selected && self.detector.active_on(&OutputRef::Pc(o.id.clone()), now.mono_ms)) {
                    standing.push(Standing::SoundOnOutput(other.id.clone()));
                }
            }
        }
        let silent = standing.iter().any(|s| matches!(s, Standing::CantReadSound { .. }));
        let amber = unheard || silent || self.note.as_ref().is_some_and(|n| n.note.shows() && n.note.failure());
        let picking = self.switch.as_ref().map(|s| Picking {
            speaker: s.speaker.clone(),
            way: s.way,
            by: s.by,
            from: s.who.from,
            can_cancel: self.cancel_while_connecting,
        });
        let speakers = w
            .speakers
            .iter()
            .map(|s| SpeakerNow {
                can_chime: s.can_chime,
                id: s.id.clone(),
                state: self.row_state(s, now),
                way: self.way_for(&s.id, None, w),
                is_place: spot == Spot::Speaker(s.id.clone()),
            })
            .collect();
        let shown = |c: &Confirming| Shown { seq: c.seq, what: c.what.clone(), since_ms: c.since_ms };
        let confirm_in_panel = self.confirm.as_ref().filter(|c| !c.by_clock).map(shown);
        let mut popups = if self.panel_open {
            Popups::default()
        } else {
            Popups {
                missed: None,
                popup: self.popup.as_ref().filter(|(_, timer)| !matches!(timer, popups::Timer::Waiting)).map(|(p, _)| p.clone()),
                confirmation: self
                    .confirm
                    .as_ref()
                    .filter(|c| c.by_clock)
                    .map(shown),
            }
        };
        popups.missed.clone_from(&self.missed_popup);
        let first_run = match &self.first_run {
            FirstRun::Off => None,
            FirstRun::One => Some(FirstRunStep::One),
            FirstRun::Two { speaker: k, level } => {
                let limit = self.speaker_world(k, w).and_then(|s| s.max_level).unwrap_or(100);
                Some(FirstRunStep::Two { speaker: k.clone(), level: level.map(|v| v.min(limit)), limit })
            }
            FirstRun::Three(k) => Some(FirstRunStep::Three { speaker: k.clone() }),
        };
        let heard_at_welcome = matches!(&self.first_run, FirstRun::Three(k) if self.welcome_heard.as_ref() == Some(k));
        let disconnect_to_speakers = self.headphones.as_ref().is_some_and(|h| {
            if self.after_headphones != AfterHeadphones::StayOnThisPc { return false; }
            let remaining = w.outputs.iter().filter(|o| o.id != h.output);
            outputs::preferred_output(&self.last_outputs, remaining)
                .is_some_and(|o| o.kind == crate::model::facts::OutputKind::Speakers)
        });
        Situation {
            disconnect_to_speakers,
            only_some_apps: w.settings.only_some_apps,
            spot,
            pc_output,
            away,
            doing,
            input_active,
            amber,
            note,
            picking,
            pick_failed: self.pick_failed.as_ref().map(|(p, _)| p.clone()),
            standing,
            speakers,
            confirm_in_panel,
            confirm_under_routing: self.confirm.as_ref().and_then(|c| c.routing),
            popups,
            window_close_explained: self.window_close_explained,
            first_run,
            heard_at_welcome,
            welcome_waits: self.welcome_waits(),
        }
    }

    /// Sound started, the place's speaker isn't playing it yet, and what
    /// keeps it has lasted long enough to be said: the speaker was asked
    /// and hasn't answered anything since, or the try still waits for this
    /// PC's network. A speaker that answered is getting ready: nothing is
    /// wrong with it yet.
    pub(super) fn slow_start(&self, now: Clock) -> Option<Away> {
        let (since_ms, why) = match &self.stream {
            Stream::Connecting { asked_ms, .. } => {
                let k = self.place.as_ref()?;
                let answered = self.recs.get(k).and_then(|r| r.answered_ms).is_some_and(|t| t >= *asked_ms);
                if answered {
                    return None;
                }
                (*asked_ms, Away::NotResponding)
            }
            Stream::WaitNet { since_ms, .. } => (*since_ms, Away::NoNetwork),
            _ => return None,
        };
        (now.mono_ms.saturating_sub(since_ms) >= SLOW_CONNECT_NOTE_MS).then_some(why)
    }

    /// The note that follows from the state alone, where one does. While a
    /// speaker is the place and can't play, it may still be connecting, or
    /// waiting for sound to start. While This PC is the place: headphones took the sound from a
    /// speaker and are still connected.
    pub(super) fn implied_note(&self, w: &World, now: Clock) -> Option<Note> {
        let ahead = |cause: Cause, at: Option<LocalTime>, ahead: Ahead| Note { cause, at, available_again: false, ahead: Some(ahead) };
        match &self.place {
            Some(k) if !self.device_missing => {
                if let Stream::Trying(t) = &self.stream {
                    return Some(ahead(t.cause.clone(), Some(t.at), Ahead::Connecting));
                }
                if let Some(why) = self.slow_start(now) {
                    let cause = Cause::NotRespondingAtStart { speaker: k.clone(), why };
                    return Some(ahead(cause, None, Ahead::Connecting));
                }
                if matches!(self.stream, Stream::Off | Stream::ShortWait { .. } | Stream::ShortOnPc { .. }) {
                    // The cause the move will have; its moment is still to
                    // come.
                    let (cause, _) = self.known_cant_play(k, w, now)?;
                    return Some(ahead(cause, None, Ahead::WhenSoundStarts));
                }
                None
            }
            Some(_) => None,
            None => {
                let h = self.headphones.as_ref()?;
                let cause = Cause::HeadphonesConnected { before: h.before.clone(), name: h.name.clone() };
                Some(Note { cause, at: None, available_again: false, ahead: None })
            }
        }
    }

    /// The one note to show now, and where it comes from. What is about to
    /// happen in seconds comes first, then the answer to a switch a person
    /// just made, then the kept note about a move the app made, then
    /// whatever else the state implies.
    pub(super) fn note_now(&self, w: &World, now: Clock) -> Option<(Note, NoteFrom)> {
        let implied = self.implied_note(w, now).filter(|n| self.closed.as_ref() != Some(n));
        if let Some(n) = implied.as_ref().filter(|n| n.ahead == Some(Ahead::Connecting)) {
            return Some((n.clone(), NoteFrom::State));
        }
        if let Some((p, _)) = &self.pick_failed {
            if matches!(p.by, SwitchBy::Switch | SwitchBy::TryAgain) {
                let cause = Cause::DidntGetReady { speaker: p.speaker.clone(), why: p.why.clone() };
                return Some((Note { cause, at: None, available_again: false, ahead: None }, NoteFrom::FailedSwitch));
            }
        }
        if let Some(n) = self.note.as_ref().map(|n| n.note.clone()).filter(Note::shows) {
            return Some((n, NoteFrom::Kept));
        }
        implied.map(|n| (n, NoteFrom::State))
    }

    fn standing(&self, w: &World, now: Clock) -> Vec<Standing> {
        let mut standing = Vec::new();
        if self.no_speaker_chosen { standing.push(Standing::NoSpeakerChosen); }
        if self.device_missing {
            standing.push(Standing::OutputMissing);
        }
        // The note about it says to choose the app's output device in
        // Windows: only while Windows has that device.
        if let Some(k) = self.windows_refused.as_ref().filter(|_| !self.device_missing) {
            standing.push(Standing::WindowsDidntSwitch { speaker: k.clone() });
        }
        if let (Some(k), false) = (&self.place, self.device_missing) {
            if w.settings.only_some_apps {
                if w.playback_on_pc() {
                    let apps = self.detector.apps_on(&OutputRef::Ours, now.mono_ms).iter().map(|app| app.as_str().to_owned()).collect();
                    standing.push(Standing::OnlySomeApps { none_playing: !self.detector.audible_on(&OutputRef::Ours), apps });
                }
            } else {
                for output in &w.outputs {
                    let at = OutputRef::Pc(output.id.clone());
                    if self.detector.real_on(&at, now.mono_ms) {
                        for app in self.detector.apps_on(&at, now.mono_ms) {
                            if !app.as_str().is_empty() {
                                standing.push(Standing::AppElsewhere { app: app.as_str().into(), output: output.id.clone() });
                            }
                        }
                    }
                }
            }
            if k.is_music_assistant() && matches!(self.stream, Stream::On { .. }) {
                // Its server connects to the app, so the app can be sending
                // with no server there. Outside the minute after a wake or
                // a start that is said, as on its row. Where a missing
                // server makes it a speaker that is away, `away` says it.
                let connected = self.speaker_world(k, w).is_some_and(|s| s.found);
                if !connected && !self.needs_server() && !self.in_grace(now) {
                    standing.push(Standing::MusicAssistantNotConnected);
                } else if (connected || !self.needs_server()) && !w.music_assistant_playing {
                    standing.push(Standing::MusicAssistantNotStarted);
                }
            }
            if self.paused_at_speaker && matches!(self.stream, Stream::On { .. }) {
                standing.push(Standing::PausedAtSpeaker { speaker: k.clone() });
            } else if let Some(player) = w.players.iter().find(|p| p.status == PlayerStatus::Paused && self.passed_pause.contains(&p.id)) {
                standing.push(Standing::PausedPlayer { speaker: k.clone(), app: player.name.clone().unwrap_or_else(|| player.app.as_str().into()) });
            }
            // What the app sends while it can't read this PC's sound is
            // silence.
            if w.sound_unreadable && matches!(self.stream, Stream::On { .. }) {
                standing.push(Standing::CantReadSound { speaker: k.clone() });
            }
        }
        if let Some(room) = &self.joined {
            standing.push(Standing::RoomJoined { room: room.clone() });
        }
        standing
    }

    /// The one state name a speaker's row shows.
    fn row_state(&self, s: &SpeakerWorld, now: Clock) -> RowState {
        if self.device_missing || self.recovery.repairing() {
            return RowState::RepairFirst;
        }
        let id = &s.id;
        let is_place = self.place.as_ref() == Some(id);
        let connecting = self.switch.as_ref().is_some_and(|x| &x.speaker == id)
            || (is_place && matches!(self.stream, Stream::Connecting { .. } | Stream::WaitNet { .. }));
        if self.chime.as_ref().is_some_and(|c| c.by == SwitchBy::FirstRun && &c.job.speaker == id) {
            return RowState::Connecting;
        }
        if connecting {
            // The place's speaker was asked when sound started and has been
            // silent long enough for the note to say so: its row says it too.
            let switching = self.switch.as_ref().is_some_and(|x| &x.speaker == id);
            if !switching && self.slow_start(now) == Some(Away::NotResponding) {
                return RowState::NotResponding;
            }
            return RowState::Connecting;
        }
        if let Some((found, of)) = s.pair_waiting {
            return RowState::PairWaiting { found, of };
        }
        if s.unsupported() {
            return RowState::CantPlay;
        }
        // The note says it can play again: its row loses its state name.
        let available = self.note.as_ref().is_some_and(|n| n.note.available_again && n.note.cause.speaker() == id);
        // Before the search is asked: what blocks the connection on this
        // PC keeps the search from finding the speaker, too.
        let blocked_here = self
            .recs
            .get(id)
            .is_some_and(|r| r.away == Some(Away::BlockedHere) || r.last_try == Some(PickWhy::BlockedHere));
        if blocked_here && !available {
            return RowState::BlockedHere;
        }
        if !s.found && !self.in_grace(now) {
            return RowState::NotFound;
        }
        if is_place && matches!(self.stream, Stream::Trying(_)) {
            return RowState::NotResponding;
        }
        let Some(r) = self.recs.get(id) else { return RowState::Plain };
        if !available && (r.away == Some(Away::NotResponding) || r.last_try == Some(PickWhy::NotResponding)) {
            return RowState::NotResponding;
        }
        if !available && (r.away == Some(Away::NotFound) || r.last_try == Some(PickWhy::NotFound)) {
            return RowState::NotFound;
        }
        if r.busy.is_some() || r.grouped.is_some() {
            return RowState::PlayingElse;
        }
        if r.may_be_in_use.is_some() {
            return RowState::MayBeInUse;
        }
        RowState::Plain
    }
}
