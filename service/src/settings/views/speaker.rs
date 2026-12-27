//! The page for one panel row. Playback state and delay commands come from the same snapshot as the panel.
use std::sync::Arc;

use egui::Ui;
use crate::model::{Command, Snapshot, SpeakerId};
use crate::model::command::Open;
use crate::model::facts::Applies;
use crate::model::panel::{self, About, Row};
use crate::model::situation::{Confirm, Doing, RowState, WayChoice};
use crate::model::state::Secret;
use crate::model::text::Lang;
use crate::settings::{exact_delay::ExactDelay, port::*, words::w, widgets, PageState};
use crate::shell::{Ask, ViewBar, ViewContent, WindowContent};
use crate::ui::theme::{size, Theme};

use super::devices;
use super::parts::{page_button, page_link, buttons, edit_field, gap, plain, sentence, slider_line, switch_line, thin};

pub struct SpeakerOptions {
    port: Arc<dyn SettingsPort>,
    id: String,
    pub(super) exact_delay: Option<(WayChoice, ExactDelay)>,
    st: PageState,
    pub(super) renamed_at: Option<f64>,
    focus_volume_limit: bool,
    gone: bool,
    pub(super) check: super::delay_check::DelayCheck,
}

impl SpeakerOptions {
    pub fn new(port: Arc<dyn SettingsPort>, id: &str) -> Self {
        Self { port, id: id.into(), exact_delay: None, st: PageState::default(), renamed_at: None, focus_volume_limit: false, gone: false, check: Default::default() }
    }

    pub(super) fn open_exact_delay(&mut self, way: &crate::model::scene::WaySeen) {
        self.exact_delay = Some((way.way, ExactDelay::new(way.delay)));
    }

    pub(super) fn at_volume_limit(mut self) -> Self {
        self.focus_volume_limit = true;
        self
    }

    pub fn with_open(mut self, fold: &str) -> Self {
        self.st.open.insert(fold.into());
        self
    }

    fn row<'a>(&self, snap: &'a Snapshot) -> Option<&'a Row> {
        snap.panel.list.rows.iter()
            .find(|r| r.place.speaker().is_some_and(|id| id.as_str() == self.id))
    }

    fn playing(&self, snap: &Snapshot) -> bool {
        snap.scene.situation.place_speaker() == Some(&SpeakerId::new(&self.id)) && snap.scene.situation.doing == Doing::Playing
    }
}

impl ViewContent for SpeakerOptions {
    fn bar(&self, snap: &Snapshot) -> ViewBar {
        let row = self.row(snap);
        let lang = snap.lang;
        let v = self.port.speaker(&self.id);
        let title = row.map(|r| r.name.clone()).or_else(|| v.as_ref().map(|v| v.row.name.clone())).unwrap_or_else(|| snap.scene.speaker_name(&SpeakerId::new(&self.id)));
        let line = if self.playing(snap) { Some(snap.panel.place.state.text.clone()) }
            else if let Some(row) = row { row.text.clone() }
            else if v.as_ref().is_some_and(|v| v.row.presence == Presence::CantPlay) { Some(w!(lang, RowCantPlay)) }
            else if v.is_some_and(|v| matches!(v.row.presence, Presence::NotFound { .. })) { Some(w!(lang, RowNotFoundShort)) }
            else { None };
        ViewBar { title, line, button: None }
    }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = snap.lang;
        ui.spacing_mut().item_spacing.y = 8.0;
        super::parts::save_warning(ui, snap, ask);
        let Some(v) = self.port.speaker(&self.id) else {
            self.check = Default::default();
            sentence(ui, &w!(lang, SetSpeakerGone));
            if !self.gone { self.gone = true; ask(Ask::Back); }
            return;
        };
        let id = SpeakerId::new(&self.id);
        let row = self.row(snap);
        let bare = v.row.name.as_str();
        let name = row.map_or(bare, |r| r.name.as_str());
        let missing = row.map_or(matches!(v.row.presence, Presence::NotFound { .. }), |r| r.state == RowState::NotFound);
        // A pair waiting for one of its HomePods can't be switched to yet:
        // its page leads where that is explained.
        let waiting = row.is_some_and(|r| matches!(r.state, RowState::PairWaiting { .. }));
        let unsupported = v.row.presence == Presence::CantPlay || row.is_some_and(|r| r.state == RowState::CantPlay);
        let here = snap.scene.situation.place_speaker() == Some(&id);
        let can_chime = snap.scene.situation.speaker(&id).is_some_and(|s| s.can_chime);
        let chime = w!(lang, PlayTestChime);
        buttons(ui, |ui| {
            if unsupported || missing || waiting {
                if !unsupported {
                    let searching = snap.scene.search.searching;
                    let label = if searching { w!(lang, Searching) } else { w!(lang, SetSearchAgain) };
                    if page_button(&label).enabled(!searching).show(ui).clicked() { self.port.act(Act::SearchAgain); }
                }
                // What keeps a speaker from being found: the link its row
                // has in the panel.
                if page_link(&w!(lang, Why)).accessible_name(w!(lang, MissingWhySpoken, speaker = name)).show(ui).clicked() {
                    ask(Ask::Open(Open::SpeakerMissing(Some(id.clone()))));
                }
            } else {
                if let Some(link) = row.filter(|r| matches!(r.state, RowState::NotResponding | RowState::BlockedHere)).and_then(|r| r.link.as_ref()) {
                    if page_link(&link.label).accessible_name(link.spoken.as_deref().unwrap_or(&link.label)).show(ui).clicked() { ask(Ask::Command(link.command.clone())); }
                }
                if !here {
                    let command = row.and_then(|r| r.command.as_ref());
                    let label = w!(lang, SwitchToSpeaker, speaker = name);
                    if page_button(&label).max_width(ui.max_rect().width()).enabled(command.is_some()).show(ui).clicked() {
                        ask(Ask::Command(command.unwrap().clone()));
                    }
                }
                if can_chime && page_button(&chime).show(ui).on_hover_text(w!(lang, SetChimeTip, speaker = name)).clicked() {
                    ask(Ask::Command(Command::PlayChime { speaker: id.clone(), confirmed: false }));
                }
            }
        });

        if let Some(g) = &v.group {
            sentence(ui, &group_words(lang, g));
        }

        if !missing && !waiting && !unsupported {
            let reach = match v.row.kind {
                SpeakerKind::Sonos | SpeakerKind::SonosPair | SpeakerKind::SonosGroup => w!(lang, SetSonosMoreRooms),
                _ => w!(lang, SetOneAtATime),
            };
            widgets::note(ui, &reach);
        }

        // The engine can discover that a speaker is busy after the initial click.
        if let Some(q) = snap.scene.situation.confirm_in_panel.as_ref().filter(|q| q.what.speaker() == &id) {
            if let About::Question(question) = &snap.panel.about {
                let text = if matches!(q.what, Confirm::ChimeBusy { .. }) { w!(lang, SetChimeBusy, speaker = name) }
                    else { format!("{} {}", question.title, question.sentence) };
                egui::Frame::none().fill(widgets::tint(ui)).inner_margin(12.0).show(ui, |ui| {
                    plain(ui, &text);
                    buttons(ui, |ui| {
                        for a in [&question.yes, &question.no] {
                            if page_button(&a.label).target(&a.command).show(ui).clicked() { ask(Ask::Command(a.command.clone())); }
                        }
                    });
                });
            }
        }
        if let Some(secret) = snap.scene.situation.secret_for(&id) {
            let label = match secret { Secret::Code => w!(lang, SetEnterCode), Secret::Password => w!(lang, SetEnterPassword) };
            if page_button(&label).show(ui).clicked() { ask(Ask::Open(Open::Pair(id.clone()))); }
        }
        if let Some(value) = &v.show_as {
            if snap.scene.speakers.iter().any(|other| other.id != id && other.display_name(lang) == bare) {
                let help = if can_chime && !missing && !waiting { w!(lang, SetTwinNames, name = bare) }
                    else { w!(lang, SetTwinNameOnly, name = bare) };
                sentence(ui, &help);
            }
            let label = w!(lang, SetNameInApp);
            ui.horizontal(|ui| {
                plain(ui, &label);
                if self.renamed_at.is_some_and(|at| ui.input(|i| i.time) - at < 2.0) {
                    widgets::note(ui, &w!(lang, SetNameChanged));
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                }
            });
            if let Some(n) = edit_field(ui, &mut self.st, "name-here", &label, value) {
                self.port.act(Act::ShowAs(self.id.clone(), n));
                let changed = self.port.speaker(&self.id).and_then(|s| s.show_as).is_some_and(|name| name != *value);
                self.renamed_at = changed.then(|| ui.input(|i| i.time));
            }
        }
        // The Delay part is there while the speaker's delay can be seen or
        // set: a speaker with no known way of playing has none to show.
        // Its heading goes with the line under it: both follow `playing`.
        let mut about = panel::page_delay_about(&snap.scene, &id, self.playing(snap));
        let carried = snap.scene.speaker(&id).is_some_and(|s| s.carried_delay && s.way != WayChoice::Native);
        if let About::Delay(d) = &mut about {
            if carried { d.reset = None; }
            if matches!(self.check.phase, super::delay_check::Phase::Silent) { d.recovery = None; }
        }
        if let About::Delay(d) = &about {
            thin(ui);
            widgets::strong(ui, &w!(lang, DelayLabel), size::BODY);
            for c in crate::surface::panel::page_delay(ui, &about) {
                if matches!(c, Command::UseDefaultDelay(_)) { self.exact_delay = None; }
                ask(Ask::Command(c));
            }
            if d.recovery.is_some() && matches!(self.check.phase, super::delay_check::Phase::Closed) {
                super::parts::use_this_pc(ui, snap, ask);
            }
            self.check.show(ui, snap, &id, name, self.port.as_ref(), ask);
            let way = snap.scene.speaker(&id).and_then(|s| s.ways.iter().find(|w| w.way == s.way && w.applies != Applies::Fixed));
            if let Some(way) = way {
                if self.exact_delay.as_ref().is_some_and(|(opened, _)| *opened != way.way) {
                    self.exact_delay = None;
                }
                crate::ui::enabled_ui(ui, !d.dimmed, |ui| {
                    if let Some((_, editor)) = &mut self.exact_delay {
                        let (close, step) = editor.show(ui, lang, name, way);
                        if let Some(step) = step { ask(Ask::Command(Command::ChangeDelay { speaker: id.clone(), step })); }
                        if close { self.exact_delay = None; }
                    } else if page_link(&w!(lang, SetExactDelay)).show(ui).clicked() {
                        self.open_exact_delay(way);
                    }
                });
            } else {
                self.exact_delay = None;
            }
            if carried {
                sentence(ui, &w!(lang, SetCarriedSpeakerLine, speaker = name));
                if page_link(&w!(lang, SetCarriedSpeakerReset)).show(ui).clicked() {
                    ask(Ask::Command(Command::ResetCarriedDelay(id.clone())));
                    self.exact_delay = None;
                }
            }
            if d.rows.iter().any(|row| row.enabled) && self.port.general().shortcuts.is_some() {
                if super::parts::wrapped_link(ui, &w!(lang, SetDelayKeysLink)).clicked() { ask(Ask::Open(Open::DelayShortcutSettings)); }
            }
            if !self.playing(snap) {
                let inactive = if way.is_some() { w!(lang, SetInactiveDelay, speaker = name) } else { w!(lang, SetInactiveSpeaker, speaker = name) };
                widgets::note(ui, &inactive);
            }
        } else {
            self.exact_delay = None;
        }
        if !matches!(about, About::Delay(_)) { self.check.show(ui, snap, &id, name, self.port.as_ref(), ask); }
        if let Some((bass, treble)) = v.tone {
            thin(ui);
            widgets::strong(ui, &w!(lang, SetTone), size::BODY);
            self.tone_part(ui, lang, name, bass, treble);
        }

        thin(ui);
        if let Some(limit) = v.volume_limit {
            let label = w!(lang, SetVolumeLimit);
            plain(ui, &label);
            let spoken = w!(lang, SetSpokenLevel, what = &label, level = limit);
            let slider = crate::ui::volume::Slider::new(limit as f32, 0.0..=100.0, &spoken);
            if let Some(n) = super::parts::slider_row(ui, "", &limit.to_string(), slider, std::mem::take(&mut self.focus_volume_limit)) {
                self.port.act(Act::VolumeLimit(self.id.clone(), n.round() as u8));
            }
            // A group's volume is its rooms' average: a room can be louder.
            let line = if v.group.as_ref().is_some_and(|g| g.group_volume) { w!(lang, SetVolumeLimitGroupLine) } else { w!(lang, SetVolumeLimitLine, speaker = v.group.as_ref().map_or(name, |g| g.leader.as_str())) };
            widgets::note(ui, &line);
            gap(ui);
        }
        if let Some(on) = v.song_titles {
            if let Some(on) = switch_line(ui, &w!(lang, SetSongTitles, speaker = name), on) { self.port.act(Act::SongTitles(self.id.clone(), on)); }
            widgets::note(ui, &w!(lang, SetTitlesLine, speaker = name));
            gap(ui);
        }
        let owner = v.group.as_ref().map_or(name, |g| g.leader.as_str());
        self.devices(ui, lang, owner, &v.allowed, snap, ask);
        thin(ui);
        if v.saved_password {
            if super::parts::sentence_links(ui, &w!(lang, SetPasswordSaved, speaker = name), &[&w!(lang, SetForgetPassword)]).is_some() {
                self.port.act(Act::ForgetPassword(self.id.clone()));
                self.st.open.insert("password-forgotten".into());
            }
        } else if v.password_removal_unsaved {
            devices::save_again(ui, self.port.as_ref(), &w!(lang, SetPasswordForgetUnsaved));
        } else if self.st.is_open("password-forgotten") {
            sentence(ui, &w!(lang, SetPasswordForgotten, speaker = name));
        }
        if v.saved_pairing {
            if self.st.is_open("forget-pairing") {
                sentence(ui, &w!(lang, SetForgetPairingQuestion, speaker = name));
                buttons(ui, |ui| {
                    if page_button(&w!(lang, SetConfirmForget)).show(ui).clicked() {
                        self.port.act(Act::ForgetPairing(self.id.clone()));
                        self.st.open.remove("forget-pairing");
                    }
                    if page_button(&w!(lang, SetCancel)).show(ui).clicked() { self.st.open.remove("forget-pairing"); }
                });
            } else if super::parts::sentence_links(ui, &w!(lang, SetPairedWith, speaker = name), &[&w!(lang, SetForgetPairing)]).is_some() {
                self.st.open.insert("forget-pairing".into());
            }
        }
        let remove = missing || v.row.added_by_address;
        let hidden = self.port.speakers().hidden.iter().any(|r| r.id == self.id);
        buttons(ui, |ui| {
            if page_button(&w!(lang, SetResetSettings)).show(ui).clicked() {
                ask(Ask::Dialog(Box::new(ConfirmSettings { port: self.port.clone(), id: id.clone(), name: name.into(), remove: false, focus_cancel: true })));
            }
            let hide = if hidden { w!(lang, SetShowInList) } else { w!(lang, SetHideFromList) };
            if (hidden || v.can_hide) && page_button(&hide).show(ui).clicked() {
                self.port.act(if hidden { Act::ShowSpeaker(self.id.clone()) } else { Act::HideSpeaker(self.id.clone()) });
            }
            if remove {
                let label = w!(lang, SetRemoveNamed, speaker = name);
                if page_button(&label).max_width(ui.max_rect().width()).show(ui).clicked() {
                    ask(Ask::Dialog(Box::new(ConfirmSettings { port: self.port.clone(), id: id.clone(), name: name.into(), remove: true, focus_cancel: true })));
                }
            }
        });
        if here || hidden && row.is_some() {
            widgets::note(ui, &w!(lang, SetHiddenKept, speaker = name));
        }
        widgets::note(ui, &w!(lang, SetHiddenHelp));
        if page_link(&w!(lang, SetTechnicalDetails)).show(ui).clicked() { self.st.toggle("details"); }
        if self.st.is_open("details") {
            let mut lines = Vec::new();
            if let Some(m) = &v.details.model { lines.push(w!(lang, SetDetailModel, value = m)); }
            if let Some(a) = &v.details.address { lines.push(w!(lang, SetDetailAddress, value = a)); }
            if let Some(c) = &v.details.connection { lines.push(w!(lang, SetDetailConnection, value = c)); }
            let text = lines.join("\n");
            widgets::mono(ui, &text);
            widgets::copy_button(ui, &mut self.st, "details", &w!(lang, SetCopy), &w!(lang, SetCopied), &text);
        }
    }

    fn hidden(&mut self) { self.check = Default::default(); }

    fn page_input(&mut self, ui: &Ui) { self.check.page_input(ui); }

    fn holds_unused_text(&self) -> bool {
        self.exact_delay.as_ref().is_some_and(|(_, editor)| editor.has_edit()) || self.st.has_edit("name-here")
    }
}

pub(super) struct ConfirmSettings {
    pub port: Arc<dyn SettingsPort>,
    pub id: SpeakerId,
    pub name: String,
    pub remove: bool,
    pub focus_cancel: bool,
}

impl WindowContent for ConfirmSettings {
    fn title(&self, snap: &Snapshot) -> String { w!(snap.lang, AppName) }
    fn sizes(&self) -> (egui::Vec2, egui::Vec2) { (egui::vec2(420.0, 260.0), egui::vec2(320.0, 220.0)) }
    fn show(&mut self, ctx: &egui::Context, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) -> bool {
        egui::CentralPanel::default().frame(egui::Frame::none().fill(Theme::of(ctx).c.surface)).show(ctx, |ui| {
            crate::shell::fit_content(ui, self.sizes().1, |ui| self.show_in(ui, snap, ask))
        }).inner
    }
}

impl ConfirmSettings {
    pub(super) fn show_in(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) -> bool {
        let lang = snap.lang;
        let mut footer = crate::settings::dialogs::frame(ui, |ui| {
            let text = if self.remove { w!(lang, SetRemoveQuestion, speaker = &self.name) } else { w!(lang, SetResetQuestion, speaker = &self.name) };
            plain(ui, &text);
            if self.remove && snap.scene.situation.place_speaker() == Some(&self.id) { plain(ui, &if snap.scene.situation.pc_output.is_some() { w!(lang, SetRemovalToPc) } else { w!(lang, NothingToPlayOn) }); }
        });
        let label = if self.remove { w!(lang, SetRemove) } else { w!(lang, Reset) };
        if page_button(&label).show(&mut footer).clicked() {
            self.port.act(Act::ClearSpeakerCredentials(self.id.as_str().into()));
            ask(Ask::Command(if self.remove { Command::RemoveSpeaker(self.id.clone()) } else { Command::ResetSpeaker(self.id.clone()) }));
            return true;
        }
        page_button(&w!(lang, SetCancel)).initial_focus(std::mem::take(&mut self.focus_cancel)).default_clicked(&mut footer)
            || ui.input(|i| i.key_pressed(egui::Key::Escape))
    }
}

impl SpeakerOptions {
    /// The devices that asked for this speaker's sound, only when there are
    /// any, in the words of *Can't hear it?*: those privacy refused, each
    /// with what allowing it does and the button, then those allowed, each
    /// with the way to take that back.
    fn devices(&self, ui: &mut Ui, lang: Lang, name: &str, allowed: &[Allowed], snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let privacy = self.port.privacy();
        let here = snap.scene.situation.place_speaker().is_some_and(|id| id.as_str() == self.id);
        for notice in privacy.notices.iter().filter(|n| here && n.speaker.as_str() == self.id
            && n.state != crate::model::facts::ListeningState::Refused) {
            let line = panel::listening_line(&snap.scene, notice);
            ui.push_id(("listener", notice.address), |ui| {
                sentence(ui, &line.text);
                buttons(ui, |ui| {
                    for a in line.link.iter().chain(&line.other_links).chain(line.close.iter()) {
                        if matches!(a.command, Command::Listening { .. }) && page_button(&a.label).max_width(ui.max_rect().width()).show(ui).clicked() {
                            ask(Ask::Command(a.command.clone()));
                        }
                    }
                });
            });
        }
        let refused: Vec<&Refused> = privacy.refused.iter().flatten().filter(|r| r.group_of.as_ref().is_some_and(|(id, _)| id == &self.id)).collect();
        for r in &refused {
            let device = devices::device(r.name.as_deref(), &r.address, &self.id, false, &privacy, snap);
            if devices::refused(ui, lang, &device, r.at, name, page_button) {
                self.port.act(Act::Allow { address: r.address.clone(), speaker: self.id.clone(), until_close: devices::until_close(&device, &self.id) });
            }
        }
        for a in allowed {
            let device = devices::device(a.name.as_deref(), &a.address, &self.id, true, &privacy, snap);
            if devices::allowed(ui, lang, device, name, None, page_button, None) == devices::AllowedClick::StopAllowing {
                self.port.act(Act::StopAllowing { address: a.address.clone(), speaker: self.id.clone() });
            }
        }
        for p in privacy.permissions.iter().filter(|p| p.speaker == self.id && p.unsaved) {
            if super::settings_list::retry_revocation(ui, lang, p) {
                self.port.act(Act::StopAllowing { address: p.device.address.clone(), speaker: self.id.clone() });
            }
        }
        if here { devices::listening_choices(ui, self.port.as_ref(), &privacy); }
        if here || !refused.is_empty() || !allowed.is_empty() || privacy.permissions.iter().any(|p| p.speaker == self.id && p.unsaved) {
            gap(ui);
        }
    }

    fn tone_part(&mut self, ui: &mut Ui, lang: Lang, name: &str, bass: f32, treble: f32) {
        for (label, value, act) in [(w!(lang, SetBass), bass, ToneAct::Bass as fn(f32) -> ToneAct), (w!(lang, SetTreble), treble, ToneAct::Treble)] {
            if let Some(db) = slider_line(ui, &label, &crate::settings::common::speaker_db(lang, value), value, -12.0..=12.0, 0.5, &spoken_db(lang, &label, value)) {
                self.port.act(Act::Tone(self.id.clone(), act(db)));
            }
        }
        widgets::note(ui, &w!(lang, SetToneLine, speaker = name));
        let open = self.st.is_open("bands");
        let label = if open { w!(lang, SetFewerBands) } else { w!(lang, SetMoreTone) };
        if page_link(&label).show(ui).clicked() { self.st.toggle("bands"); }
        if let Some(t) = self.port.tone(&self.id) {
            if open { self.bands(ui, lang, &t); }
            if (t.eq.bands_db.iter().any(|n| *n != 0.0) || t.eq.preamp_db != 0.0)
                && page_button(&w!(lang, SetResetTone)).show(ui).clicked() {
                self.port.act(Act::Tone(self.id.clone(), ToneAct::Flat));
            }
        }
    }
    /// The ten bands, the preamp and the presets, in place.
    fn bands(&mut self, ui: &mut Ui, lang: Lang, t: &ToneView) {
        use crate::equalizer::{EQ_BAND_HZ, EQ_PRESETS};
        let id = self.id.clone();
        gap(ui);
        let label = w!(lang, SetPreset);
        let mut names: Vec<String> = EQ_PRESETS.iter().map(|p| crate::settings::common::preset_name(lang, p.name)).collect();
        names.push(w!(lang, SetPresetCustom));
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let current = crate::equalizer::matching_preset(&t.eq.bands_db).and_then(|n| EQ_PRESETS.iter().position(|p| p.name == n)).unwrap_or(EQ_PRESETS.len());
        let picked = super::parts::drop_line(ui, ("tone-preset", &id), &label, None, &refs, current);
        if let Some(i) = picked.filter(|i| *i < EQ_PRESETS.len()) {
            self.port.act(Act::Tone(id.clone(), ToneAct::Preset(i)));
        }
        let pre = w!(lang, SetPreamp);
        if let Some(db) = slider_line(
            ui,
            &pre,
            &crate::settings::common::speaker_db(lang, t.eq.preamp_db),
            t.eq.preamp_db,
            -12.0..=0.0,
            0.5,
            &spoken_db(lang, &pre, t.eq.preamp_db),
        ) {
            self.port.act(Act::Tone(id.clone(), ToneAct::Preamp(db)));
        }
        for (i, hz) in EQ_BAND_HZ.iter().enumerate() {
            let band = w!(lang, SetBandName, band = &crate::settings::common::hz_label(*hz));
            let v = t.eq.bands_db[i];
            if let Some(db) = slider_line(ui, &band, &crate::settings::common::speaker_db(lang, v), v, -12.0..=12.0, 0.5, &spoken_db(lang, &band, v)) {
                self.port.act(Act::Tone(id.clone(), ToneAct::Band(i, db)));
            }
        }
        if let Some(h) = t.headroom_db {
            sentence(ui, &w!(lang, SetHeadroom, db = &crate::settings::common::speaker_db(lang, h)));
        }
    }

}

/// *These are Living Room’s settings. Dining Room plays along while the
/// two are grouped. The volume moves both.*
fn group_words(lang: Lang, g: &GroupRooms) -> String {
    let (rooms, volume) = match g.others.as_slice() {
        [one] => (w!(lang, SetGroupLedByTwo, leader = &g.leader, other = one), w!(lang, SetGroupVolumeTwo)),
        [first @ .., last] => {
            let others = w!(lang, SetListAnd, list = &first.join(", "), last = last);
            (w!(lang, SetGroupLedByMore, leader = &g.leader, others = &others), w!(lang, SetGroupVolumeMore))
        }
        [] => return String::new(),
    };
    if g.group_volume { format!("{rooms} {volume}") } else { rooms }
}

/// *Bass, minus 2 decibels*.
fn spoken_db(lang: Lang, what: &str, v: f32) -> String {
    let n = (v * 10.0).round() as i64;
    let num = crate::model::text::Number { value: n.abs(), scale: 1 }.normalized();
    if n > 0 {
        w!(lang, SetSpokenDbPlus, what = what, n = num)
    } else if n < 0 {
        w!(lang, SetSpokenDbMinus, what = what, n = num)
    } else {
        w!(lang, SetSpokenDbZero, what = what)
    }
}
