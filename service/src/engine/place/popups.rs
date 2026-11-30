//! Pop-ups by the clock: at most one, and one confirmation, none while the
//! panel is open. When the panel opens, the pop-up goes (the panel says the
//! same) and a confirmation moves under its speaker's row.

use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum Timer { Waiting, Until(u64), Held(u64), UntilDismissed, HeldUntilDismissed }

fn lifetime(popup: &Popup, w: &World) -> u64 {
    let usual = if popup.has_button() { POPUP_WITH_BUTTON_MS } else { POPUP_MS };
    usual.max(u64::from(w.popup_settings.minimum_seconds) * 1000)
}

impl Core {
    /// Shows `popup` by the clock, unless the panel is open or the Settings
    /// switch turns such pop-ups off. A newer one replaces an older one.
    pub(crate) fn raise_popup(&mut self, popup: Popup, w: &World, now: Clock) {
        if self.panel_open || (popup.governed_by_switch() && !w.settings.notes) {
            return;
        }
        let timer = if popup.failure() { Timer::UntilDismissed }
            else { Timer::Until(now.mono_ms + lifetime(&popup, w)) };
        let seq = self.next_seq();
        self.popup = Some((Shown { seq, what: popup, since_ms: now.mono_ms }, timer));
        if w.popup_settings.quiet_desktop { self.hold_popup(w, now); }
    }

    fn hold_popup(&mut self, w: &World, now: Clock) {
        if let Some((shown, timer)) = &mut self.popup {
            self.missed_popup = Some(crate::model::situation::MissedPopup {
                what: shown.what.clone(), at: now.local, place: self.place.clone(), only_some_apps: w.settings.only_some_apps,
            });
            *timer = Timer::Waiting;
        }
    }

    /// The note goes (a switch, its ×, its speaker removed), and with it a
    /// pop-up that shows it.
    pub(super) fn clear_note(&mut self) {
        self.note = None;
        if matches!(&self.popup, Some((Shown { what: Popup::Note(_), .. }, _))) {
            self.popup = None;
        }
    }

    pub(super) fn keep_no_speaker_popup(&mut self) {
        if self.popup.as_ref().is_some_and(|(p, _)| p.what == Popup::NoSpeakerChosen) {
            self.popup = None;
            self.no_speaker_chosen = true;
        }
    }

    pub(super) fn panel_opened(&mut self) {
        self.keep_no_speaker_popup();
        self.popup = None;
        if let Some(c) = &mut self.confirm {
            c.by_clock = false;
        }
        if let Some((_, shown)) = &mut self.pick_failed {
            *shown = true;
        }
    }

    pub(crate) fn dismiss_missed_popup(&mut self) { self.missed_popup = None; }

    pub(super) fn panel_closed(&mut self) {
        self.no_speaker_chosen = false;
        if self.pick_failed.as_ref().is_some_and(|(p, shown)| *shown && !self.first_run_failure(p)) {
            self.pick_failed = None;
        }
        // A confirmation in the panel goes with it: nothing changed.
        if self.confirm.as_ref().is_some_and(|c| !c.by_clock) {
            self.confirm = None;
        }
    }

    pub(super) fn point_popup(&mut self, seq: u64, inside: bool, now: Clock) {
        let Some((_, timer)) = self.popup.as_mut().filter(|(p, _)| p.seq == seq) else { return };
        *timer = match (*timer, inside) {
            (Timer::Until(t), true) => Timer::Held(t.saturating_sub(now.mono_ms)),
            (Timer::Held(left), false) => Timer::Until(now.mono_ms + left.max(4000)),
            (Timer::UntilDismissed, true) => Timer::HeldUntilDismissed,
            (Timer::HeldUntilDismissed, false) => Timer::UntilDismissed,
            (timer, _) => timer,
        };
    }

    pub(super) fn expire_popups(&mut self, w: &World, now: Clock) {
        let Some((p, timer)) = &self.popup else { return };
        if w.popup_settings.quiet_desktop {
            if !matches!(timer, Timer::Waiting) { self.hold_popup(w, now); }
            return;
        }
        if matches!(timer, Timer::Waiting) {
            let current = match &p.what {
                Popup::Note(n) => self.note_now(w, now).is_some_and(|(note, _)| note == *n),
                Popup::AlsoPlayingIn { room } => self.joined.as_ref() == Some(room),
                Popup::DidntGetReady { speaker, why } => self.pick_failed.as_ref()
                    .is_some_and(|(p, _)| p.speaker == *speaker && p.why == *why),
                Popup::PlayingOn { .. } | Popup::OtherDevicePlaying { .. } => false,
                Popup::CallOn { speaker } => self.place.as_ref() == Some(speaker),
                Popup::WindowClosed => !self.window_open,
                Popup::NoSpeakerChosen => self.place.is_none(),
            };
            let popup = p.what.clone();
            self.popup = None;
            if current { self.raise_popup(popup, w, now); }
            return;
        }
        // A note can change while its pop-up is visible or pointed at.
        let (p, timer) = self.popup.as_mut().unwrap();
        if p.what.failure() {
            match timer {
                Timer::Until(_) => *timer = Timer::UntilDismissed,
                Timer::Held(_) => *timer = Timer::HeldUntilDismissed,
                _ => {}
            }
        } else {
            match timer {
                Timer::UntilDismissed => *timer = Timer::Until(now.mono_ms + lifetime(&p.what, w)),
                Timer::HeldUntilDismissed => *timer = Timer::Held(lifetime(&p.what, w)),
                _ => {}
            }
        }
        if matches!(*timer, Timer::Until(until) if now.mono_ms >= until) {
            self.popup = None;
        }
    }
}
