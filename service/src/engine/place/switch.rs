//! A person's switches: they try once, take effect when the speaker is
//! ready (and confirmed where the app asks first), and change nothing when
//! they don't get ready: until then the sound stays where it is (a change
//! of the way a speaker is reached can stop its sound while the other way
//! connects). A newer
//! switch, *Cancel*, a click on the row of the place, or headphones being
//! connected stops one still connecting or waiting; nothing else does. A
//! switch to a speaker that plays something else stops what plays there
//! without a question. Also the test chime and first run.

use super::*;
use crate::model::command::FirstRunAction;
use crate::model::situation::PickWhy;
use crate::model::state::Secret;

impl PickDeadline {
    fn new(way: WayChoice, now: Clock) -> Self {
        let budget = if way == WayChoice::Native { PICK_NATIVE_MS } else { PICK_AIRPLAY_MS };
        Self { until_ms: now.mono_ms + budget, awaiting_code: false }
    }

    fn expired_as(&self) -> Ended {
        if self.awaiting_code { Ended::NeedsSecret(Secret::Code) } else { Ended::NotResponding }
    }
}

impl Core {
    /// A person has made a newer choice than these observations.
    pub(super) fn retire_routing_observations(&mut self) {
        self.pending_default = None;
        self.pending_headphones = None;
        self.moves.clear();
        self.start_look = None;
    }

    /// A switch to speaker `k`. `take_over` when the person already
    /// answered that it may stop what plays there. `windows_prev` is the
    /// output Windows was on, for a switch made in Windows' list.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn switch_request(
        &mut self,
        k: SpeakerId,
        way: Option<WayChoice>,
        by: SwitchBy,
        who: Asker,
        take_over: bool,
        w: &World,
        now: Clock,
        out: &mut Vec<Do>,
    ) -> Result<Effect, Refusal> {
        self.switch_request_from_list(k, way, by, who, take_over, None, w, now, out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn switch_request_from_list(
        &mut self,
        k: SpeakerId,
        way: Option<WayChoice>,
        by: SwitchBy,
        who: Asker,
        take_over: bool,
        windows_prev: Option<PcOutputId>,
        w: &World,
        now: Clock,
        out: &mut Vec<Do>,
    ) -> Result<Effect, Refusal> {
        if self.device_missing || self.recovery.repairing() {
            return Ok(Effect::Done);
        }
        if self.speaker_world(&k, w).is_some_and(SpeakerWorld::unsupported) {
            return Err(Refusal::ControlChanged);
        }
        let way = self.way_for(&k, way, w);
        if by != SwitchBy::TryAgain && self.place.as_ref() == Some(&k) && way == self.place_way(w) {
            let welcome = matches!(&self.first_run, FirstRun::Two { speaker, .. } if speaker == &k)
                && matches!(self.stream, Stream::On { .. });
            if welcome || by != SwitchBy::FirstRun {
                let retake = !w.settings.only_some_apps && w.default_output.is_some() && !w.playback_on(&OutputRef::Ours);
                let question = retake.then(|| self.screen_reader_confirm(&k, way, w)).flatten();
                if question.is_some() && who.from == SwitchFrom::Remote {
                    return Err(Refusal::OnlyFromWindow { speaker: k });
                }
                self.retire_routing_observations();
                self.cancel_switch(w, out);
                self.confirm = None;
                if welcome {
                    self.leave_first_run_step(out);
                    if let Some(level) = self.welcome_level(&k, w) {
                        self.set_welcome_level(&k, level, w, now, out);
                    }
                    self.first_run = FirstRun::Three(k);
                    self.first_run_done = true;
                    out.push(Do::Save);
                }
                if let Some(question) = question {
                    self.ask(question, by, who, windows_prev, w, now, out);
                } else if retake {
                    self.take_playback(None, w, out);
                }
                return Ok(Effect::Done);
            }
        }
        if self.speaker_world(&k, w).is_some_and(|s| s.only_from_window) && !who.in_window {
            return Err(Refusal::OnlyFromWindow { speaker: k });
        }
        let welcome_level = self.welcome_switch_level(&k, w);
        if let Some(s) = self.switch.as_mut().filter(|s| s.speaker == k && s.way == way) {
            // Already on its way. The person can accept the chime level now.
            if by == SwitchBy::FirstRun && welcome_level.is_some() { s.welcome_level = welcome_level; }
            self.retire_routing_observations();
            return Ok(Effect::Done);
        }
        let confirm = if take_over { None } else { self.needs_confirm(&k, way, w) };
        // A surface that can't ask is refused before anything changes.
        if confirm.is_some() && who.from == SwitchFrom::Remote {
            return Err(Refusal::OnlyFromWindow { speaker: k });
        }
        self.retire_routing_observations();
        self.cancel_switch(w, out);
        self.confirm = None;
        self.pick_failed = None;
        self.recovery.switched();
        self.no_speaker_chosen = false;
        if let Some(what) = confirm {
            self.ask(what, by, who, windows_prev.clone(), w, now, out);
            return Ok(Effect::Done);
        }
        // Where the app doesn't ask before it takes a busy speaker, it
        // doesn't look first either: the switch stops what plays there.
        let take_over = take_over || !self.ask_before_taking;
        self.start_switch(k, way, by, who, windows_prev, take_over, w, out);
        Ok(Effect::Done)
    }

    /// The switch started while selected apps could play without moving the screen reader.
    pub(super) fn ask_for_connecting_switch(&mut self, w: &World, out: &mut Vec<Do>) -> bool {
        let Some(s) = &self.switch else { return false };
        let Some(question) = self.screen_reader_confirm(&s.speaker, s.way, w) else { return false };
        let by = s.by;
        self.cancel_switch(w, out);
        self.ask(question, by, Asker::of(Surface::Settings), None, w, self.now, out).routing = Some(RoutingQuestion::StartSwitch);
        true
    }

    /// Whole-PC playback resumes on the speaker already chosen for individual apps.
    pub(super) fn take_playback_for_place(&mut self, speaker: SpeakerId, w: &World, out: &mut Vec<Do>) {
        self.cancel_switch(w, out);
        self.confirm = None;
        if w.default_output.is_none() || w.playback_on(&OutputRef::Ours) { return; }
        let way = self.place_way(w);
        if let Some(question) = self.screen_reader_confirm(&speaker, way, w) {
            self.ask(question, SwitchBy::Switch, Asker::of(Surface::Settings), None, w, self.now, out).routing = Some(RoutingQuestion::TakePlayback);
        } else {
            self.take_playback(None, w, out);
        }
    }

    fn take_playback(&mut self, before: Option<SpeakerId>, w: &World, out: &mut Vec<Do>) {
        self.revert = Some(before);
        self.win(WinTarget::OurDevice, w, out);
    }

    /// The confirmation a switch to `k` needs first: where the app asks
    /// before it takes a busy speaker, that question comes first.
    fn needs_confirm(&self, k: &SpeakerId, way: WayChoice, w: &World) -> Option<Confirm> {
        if self.ask_before_taking {
            let rec = self.recs.get(k);
            if let Some(who) = rec.and_then(|r| r.busy.clone()) {
                return Some(Confirm::Busy { speaker: k.clone(), way, who });
            }
            if rec.is_some_and(|r| r.may_be_in_use.is_some()) {
                return Some(Confirm::MayBeInUse { speaker: k.clone(), way });
            }
        }
        self.screen_reader_confirm(k, way, w)
    }

    fn screen_reader_confirm(&self, k: &SpeakerId, way: WayChoice, w: &World) -> Option<Confirm> {
        (w.screen_reader && !w.settings.only_some_apps && !self.screen_reader_answered.contains(k))
            .then(|| Confirm::ScreenReader { speaker: k.clone(), way })
    }

    /// Asks `what`: in the panel, or by the clock for the tray and Windows'
    /// list while the panel is closed (Windows goes back to the output it
    /// was on meanwhile).
    #[allow(clippy::too_many_arguments)]
    fn ask(
        &mut self,
        what: Confirm,
        by: SwitchBy,
        who: Asker,
        windows_prev: Option<PcOutputId>,
        w: &World,
        now: Clock,
        out: &mut Vec<Do>,
    ) -> &mut Confirming {
        if who.from == SwitchFrom::WindowsList {
            if let Some(prev) = windows_prev.clone().or_else(|| self.pc_target(w)) {
                self.win(WinTarget::Output(prev), w, out);
            }
        }
        let by_clock = matches!(who.from, SwitchFrom::Tray | SwitchFrom::WindowsList) && !self.panel_open;
        let seq = self.next_seq();
        self.confirm.insert(Confirming { what, by, who, windows_prev, by_clock, seq, since_ms: now.mono_ms, routing: None })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_switch(
        &mut self,
        k: SpeakerId,
        way: WayChoice,
        by: SwitchBy,
        who: Asker,
        windows_prev: Option<PcOutputId>,
        take_over: bool,
        w: &World,
        out: &mut Vec<Do>,
    ) {
        self.cancel_chime(out);
        if matches!(self.stream, Stream::WaitNet { .. } | Stream::Connecting { .. } | Stream::Trying(_)) {
            self.stream_off(out);
            self.stream = Stream::Released;
        }
        if self.popup.as_ref().is_some_and(|(p, _)| p.what.failure()) { self.popup = None; }
        let gen = self.next_gen();
        let purpose = match by {
            SwitchBy::Switch | SwitchBy::FirstRun => Purpose::Switch,
            SwitchBy::TryAgain if self.paused_at_speaker && self.place.as_ref() == Some(&k) => Purpose::Resume,
            SwitchBy::TryAgain => Purpose::TryAgain,
            SwitchBy::Way => Purpose::Way,
        };
        let welcome_level = self.welcome_switch_level(&k, w);
        self.rec(&k).last_try = None;
        out.push(Do::Connect(Job {
            gen,
            speaker: k.clone(),
            way,
            purpose,
            welcome_level,
            look_first: !take_over,
            in_window: who.in_window,
            ask_for_secret: who.in_window || who.tray_pick,
        }));
        self.switch = Some(Switching {
            gen, deadline: PickDeadline::new(way, self.now), resuming: purpose == Purpose::Resume,
            welcome_level, speaker: k, way, by, who, windows_prev,
        });
    }

    /// Ignore late or duplicate pairing reports, including ones for an earlier pick.
    pub(crate) fn pairing(&mut self, gen: u64, asking: bool, now: Clock) {
        let deadline = self.switch.as_mut().filter(|s| s.gen == gen).map(|s| &mut s.deadline)
            .or_else(|| self.chime.as_mut().filter(|c| c.job.gen == gen).map(|c| &mut c.deadline));
        if let Some(d) = deadline.filter(|d| now.mono_ms < d.until_ms && d.awaiting_code != asking) {
            d.awaiting_code = asking;
            d.until_ms = now.mono_ms + if asking { PICK_CODE_MS } else { PICK_AIRPLAY_MS };
        }
    }

    pub(super) fn expire_picks(&mut self, w: &World, now: Clock, out: &mut Vec<Do>) {
        if let Some(s) = self.switch.take_if(|s| now.mono_ms >= s.deadline.until_ms) {
            out.push(Do::Supersede(s.gen));
            let ended = s.deadline.expired_as();
            self.switch_ended(s, ended, w, now, out);
        }
        if let Some(c) = self.chime.take_if(|c| now.mono_ms >= c.deadline.until_ms) {
            out.push(Do::Supersede(c.job.gen));
            let ended = c.deadline.expired_as();
            self.chime_ended(c, ended, w, now, out);
        }
    }

    /// A person's switch to This PC (on `output`, or on This PC's output).
    /// The row of the place does nothing, but it stops a switch that is
    /// connecting or waiting.
    pub(super) fn switch_to_pc(&mut self, output: Option<PcOutputId>, w: &World, now: Clock, out: &mut Vec<Do>) -> Result<Effect, Refusal> {
        if self.place.is_some() && output.is_none() && self.pc_target(w).is_none() {
            return Err(Refusal::ControlChanged);
        }
        self.retire_routing_observations();
        self.supersede_switch(out);
        self.cancel_chime(out);
        self.confirm = None;
        let output_is_current = output.as_ref().is_none_or(|id| {
            output == self.pc_target(w) && (w.settings.only_some_apps || w.default_output.is_none() || w.playback_on(&OutputRef::Pc(id.clone())))
        });
        if self.place.is_none() && output_is_current && (output.is_some() || !w.uses_app_output() || w.settings.only_some_apps) {
            return Ok(Effect::Done);
        }
        let target = if let Some(id) = output {
            self.pc_choice = Some(id.clone());
            (!w.settings.only_some_apps && w.default_output.is_some()).then_some(WinTarget::Output(id))
        } else {
            self.win_pc(w)
        };
        match self.place.clone() {
            Some(k) if !self.device_missing => {
                if self.stream_connected() {
                    self.expect_default = target.clone();
                    out.push(Do::Silence { speaker: k, then: target });
                } else if let Some(t) = target {
                    self.win(t, w, out);
                }
                self.stream_off(out);
            }
            _ => {
                if let Some(t) = target {
                    self.win(t, w, out);
                }
            }
        }
        self.place = None;
        self.place_changed(now);
        out.push(Do::Save);
        Ok(Effect::Done)
    }

    /// A switch on its way stops (a newer switch took its place, or the
    /// person cancelled it); the sound stays where it is.
    pub(super) fn supersede_switch(&mut self, out: &mut Vec<Do>) -> Option<Switching> {
        let s = self.switch.take()?;
        out.push(Do::Supersede(s.gen));
        Some(s)
    }

    pub(super) fn cancel_switch(&mut self, w: &World, out: &mut Vec<Do>) {
        if let Some(s) = self.supersede_switch(out) {
            if s.who.from == SwitchFrom::WindowsList {
                if let Some(prev) = s.windows_prev.or_else(|| self.pc_target(w)) {
                    self.win(WinTarget::Output(prev), w, out);
                }
            }
        }
    }

    /// The answer to the confirmation that shows.
    pub(super) fn answer(&mut self, seq: u64, yes: bool, w: &World, now: Clock, out: &mut Vec<Do>) -> Result<Effect, Refusal> {
        let Some(c) = self.confirm.take_if(|c| c.seq == seq) else { return Err(Refusal::ControlChanged) };
        if !yes {
            if c.routing == Some(RoutingQuestion::TakePlayback) {
                out.push(Do::RestoreOnlySomeApps);
            }
            return Ok(Effect::Done);
        }
        if !matches!(c.what, Confirm::ChimeBusy { .. }) { self.retire_routing_observations(); }
        match c.what {
            Confirm::ChimeBusy { speaker, .. } => {
                self.start_chime(speaker, true, c.by, c.who, w, out);
            }
            Confirm::Busy { speaker, way, .. } | Confirm::MayBeInUse { speaker, way } => {
                if let Some(next) = self.screen_reader_confirm(&speaker, way, w) {
                    let seq = self.next_seq();
                    self.confirm = Some(Confirming { what: next, seq, since_ms: now.mono_ms, ..c });
                    return Ok(Effect::Done);
                }
                self.start_switch(speaker, way, c.by, c.who, c.windows_prev, true, w, out);
            }
            Confirm::ScreenReader { speaker, way } => {
                self.screen_reader_answered.insert(speaker.clone());
                out.push(Do::Save);
                let same_place = c.by == SwitchBy::Switch && self.place.as_ref() == Some(&speaker) && self.place_way(w) == way;
                if c.routing == Some(RoutingQuestion::TakePlayback) || same_place {
                    if self.place.as_ref() == Some(&speaker) && !self.device_missing {
                        self.take_playback(None, w, out);
                    }
                    return Ok(Effect::Done);
                }
                let take_over = !self.ask_before_taking
                    || self.recs.get(&speaker).is_some_and(|r| r.busy.is_some() || r.may_be_in_use.is_some());
                self.start_switch(speaker, way, c.by, c.who, c.windows_prev, take_over, w, out);
            }
        }
        Ok(Effect::Done)
    }

    /// *Play a test chime*: on that speaker only; a busy one asks first.
    /// That the person already answered counts only from the app's
    /// windows, where the question was asked; a surface that can't ask is
    /// refused where it would have to.
    pub(super) fn chime_request(
        &mut self,
        k: SpeakerId,
        confirmed: bool,
        by: SwitchBy,
        asker: Asker,
        w: &World,
        now: Clock,
        out: &mut Vec<Do>,
    ) -> Result<Effect, Refusal> {
        if self.speaker_world(&k, w).is_some_and(|s| s.only_from_window) && !asker.in_window {
            return Err(Refusal::OnlyFromWindow { speaker: k });
        }
        let confirmed = confirmed && asker.in_window;
        if by == SwitchBy::FirstRun {
            self.leave_first_run_step(out);
        }
        if !confirmed {
            if let Some(who) = self.recs.get(&k).and_then(|r| r.busy.clone()) {
                if asker.from == SwitchFrom::Remote {
                    return Err(Refusal::OnlyFromWindow { speaker: k });
                }
                if by == SwitchBy::FirstRun { self.first_run = FirstRun::One; }
                self.ask(Confirm::ChimeBusy { speaker: k, who }, by, asker, None, w, now, out);
                return Ok(Effect::Done);
            }
        }
        self.start_chime(k, confirmed, by, asker, w, out);
        Ok(Effect::Done)
    }

    pub(super) fn cancel_chime(&mut self, out: &mut Vec<Do>) {
        if let Some(chime) = self.chime.take() {
            out.push(Do::Supersede(chime.job.gen));
        }
    }

    fn start_chime(&mut self, k: SpeakerId, take_over: bool, by: SwitchBy, who: Asker, w: &World, out: &mut Vec<Do>) {
        self.cancel_chime(out);
        let welcome_level = if by == SwitchBy::FirstRun { self.welcome_level(&k, w) } else { None };
        let way = self.way_for(&k, None, w);
        let job = Job { gen: self.next_gen(), speaker: k, way, purpose: Purpose::Chime, welcome_level, look_first: !take_over, in_window: who.in_window, ask_for_secret: who.in_window };
        out.push(Do::Connect(job.clone()));
        self.chime = Some(Chiming { job, by, from: who.from, deadline: PickDeadline::new(way, self.now) });
    }

    /// The chime of connection `gen` is the welcome's test of a speaker.
    pub(crate) fn welcome_chime(&self, gen: u64) -> bool {
        self.chime.as_ref().is_some_and(|c| c.job.gen == gen && c.by == SwitchBy::FirstRun)
    }

    /// The level a switch to `k` starts at after first run's chime on it:
    /// the level chosen on the slider.
    fn welcome_switch_level(&self, k: &SpeakerId, w: &World) -> Option<u8> {
        matches!(&self.first_run, FirstRun::Two { speaker, level: Some(_), .. } if speaker == k)
            .then(|| self.welcome_level(k, w))
            .flatten()
    }

    /// The level the welcome's chime on `k` is played at, and the sound
    /// starts at after it: the one on the slider, once the person moved it
    /// or the app set it. The first chime comes before the slider, so
    /// nobody chose a level yet and the welcome orders none (`None`): the
    /// speaker starts as it does when it starts playing. One that reports
    /// its level keeps it, an AirPlay one too; only where the connection
    /// finds no level to read does it start at the app's level for it.
    pub(super) fn welcome_level(&self, k: &SpeakerId, w: &World) -> Option<u8> {
        let speaker = self.speaker_world(k, w)?;
        let level = match &self.first_run {
            FirstRun::Two { speaker, .. } if speaker == k && self.welcome_untouched => return None,
            FirstRun::Two { speaker, level, .. } if speaker == k => (*level)?,
            _ => return None,
        };
        Some(level.min(speaker.max_level.unwrap_or(100)))
    }

    /// The level the app gives a speaker whose level it doesn't know.
    fn first_level(&self, k: &SpeakerId) -> u8 {
        levels::start_level(true, None, self.levels.get(k).copied(), None, self.now.wall)
            .expect("an unreadable speaker has a starting level")
    }

    fn set_welcome_level(&mut self, k: &SpeakerId, level: u8, w: &World, now: Clock, out: &mut Vec<Do>) {
        let Some(speaker) = self.speaker_world(k, w) else { return };
        let level = level.min(speaker.max_level.unwrap_or(100));
        self.levels.insert(k.clone(), KeptLevel { level, at: now.wall });
        out.push(Do::SetLevel { speaker: k.clone(), level });
    }

    pub(super) fn first_run_failure(&self, p: &PickFailed) -> bool {
        match &self.first_run {
            FirstRun::One => p.by == SwitchBy::FirstRun,
            FirstRun::Two { speaker, .. } => speaker == &p.speaker,
            _ => false,
        }
    }

    fn leave_first_run_step(&mut self, out: &mut Vec<Do>) {
        if self.pick_failed.as_ref().is_some_and(|(p, _)| self.first_run_failure(p)) {
            self.pick_failed = None;
        }
        if self.chime.as_ref().is_some_and(|c| c.by == SwitchBy::FirstRun) {
            self.cancel_chime(out);
        }
        if self.confirm.as_ref().is_some_and(|c| c.by == SwitchBy::FirstRun) {
            self.confirm = None;
        }
    }

    /// An act in first run.
    pub(super) fn first_run_action(
        &mut self,
        act: FirstRunAction,
        who: Asker,
        w: &World,
        now: Clock,
        out: &mut Vec<Do>,
    ) -> Result<Effect, Refusal> {
        match act {
            FirstRunAction::Chime(k) => {
                if self.first_run == FirstRun::One {
                    self.no_speaker_chosen = false;
                    self.pick_failed = None;
                    self.welcome_heard = None;
                    if self.speaker_world(&k, w).is_some_and(|s| !s.can_chime) {
                        self.leave_first_run_step(out);
                        self.first_run = FirstRun::Two { level: None, speaker: k };
                        return Ok(Effect::Done);
                    }
                    return self.chime_request(k, false, SwitchBy::FirstRun, who, w, now, out);
                }
            }
            FirstRunAction::ChimeAgain => {
                if let FirstRun::Two { speaker: k, level: Some(_) } = self.first_run.clone() {
                    return self.chime_request(k, false, SwitchBy::FirstRun, who, w, now, out);
                }
            }
            FirstRunAction::ChimeVolume(value) => {
                if let FirstRun::Two { speaker: k, level: Some(_) } = self.first_run.clone() {
                    let limit = self.speaker_world(&k, w).and_then(|s| s.max_level).unwrap_or(100);
                    self.first_run = FirstRun::Two { speaker: k, level: Some(value.min(limit)) };
                    self.welcome_untouched = false;
                }
            }
            FirstRunAction::Heard | FirstRunAction::UseWithoutChecking => {
                if let FirstRun::Two { speaker: k, level } = self.first_run.clone() {
                    // Only *I heard it*, after a chime, is the person's word
                    // that the speaker plays what this PC sends.
                    self.welcome_heard = (act == FirstRunAction::Heard && level.is_some()).then(|| k.clone());
                    // *Volume on Kitchen* set the chime's level: the sound
                    // starts on Kitchen at it. Without a chime there is no
                    // slider, and the speaker keeps its own level.
                    self.leave_first_run_step(out);
                    return self.switch_request(k, None, SwitchBy::FirstRun, who, false, w, now, out);
                }
            }
            FirstRunAction::DidntHear => {}
            FirstRunAction::ChooseAnother => {
                if matches!(self.first_run, FirstRun::Two { .. }) {
                    self.leave_first_run_step(out);
                    self.cancel_switch(w, out);
                    self.first_run = FirstRun::One;
                }
            }
            FirstRunAction::Close | FirstRunAction::Done => {
                self.close_welcome(false, out);
                if act == FirstRunAction::Done {
                    self.first_run_done = true;
                    out.push(Do::Save);
                }
            }
            FirstRunAction::StartAtSignIn(on) => out.push(Do::StartAtSignIn(on)),
            FirstRunAction::ShowAgain => {
                self.leave_first_run_step(out);
                self.welcome_left = None;
                self.first_run = FirstRun::One;
                self.welcome_heard = None;
                self.first_run_done = false;
                out.push(Do::Save);
            }
        }
        Ok(Effect::Done)
    }

    /// The welcome ends until the next start. Where its window closed
    /// (`window`), a test chime nobody answered waits for the window to
    /// show again; a close chosen in the welcome leaves none.
    pub(super) fn close_welcome(&mut self, window: bool, out: &mut Vec<Do>) {
        let left = if window { self.unanswered_test() } else { None };
        self.leave_first_run_step(out);
        self.first_run = FirstRun::Off;
        self.welcome_left = left;
    }

    /// The welcome comes back for `left` when the window shows: not once
    /// the sound went somewhere else meanwhile.
    fn resumes(&self, left: &WelcomeLeft) -> bool {
        self.first_run == FirstRun::Off && !self.first_run_done && self.place == left.place && self.switch.is_none()
    }

    /// A test chime of the welcome waits for its window: see [`WelcomeLeft`].
    pub(super) fn welcome_waits(&self) -> bool {
        self.welcome_left.as_ref().is_some_and(|left| self.resumes(left))
    }

    /// The welcome's test chime that waits for the person: on its way or
    /// asked about, ended without playing, or played and not yet answered.
    fn unanswered_test(&self) -> Option<WelcomeLeft> {
        let failed = self.pick_failed.clone().filter(|(p, _)| self.first_run_failure(p));
        let waits = match &self.first_run {
            FirstRun::One => {
                failed.is_some()
                    || self.chime.as_ref().is_some_and(|c| c.by == SwitchBy::FirstRun)
                    || self.confirm.as_ref().is_some_and(|c| c.by == SwitchBy::FirstRun)
            }
            FirstRun::Two { level, .. } => level.is_some(),
            FirstRun::Off | FirstRun::Three(_) => false,
        };
        waits.then(|| WelcomeLeft { step: self.first_run.clone(), failed, place: self.place.clone() })
    }

    /// The window shows again. A test chime that closing the window left
    /// unanswered stays a test: the welcome is back where it stood, and
    /// its rows play the chime as they did. Not after the person chose
    /// where the sound plays meanwhile.
    pub(super) fn resume_welcome(&mut self, w: &World) {
        let Some(left) = self.welcome_left.take() else { return };
        if !self.resumes(&left) {
            return;
        }
        self.first_run = match left.step {
            FirstRun::Two { speaker, level } if self.speaker_world(&speaker, w).is_some() => FirstRun::Two { speaker, level },
            _ => FirstRun::One,
        };
        if self.pick_failed.is_none() && self.first_run == FirstRun::One {
            self.pick_failed = left.failed;
        }
    }

    /// A connection the core asked for ended.
    pub(super) fn connected(&mut self, gen: u64, ended: Ended, w: &World, now: Clock, out: &mut Vec<Do>) {
        if self.switch.as_ref().is_some_and(|s| s.gen == gen) {
            let s = self.switch.take().expect("checked");
            self.switch_ended(s, ended, w, now, out);
        } else if matches!(self.stream, Stream::Connecting { gen: g, .. } if g == gen) {
            self.place_connect_ended(ended, w, now, out);
        } else if matches!(&self.stream, Stream::Trying(t) if t.job == Some(gen)) {
            self.try_ended(ended, w, now, out);
        } else if self.chime.as_ref().is_some_and(|c| c.job.gen == gen) {
            let chime = self.chime.take().expect("checked");
            self.chime_ended(chime, ended, w, now, out);
        }
    }

    fn switch_ended(&mut self, s: Switching, ended: Ended, w: &World, now: Clock, out: &mut Vec<Do>) {
        if ended == Ended::Ready && self.this_pc_picked_meanwhile(w, now, out) {
            // Taking effect would move Windows off the output the person
            // picked while this connected: the connection is let go.
            out.push(Do::Silence { speaker: s.speaker, then: None });
            return;
        }
        let why = match ended {
            Ended::Ready if s.resuming && self.place.as_ref() == Some(&s.speaker) => {
                self.paused_at_speaker = false;
                self.stream = Stream::On { since_wall: now.wall };
                self.rec(&s.speaker).last_try = None;
                return;
            }
            Ended::Ready => return self.take_effect(s, w, now, out),
            // The paused speaker plays something else now: the app takes it
            // as the speaker's own word that it does.
            Ended::Busy { who } if s.resuming && self.place.as_ref() == Some(&s.speaker) => {
                return self.speaker_said(s.speaker, SpeakerSignal::PlayingElse { who }, w, now, out);
            }
            Ended::Busy { who } if self.ask_before_taking => {
                self.rec(&s.speaker).busy = Some(who.clone());
                if s.who.from != SwitchFrom::Remote {
                    let what = Confirm::Busy { speaker: s.speaker.clone(), way: s.way, who };
                    self.ask(what, s.by, s.who, s.windows_prev, w, now, out);
                }
                return;
            }
            Ended::Busy { who } => {
                // The switch didn't look first, so this is the speaker's own
                // answer: it didn't take this PC's sound.
                self.rec(&s.speaker).busy = Some(who);
                PickWhy::Refused
            }
            Ended::NotResponding => PickWhy::NotResponding,
            Ended::BlockedHere => PickWhy::BlockedHere,
            Ended::NotFound => PickWhy::NotFound,
            Ended::NoNetwork => PickWhy::NoNetwork,
            Ended::NeedsSecret(secret) => PickWhy::NeedsSecret(secret),
            Ended::WrongSecret(secret) => PickWhy::WrongSecret(secret),
            Ended::RealtimeFailed => PickWhy::RealtimeFailed,
            Ended::CouldntStart => PickWhy::CouldntStart,
            Ended::ReceiverRefusal(reason) => PickWhy::ReceiverRefusal(reason.clone()),
            Ended::Refused => PickWhy::Refused,
        };
        // Nothing changed: the sound is where it was, the note says that
        // the switch didn't get ready (a note that stood before it is back
        // afterwards), and the speaker's row says why.
        self.rec(&s.speaker).last_try = Some(why.clone());
        // A switch made outside the app's own window says so by the clock.
        if s.who.from != SwitchFrom::Window {
            self.raise_popup(Popup::DidntGetReady { speaker: s.speaker.clone(), why: why.clone() }, w, now);
        }
        if s.who.from == SwitchFrom::WindowsList {
            if let Some(prev) = s.windows_prev.clone().or_else(|| self.pc_target(w)) {
                self.win(WinTarget::Output(prev), w, out);
            }
        }
        let password_request = ((s.who.in_window || s.who.tray_pick) &&
            matches!(why, PickWhy::NeedsSecret(Secret::Password) | PickWhy::WrongSecret(Secret::Password))).then_some(s.gen);
        self.pick_failed = Some((PickFailed { password_request, speaker: s.speaker, why, by: s.by, from: s.who.from }, self.panel_open));
    }

    /// The switch takes effect: the speaker is the place.
    fn take_effect(&mut self, s: Switching, w: &World, now: Clock, out: &mut Vec<Do>) {
        let k = s.speaker.clone();
        let before = self.place.clone();
        let was_here = before.is_some() && !self.device_missing;
        if let Some(p) = before.clone().filter(|p| *p != k) {
            if was_here && self.stream_connected() {
                out.push(Do::Silence { speaker: p, then: None });
            }
        }
        if before.as_ref() != Some(&k) || s.by == SwitchBy::Way {
            self.stream_off(out);
        }
        if !w.settings.only_some_apps && (!was_here || !w.playback_on(&OutputRef::Ours)) {
            self.take_playback(if was_here { before } else { None }, w, out);
        }
        self.place = Some(k.clone());
        self.ways.insert(k.clone(), s.way);
        self.named = Some(k.clone());
        self.stream = Stream::On { since_wall: now.wall };
        {
            let rec = self.rec(&k);
            rec.may_be_in_use = None;
            rec.last_try = None;
            rec.away = None;
            rec.busy = None;
            rec.grouped = None;
            rec.answered_ms = Some(now.mono_ms);
        }
        self.listening.remove(&k);
        self.place_changed(now);
        if let Some(level) = s.welcome_level {
            self.set_welcome_level(&k, level, w, now, out);
        } else {
            self.start_level(&k, w, now, out);
        }
        if matches!(&self.first_run, FirstRun::Two { speaker, .. } if *speaker == k) {
            self.leave_first_run_step(out);
            self.first_run = FirstRun::Three(k);
            self.first_run_done = true;
        }
        out.push(Do::Save);
    }

    /// The sound at the place goes on at speaker `to`: the Sonos room that
    /// leads the rest of the place's group says it plays this PC's stream,
    /// after the place's own room left them or joined another group. The
    /// place follows the sound there; nothing is sent to either room, and
    /// the sound goes on as it was.
    pub(super) fn sound_moved(&mut self, to: SpeakerId, w: &World, now: Clock, out: &mut Vec<Do>) {
        let Some(from) = self.place.replace(to.clone()) else { return };
        if let Some(way) = self.ways.get(&from).copied() {
            self.ways.insert(to.clone(), way);
        }
        self.named = Some(to.clone());
        {
            let rec = self.rec(&to);
            rec.may_be_in_use = None;
            rec.last_try = None;
            rec.away = None;
            rec.busy = None;
            rec.grouped = None;
            rec.answered_ms = Some(now.mono_ms);
        }
        self.listening.remove(&to);
        self.place_changed(now);
        self.raise_popup(Popup::PlayingOn { speaker: to }, w, now);
        out.push(Do::Save);
    }

    fn chime_ended(&mut self, Chiming { job, by, from, .. }: Chiming, ended: Ended, w: &World, now: Clock, out: &mut Vec<Do>) {
        let k = job.speaker;
        let in_window = job.in_window;
        let why = match ended {
            Ended::Ready => {
                self.rec(&k).last_try = None;
                self.rec(&k).busy = None;
                if self.first_run == FirstRun::One && by == SwitchBy::FirstRun {
                    // The slider starts where the chime played: at the level
                    // asked for, else at the speaker's own as it gave it,
                    // else where the app's first level would be. Only the
                    // first was set from this PC.
                    let speaker = self.speaker_world(&k, w);
                    let own = speaker.and_then(|s| s.level.or(s.chime_level));
                    let level = job.welcome_level.or(own).unwrap_or_else(|| self.first_level(&k));
                    let level = level.min(speaker.and_then(|s| s.max_level).unwrap_or(100));
                    self.welcome_untouched = job.welcome_level.is_none();
                    self.first_run = FirstRun::Two { speaker: k, level: Some(level) };
                }
                return;
            }
            Ended::Busy { who } => {
                self.rec(&k).busy = Some(who.clone());
                if by == SwitchBy::FirstRun && matches!(&self.first_run, FirstRun::Two { speaker, .. } if *speaker == k) {
                    self.first_run = FirstRun::One;
                }
                let asker = Asker { from, in_window, tray_pick: false };
                if asker.from != SwitchFrom::Remote {
                    self.ask(Confirm::ChimeBusy { speaker: k, who }, by, asker, None, w, now, out);
                }
                return;
            }
            Ended::NotResponding => PickWhy::NotResponding,
            Ended::BlockedHere => PickWhy::BlockedHere,
            Ended::NotFound => PickWhy::NotFound,
            Ended::NoNetwork => PickWhy::NoNetwork,
            Ended::NeedsSecret(secret) => PickWhy::NeedsSecret(secret),
            Ended::WrongSecret(secret) => PickWhy::WrongSecret(secret),
            Ended::RealtimeFailed => PickWhy::RealtimeFailed,
            Ended::CouldntStart => PickWhy::CouldntStart,
            Ended::ReceiverRefusal(reason) => PickWhy::ReceiverRefusal(reason.clone()),
            Ended::Refused => PickWhy::Refused,
        };
        self.rec(&k).last_try = Some(why.clone());
        if by == SwitchBy::FirstRun && matches!(&self.first_run, FirstRun::Two { speaker, .. } if *speaker == k) {
            self.first_run = FirstRun::One;
        }
        self.pick_failed = Some((
            PickFailed { password_request: None, speaker: k, why, by, from },
            self.panel_open,
        ));
    }

    /// The level `k` starts at, as it starts playing.
    pub(super) fn start_level(&mut self, k: &SpeakerId, w: &World, now: Clock, out: &mut Vec<Do>) {
        let Some(s) = self.speaker_world(k, w) else { return };
        let level = levels::start_level(s.level_unreadable, s.level, self.levels.get(k).copied(), s.max_level, now.wall);
        if let Some(level) = level {
            if s.level_unreadable {
                // The level it plays at now, from now.
                self.levels.insert(k.clone(), KeptLevel { level, at: now.wall });
            }
            out.push(Do::SetLevel { speaker: k.clone(), level });
        }
    }
}

/// The output a Windows target names.
pub(super) fn win_ref(t: &WinTarget) -> OutputRef {
    match t {
        WinTarget::OurDevice => OutputRef::Ours,
        WinTarget::Output(o) | WinTarget::Restore(o) => OutputRef::Pc(o.clone()),
    }
}

impl WinTarget {
    pub(super) fn reached(&self, w: &World) -> bool {
        match self {
            Self::Restore(_) => w.playback_on_pc(),
            _ => w.playback_on(&win_ref(self)),
        }
    }
}
