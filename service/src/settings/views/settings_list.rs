//! General settings, opened from the panel gear.
use std::sync::Arc;

use egui::Ui;

use crate::model::command::Open;
use crate::model::situation::RoutingQuestion;
use crate::model::Snapshot;
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::ui::icon::Icon;
use crate::ui::text::{Mark, Tone};

use super::parts::{page_button, page_link, control_line, gap, marked, plain, sentence, switch_line, thin};
use super::AboutView;
use crate::settings::port::*;
use crate::settings::words::{self, w};
use crate::settings::{Dialog, ReportDialog};
use crate::settings::{PageState, SettingsPort};

pub struct SettingsView {
    port: Arc<dyn SettingsPort>,
    st: PageState,
    pub(super) advanced: super::advanced::AdvancedGroup,
    just_turned_off_apps: bool,
    show_phone_link: bool,
    key_replaced: Option<bool>,
    focus_shortcuts: bool,
    recording: Option<usize>,
    focus_recorder: bool,
    held_shortcut: Option<egui::Key>,
    rejected_keys: Option<RejectedKeys>,
}

enum RejectedKeys {
    NeedsModifier(String),
    Shift,
    Windows(String),
    OtherShortcut(String),
}

impl SettingsView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        SettingsView {
            port,
            st: PageState::default(),
            advanced: Default::default(),
            just_turned_off_apps: false,
            show_phone_link: false,
            focus_shortcuts: false,
            held_shortcut: None,
            key_replaced: None,
            recording: None,
            focus_recorder: false,
            rejected_keys: None,
        }
    }

    pub(super) fn at_shortcuts(mut self) -> Self { self.focus_shortcuts = true; self }

    fn end_recording(&mut self) {
        self.rejected_keys = None;
        if self.recording.take().is_some() {
            self.port.act(Act::RecordShortcuts(false));
        }
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        self.end_recording();
    }
}

fn setting(ui: &mut Ui, label: &str, help: Option<String>, value: bool) -> Option<bool> {
    let changed = switch_line(ui, label, value);
    if let Some(help) = help { crate::settings::widgets::note(ui, &help); }
    changed
}

impl ViewContent for SettingsView {
    fn hidden(&mut self) {
        self.just_turned_off_apps = false;
        self.end_recording();
        self.advanced = Default::default();
        self.show_phone_link = false;
        self.key_replaced = None;
    }

    fn bar(&self, _snap: &Snapshot) -> ViewBar {
        ViewBar { title: w!(self.port.lang(), Settings), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 6.0;
        super::parts::save_warning(ui, snap, ask);
        let g = self.port.general();
        let p = self.port.privacy();
        let ma = self.port.music_assistant();
        let about = self.port.about();
        let u = &about.updates;
        if u.stopped.is_some() || matches!(u.state, UpdateState::Skipped { .. } | UpdateState::Available { .. } | UpdateState::Downloading { .. } |
            UpdateState::CheckingSignature { .. } | UpdateState::ReadyToInstall { .. } | UpdateState::Starting { .. } |
            UpdateState::SetupOpen { .. } | UpdateState::NotSigned { .. } | UpdateState::Checking) {
            let words = super::about::update_words(lang, u);
            super::about::repaint_update(ui, &u.state);
            let under = words.lines().collect::<Vec<_>>().join(" ");
            let under = (!under.is_empty()).then_some(under.as_str());
            let mut choices = words.buttons.into_iter();
            if let Some((label, act)) = choices.next() {
                // Where the line offers to install a downloaded update, the
                // other choices its note gives (to discard the download)
                // are offered under it. Any other line keeps its one
                // button: About has the rest.
                let others: Vec<(String, Act)> = if act == Act::Install { choices.collect() } else { Vec::new() };
                if control_line(ui, &words.title, under, |ui| page_button(&label).show(ui).clicked()) {
                    let open = matches!(act, Act::UpdateNow(_) | Act::Install);
                    self.port.act(act);
                    if open { ask(Ask::View(Box::new(AboutView::new(self.port.clone())))); }
                }
                if !others.is_empty() {
                    super::parts::buttons(ui, |ui| {
                        for (label, act) in others {
                            if page_button(&label).show(ui).clicked() { self.port.act(act); }
                        }
                    });
                }
            } else {
                plain(ui, &words.title);
                if let Some(line) = under { sentence(ui, line); }
            }
            gap(ui);
        }
        let group = |ui: &mut Ui, title: String| {
            thin(ui);
            crate::settings::widgets::strong(ui, &title, crate::ui::theme::size::BODY);
        };
        group(ui, w!(lang, SetGeneralGroup));
        if let Some(start) = &g.start_at_sign_in {
            if let Some(on) = switch_line(ui, &w!(lang, SetStartAtSignIn), *start.as_ref().unwrap_or(&false)) { self.port.act(Act::StartAtSignIn(on)); }
            if let Err(why) = start { marked(ui, Mark::Error, Tone::Red, &w!(lang, SetSignInFailed, why = why), &[]); }
            gap(ui);
        }
        if let Some(on) = setting(ui, &w!(lang, SetNotesSwitch), Some(w!(lang, SetNotesHelp)), g.notes_by_clock) { self.port.act(Act::NotesByClock(on)); }
        gap(ui);
        if let Some(chosen) = &g.language {
            let label = w!(lang, SetLanguage);
            let options = [w!(lang, SetLanguageWindows, language = &w!(lang, SetEnglish)), w!(lang, SetEnglish)];
            let refs: Vec<&str> = options.iter().map(String::as_str).collect();
            let i = if chosen.is_some() { 1 } else { 0 };
            if let Some(i) = super::parts::drop_line(ui, "settings-language", &label, None, &refs, i) {
                self.port.act(Act::Language(if i == 0 { None } else { Some("en".into()) }));
            }
        }
        group(ui, w!(lang, SetSoundGroup));
        if let Some(mode) = g.what_plays {
            let some = mode == WhatPlays::OnlySentApps;
            // What the switch does by itself, then what the person does in Windows.
            let help = w!(lang, SetSomeAppsRest);
            if let Some(on) = setting(ui, &w!(lang, SetOnlySomeApps), Some(help), some) {
                self.just_turned_off_apps = !on;
                self.port.act(Act::WhatPlays(if on { WhatPlays::OnlySentApps } else { WhatPlays::Everything }));
            }
            if some {
                selected_apps_silence(ui, lang, matches!(g.start_at_sign_in, Some(Ok(true))));
                if let Some(line) = open_apps_line(snap) { sentence(ui, &line); }
            }
            if let Some(routing) = snap.scene.situation.confirm_under_routing.filter(|_| !some) {
                if let crate::model::panel::About::Question(q) = &snap.panel.about {
                    if routing == RoutingQuestion::TakePlayback {
                        let theme = crate::ui::theme::Theme::of(ui.ctx());
                        ui.label(crate::surface::grid::box_title(ui, &q.title, ui.available_width(), &theme));
                    } else {
                        sentence(ui, &q.title);
                    }
                    sentence(ui, &q.sentence);
                    super::parts::buttons(ui, |ui| {
                        for answer in [&q.yes, &q.no] {
                            if page_button(&answer.label).target(&answer.command).show(ui).clicked() {
                                ask(Ask::Command(answer.command.clone()));
                            }
                        }
                    });
                }
            }
            let nothing_to_choose = some && snap.scene.situation.standing.contains(&crate::model::situation::Standing::OutputMissing);
            if nothing_to_choose {
                // The device to choose in Windows is missing: in place of
                // that step and its button, the way to put the device back.
                let note = crate::model::notes::repair(&snap.scene);
                sentence(ui, &note.title);
                sentence(ui, &note.sentence);
                if let Some(a) = &note.button {
                    if page_button(&a.label).target(&a.command).show(ui).clicked() {
                        ask(match &a.command {
                            crate::model::Command::Open(page) => Ask::Open(page.clone()),
                            command => Ask::Command(command.clone()),
                        });
                    }
                }
            } else if some {
                sentence(ui, &w!(lang, SetSomeAppsHelp));
            }
            if !some && self.just_turned_off_apps {
                sentence(ui, &w!(lang, SetSomeAppsStillSet));
            }
            if !nothing_to_choose && page_button(&w!(lang, ChooseApps)).show(ui).clicked() { ask(Ask::Open(Open::VolumeMixer)); }
            gap(ui);
        }
        if let Some(on) = g.play_calls.filter(|_| g.what_plays != Some(WhatPlays::OnlySentApps)) {
            if let Some(on) = setting(ui, &w!(lang, SetPlayCalls), Some(w!(lang, SetCallsHelp)), on) { self.port.act(Act::PlayCalls(on)); }
            gap(ui);
        }
        if let Some(on) = switch_line(ui, &w!(lang, SetQuietSwitch), g.switch_back_after_quiet) { self.port.act(Act::SwitchBackAfterQuiet(on)); }
        gap(ui);
        if !g.shortcuts.as_ref().is_some_and(|k| k.on) || !ui.input(|i| i.focused) {
            self.end_recording();
        }
        if let Some(k) = &g.shortcuts {
            let label = w!(lang, SetShortcutsSwitch);
            let focus = std::mem::take(&mut self.focus_shortcuts);
            let changed = crate::settings::widgets::switch_row(ui, &label, None, k.on, focus);
            crate::settings::widgets::note(ui, &w!(lang, SetKeysHelp));
            if let Some(on) = changed {
                self.port.act(Act::Shortcuts(on));
                if !on { self.end_recording(); }
            }
            if k.on { self.shortcuts(ui, lang, k); }
            gap(ui);
        }
        group(ui, w!(lang, SetNetworkGroup));
        super::devices::listening_choices(ui, self.port.as_ref(), &p);
        for r in p.refused.iter().flatten() {
            // One that asked while no speaker played is listed beside none.
            let (id, name) = r.group_of.as_ref().map_or(("", ""), |(id, name)| (id.as_str(), name.as_str()));
            let device = super::devices::device(r.name.as_deref(), &r.address, id, false, &p, snap);
            if super::devices::refused(ui, lang, &device, r.at, name, page_button) {
                self.port.act(Act::Allow { address: r.address.clone(), speaker: id.into(), until_close: super::devices::until_close(&device, id) });
            }
        }
        for a in &p.permissions {
            let d = super::devices::device(a.device.name.as_deref(), &a.device.address, &a.speaker, true, &p, snap);
            let stop = if a.unsaved {
                retry_revocation(ui, lang, a)
            } else {
                super::devices::allowed(ui, lang, d, &a.speaker_name, None, page_button, None) == super::devices::AllowedClick::StopAllowing
            };
            if stop { self.port.act(Act::StopAllowing { address: a.device.address.clone(), speaker: a.speaker.clone() }); }
        }
        if !p.blocked.is_empty() {
            gap(ui);
            crate::settings::widgets::strong(ui, &w!(lang, ListeningBlockedList), crate::ui::theme::size::BODY);
            for d in &p.blocked {
                let device = d.name.clone().unwrap_or_else(|| w!(lang, ListeningUnnamed, address = &d.address));
                ui.push_id(("blocked", &d.address), |ui| {
                    if control_line(ui, &w!(lang, ListeningBlocked, device = &device), None, |ui| page_button(&w!(lang, ListeningAllowAgain)).show(ui).clicked()) {
                        self.port.act(Act::AllowAgain(d.address.clone()));
                    }
                });
            }
        }
        gap(ui);
        if let Some(offer) = ma.offer {
            if let Some(on) = setting(ui, &w!(lang, SetMaOffer), (!offer).then(|| w!(lang, SetMaHelp)), offer) {
                self.port.act(Act::OfferToMa(on));
                if on { ask(Ask::Open(Open::MusicAssistantSettings)); }
            }
            if offer {
                use crate::model::text::Key;
                let state = match super::music_assistant::state_key(&ma) {
                    Key::SetMaStateFailed => Some(w!(lang, SetMaStateFailed)),
                    Key::SetMaPairingPaused => Some(w!(lang, SetMaPairingPaused)),
                    Key::SetMaStateNotConnected => Some(w!(lang, SetMaNotConnectedNow)),
                    Key::SetMaStateSettingUp => Some(w!(lang, SetMaSetupUnfinished)),
                    _ => None,
                };
                if let Some(line) = state { sentence(ui, &line); }
                if page_link(&w!(lang, MaGear)).show(ui).clicked() { ask(Ask::Open(Open::MusicAssistantSettings)); }
            }
            gap(ui);
        }
        if let Some(phone) = &p.phone {
            if let Some(on) = setting(ui, &w!(lang, SetPhone), Some(w!(lang, SetPhoneHelp)), phone.on) {
                self.port.act(Act::Phone(on));
                self.show_phone_link = on;
            }
            if let Some(why) = &phone.problem { marked(ui, Mark::Error, Tone::Red, why, &[]); }
            if phone.off_unsaved && !phone.on {
                super::devices::save_again(ui, self.port.as_ref(), &w!(lang, SetPhoneOffUnsaved));
            }
            if let (true, Some(link)) = (phone.on, &phone.link) {
                match &phone.moved {
                    Some(why) if phone.moved_unsaved => super::devices::save_again(ui, self.port.as_ref(), why),
                    Some(why) => { marked(ui, Mark::Warning, Tone::Amber, why, &[]); }
                    None => {}
                }
                if self.show_phone_link || phone.moved.is_some() {
                    crate::settings::phone_qr::show(ui, link);
                    ui.add(egui::Label::new(link.as_str()).selectable(true).wrap());
                } else if page_button(&w!(lang, SetShowPhoneCode)).show(ui).clicked() {
                    self.show_phone_link = true;
                }
                crate::settings::widgets::note(ui, &w!(lang, SetPhoneLinkLine));
                super::parts::buttons(ui, |ui| {
                    crate::settings::widgets::copy_button(ui, &mut self.st, "phone-link", &w!(lang, SetCopyLink), &w!(lang, SetCopied), link);
                    if page_button(&w!(lang, SetNewLink)).show(ui).clicked() {
                        self.port.act(Act::NewLink);
                        self.show_phone_link = true;
                        self.st.copied = None;
                    }
                });
            }
            gap(ui);
        }
        if let Some(api) = &p.api {
            if let Some(on) = setting(ui, &w!(lang, SetApi), Some(w!(lang, SetApiHelp)), api.on) {
                self.key_replaced = None;
                self.port.act(Act::Api(on));
            }
            if api.off_unsaved { super::devices::save_again(ui, self.port.as_ref(), &w!(lang, SetScriptsOffUnsaved)); }
            if api.on && !api.usable {
                // On, and no key scripts can use: the one saved for them
                // can't be read here. The way out is a new one.
                marked(ui, Mark::Error, Tone::Red, &w!(lang, SetApiNoKey), &[]);
                if page_button(&w!(lang, SetNewKey)).show(ui).clicked() {
                    self.port.act(Act::NewKey);
                    self.key_replaced = self.port.privacy().api.filter(|a| a.usable).map(|_| true);
                    self.st.copied = None;
                }
            } else if let (true, Some(key)) = (api.on, &api.key) {
                match &api.moved {
                    Some(why) if api.moved_unsaved => super::devices::save_again(ui, self.port.as_ref(), why),
                    Some(why) => { marked(ui, Mark::Warning, Tone::Amber, why, &[]); }
                    None => {}
                }
                // The port isn't always 5901: scripts are given the one in use.
                plain(ui, &w!(lang, ApiAddress, address = &api.address));
                super::parts::buttons(ui, |ui| {
                    crate::settings::widgets::copy_button(ui, &mut self.st, "api-key", &w!(lang, SetCopyKey), &w!(lang, SetCopied), key);
                    if page_button(&w!(lang, SetNewKey)).show(ui).clicked() {
                        self.port.act(Act::NewKey);
                        self.key_replaced = self.port.privacy().api.and_then(|a| a.key).map(|current| current != *key);
                        self.st.copied = None;
                    }
                });
                match self.key_replaced {
                    Some(true) => plain(ui, &w!(lang, SetKeyNew)),
                    Some(false) => { marked(ui, Mark::Error, Tone::Red, &w!(lang, SetKeyUnchanged), &[]); }
                    None => crate::settings::widgets::note(ui, &w!(lang, SetApiKeyLine)),
                }
                if page_link(&w!(lang, SetApiHow)).icon(Icon::External).show(ui).clicked() { self.port.act(Act::OpenApiHelp); }
            }
            gap(ui);
        }

        thin(ui);
        super::parts::buttons(ui, |ui| {
            if page_link(&w!(lang, SetReportProblem)).show(ui).clicked() { super::open_dialog(&self.port, Dialog::Report(ReportDialog::for_speaker(snap.scene.situation.place_speaker())), ask); }
            // Room between two links, which otherwise read as one phrase.
            ui.add_space(12.0);
            if page_link(&w!(lang, SetNavAbout)).show(ui).clicked() { ask(Ask::View(Box::new(AboutView::new(self.port.clone())))); }
        });
        let some = g.what_plays.map_or(snap.scene.situation.only_some_apps, |mode| mode == WhatPlays::OnlySentApps);
        let label = crate::model::by_clock::quit_label(&snap.scene, some);
        if page_button(&label).show(ui).clicked() { ask(Ask::Command(crate::model::Command::Quit)); }
        thin(ui);
        self.advanced.show(ui, self.port.as_ref());
    }
}

pub(super) fn open_apps_line(snap: &Snapshot) -> Option<String> {
    let apps = snap.scene.apps_on_ours.as_ref()?;
    Some(if apps.is_empty() { w!(snap.lang, SetSomeAppsOpenNone) }
         else { w!(snap.lang, SetSomeAppsOpen, apps = &apps.join(", ")) })
}

pub(super) fn selected_apps_silence(ui: &mut Ui, lang: crate::model::text::Lang, starts_at_sign_in: bool) {
    let line = if starts_at_sign_in { w!(lang, SetSomeAppsSilent) } else { w!(lang, SetSomeAppsSilentSignIn) };
    marked(ui, Mark::Warning, Tone::Secondary, &line, &[]);
}

pub(super) fn retry_revocation(ui: &mut Ui, lang: crate::model::text::Lang, a: &ListeningPermission) -> bool {
    let who = a.device.name.as_deref().map_or_else(|| a.device.address.clone(), |n| w!(lang, ListeningNamed, name = n, address = &a.device.address));
    control_line(ui, &w!(lang, ListeningUnsaved, device = &who), None, |ui| page_button(&w!(lang, ListeningRetry)).show(ui).clicked())
}

impl SettingsView {
    fn shortcuts(&mut self, ui: &mut Ui, lang: crate::model::text::Lang, k: &Shortcuts) {
        // Keep filtering releases of a shortcut that was just accepted.
        if self.recording.is_none() { self.record(ui); }
        let lines =
            [(w!(lang, SetShortcutRemove, ms = 25u32), words::shortcut_name(&k.remove), k.status[0]), (w!(lang, SetShortcutAdd, ms = 25u32), words::shortcut_name(&k.add), k.status[1])];
        let failure = |status| match status {
            crate::platform::KeyStatus::Registered => None,
            crate::platform::KeyStatus::Taken => Some(w!(lang, SetShortcutTaken)),
            crate::platform::KeyStatus::Rejected => Some(w!(lang, SetShortcutRejected)),
        };
        for (i, (what, keys, status)) in lines.iter().enumerate() {
            if self.recording == Some(i) {
                let prompt = match &self.rejected_keys {
                    Some(RejectedKeys::NeedsModifier(keys)) => w!(lang, SetNeedsCtrlOrAlt, keys = keys, what = what),
                    Some(RejectedKeys::Shift) => w!(lang, SetShiftKeptForLargeStep, what = what),
                    Some(RejectedKeys::Windows(keys)) => w!(lang, SetPressOtherKeysFor, keys = keys, what = what),
                    Some(RejectedKeys::OtherShortcut(keys)) => w!(lang, SetKeysAlreadyFor, keys = keys, other = &lines[1 - i].0, what = what),
                    None => w!(lang, SetPressKeysFor, what = what),
                };
                let id = ui.make_persistent_id(("shortcut-recorder", i));
                let start = ui.cursor().min;
                let label = ui.scope(|ui| sentence(ui, &prompt)).response.rect;
                let r = ui.interact(egui::Rect::from_min_max(start, label.max), id, egui::Sense::focusable_noninteractive());
                r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, &prompt));
                if std::mem::take(&mut self.focus_recorder) { r.request_focus(); }
                let tab = ui.input(|i| i.key_pressed(egui::Key::Tab));
                if r.has_focus() && !tab {
                    ui.memory_mut(|m| m.set_focus_lock_filter(id, egui::EventFilter { escape: true, horizontal_arrows: true, vertical_arrows: true, ..Default::default() }));
                    if crate::ui::look::look(ui, &r).focused {
                        crate::ui::theme::focus_ring(ui.painter(), r.rect, 2.0, true, &crate::ui::theme::Theme::of(ui.ctx()));
                    }
                    self.record(ui);
                } else {
                    self.end_recording();
                }
                continue;
            }
            let line = w!(lang, SetShortcutLine, what = what, keys = keys);
            let (mark, tone, line) = match failure(*status) {
                Some(message) => (Mark::Warning, Tone::Amber, format!("{line}. {message}")),
                None => (Mark::Done, Tone::Secondary, line),
            };
            let label = w!(lang, SetChangeKeys);
            let spoken = w!(lang, SetChangeShortcutSpoken, what = what);
            if crate::ui::text::Para::new(&line).mark(mark).tone(tone).size(crate::ui::theme::size::SECONDARY)
                .named_link(&label, &spoken).show(ui).is_some() { self.start_recording(i); }
        }
        let large = w!(lang, SetHoldForLarge, key = &k.larger, ms = 100u32);
        if let Some(message) = failure(k.status[2]) {
            marked(ui, Mark::Warning, Tone::Amber, &format!("{large} {message}"), &[]);
        } else {
            sentence(ui, &large);
        }
    }

    fn record(&mut self, ui: &mut Ui) {
        let mut presses = Vec::new();
        ui.input_mut(|input| input.events.retain(|event| {
            if let egui::Event::Key { key, pressed, repeat, modifiers, .. } = event {
                if self.held_shortcut == Some(*key) && (!pressed || *repeat) {
                    if !pressed { self.held_shortcut = None; }
                    return false;
                }
                let navigation = matches!(key, egui::Key::Tab | egui::Key::Enter | egui::Key::Space |
                    egui::Key::ArrowLeft | egui::Key::ArrowRight | egui::Key::ArrowUp | egui::Key::ArrowDown);
                if self.recording.is_some() && *key != egui::Key::Tab && *pressed && (!navigation || modifiers.ctrl || modifiers.alt) {
                    if !repeat { presses.push((*key, *modifiers)); }
                    return false;
                }
            }
            true
        }));
        if !presses.is_empty() {
            ui.ctx().request_discard("show the result of recording a shortcut");
        }
        for (key, modifiers) in presses {
            if self.recording.is_none() { break; }
            self.record_press(key, modifiers);
        }
    }

    pub(super) fn start_recording(&mut self, index: usize) {
        if self.recording.is_none() { self.port.act(Act::RecordShortcuts(true)); }
        self.rejected_keys = None;
        self.recording = Some(index);
        self.focus_recorder = true;
    }

    pub(super) fn record_press(&mut self, key: egui::Key, m: egui::Modifiers) {
        if key == egui::Key::Escape {
            self.end_recording();
            return;
        }
        if m.shift {
            self.rejected_keys = Some(RejectedKeys::Shift);
            return;
        }
        let mut keys = Vec::new();
        if m.ctrl {
            keys.push("Ctrl".to_string());
        }
        if m.alt {
            keys.push("Alt".to_string());
        }
        if self.port.windows_key_down() {
            keys.push("Win".to_string());
        }
        let name = match key {
            egui::Key::ArrowLeft => "Left",
            egui::Key::ArrowRight => "Right",
            egui::Key::ArrowDown => "Down",
            egui::Key::ArrowUp => "Up",
            egui::Key::PageDown => "Page Down",
            egui::Key::PageUp => "Page Up",
            egui::Key::Backtick => "`",
            egui::Key::Minus => "-",
            egui::Key::Quote => "'",
            egui::Key::Copy | egui::Key::Cut | egui::Key::Paste => return,
            _ => key.symbol_or_name(),
        };
        keys.push(name.to_string());
        let Some(index) = self.recording else { return };
        if !m.ctrl && !m.alt {
            self.rejected_keys = Some(RejectedKeys::NeedsModifier(words::shortcut_name(&keys)));
            return;
        }
        let Some(current) = self.port.general().shortcuts else { self.end_recording(); return };
        let mut candidate = [current.remove, current.add];
        candidate[index] = keys.clone();
        if candidate[0] == candidate[1] {
            self.rejected_keys = Some(RejectedKeys::OtherShortcut(words::shortcut_name(&keys)));
            return;
        }
        let mut probe = [Vec::new(), Vec::new()];
        probe[index] = keys.clone();
        if !self.port.accepts_shortcuts(&crate::platform::DelayKeys(probe)) {
            self.rejected_keys = Some(RejectedKeys::Windows(words::shortcut_name(&keys)));
            return;
        }
        self.held_shortcut = Some(key);
        self.port.act(Act::ShortcutKeys(crate::platform::DelayKeys(candidate)));
        self.end_recording();
    }
}
