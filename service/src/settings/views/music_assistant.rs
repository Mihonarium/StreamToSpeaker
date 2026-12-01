//! Music Assistant's view, from the *›* at the end of its row or from
//! Settings: whether this PC is offered to it, the three steps that tick
//! themselves (or, once set up, that it isn't connected), what a Music
//! Assistant on another network needs, its code, the name this PC appears
//! as.

use std::sync::Arc;

use egui::Ui;

use crate::model::Snapshot;
use crate::sendspin::source::PortRefusal;
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::ui::button::Button;
use crate::ui::text::{Mark, Tone};

use super::parts::{field_line, marked, page_link, sentence, sentence_links, switch_line, thin};
use crate::settings::port::*;
use crate::settings::widgets::{step, StepMark};
use crate::settings::words::{self, w};
use crate::settings::{PageState, SettingsPort};

pub struct MusicAssistantView {
    port: Arc<dyn SettingsPort>,
    pub(super) st: PageState,
    pub(super) unpairing: Option<String>,
    /// What a Music Assistant on another network needs, and when it was
    /// last asked for (in the window's seconds).
    check: super::delay_check::DelayCheck,
    elsewhere: Option<(f64, Option<Elsewhere>)>,
}

impl MusicAssistantView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        MusicAssistantView { port, check: Default::default(), st: PageState::default(), elsewhere: None, unpairing: None }
    }

    fn paired_lines(&mut self, ui: &mut Ui, lang: crate::model::text::Lang, v: &MaView) {
        for (id, name) in &v.paired_with {
            let duplicate = v.paired_with.iter().any(|(other, label)| other != id && label == name);
            let label = if duplicate {
                match &v.connected_at {
                    Some((peer, address)) if peer == id => w!(lang, SetMaServerAt, server = name, address = &address.to_string()),
                    _ => w!(lang, SetMaServerId, server = name, id = id),
                }
            } else {
                name.clone()
            };
            ui.push_id(id, |ui| {
                if self.unpairing.as_ref() == Some(id) {
                    sentence(ui, &w!(lang, SetMaUnpairQuestion, server = &label));
                    super::parts::buttons(ui, |ui| {
                        if Button::standard(&w!(lang, SetMaUnpair)).show(ui).clicked() {
                            self.port.act(Act::Unpair(id.clone()));
                            self.unpairing = None;
                        }
                        if Button::standard(&w!(lang, SetCancel)).show(ui).clicked() { self.unpairing = None; }
                    });
                } else if sentence_links(ui, &w!(lang, SetMaPaired, server = &label), &[&w!(lang, SetMaUnpair)]).is_some() {
                    self.unpairing = Some(id.clone());
                }
            });
        }
    }

    /// With what a Music Assistant on another network needs shown
    /// (pictures and tests).
    pub fn with_elsewhere_open(mut self) -> Self {
        self.st.open.insert(ELSEWHERE.into());
        self
    }

    /// While Music Assistant hasn't found this PC: *Music Assistant on
    /// another network?*, which opens what it needs there in place.
    fn elsewhere_part(&mut self, ui: &mut Ui, lang: crate::model::text::Lang) {
        if page_link(&w!(lang, SetMaElsewhere)).show(ui).clicked() {
            self.st.toggle(ELSEWHERE);
        }
        if !self.st.is_open(ELSEWHERE) {
            return;
        }
        // Asked again every few seconds, not at every frame: it lists this
        // PC's network adapters.
        let now = ui.input(|i| i.time);
        if self.elsewhere.as_ref().is_none_or(|(at, _)| now - at > 3.0 || now < *at) {
            self.elsewhere = Some((now, self.port.music_assistant_elsewhere()));
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(3));
        let Some((_, Some(e))) = &self.elsewhere else { return };
        for line in elsewhere_lines(lang, e) {
            sentence(ui, &line);
        }
        if let Some(address) = e.addresses.first() {
            crate::settings::widgets::copy_button(ui, &mut self.st, "ma-address", &w!(lang, SetCopyAddress), &w!(lang, SetCopied), address);
        }
    }
}

/// The key of the open *Music Assistant on another network?*.
const ELSEWHERE: &str = "ma-elsewhere";

/// What a Music Assistant on another network is told, in order: how it
/// finds this PC there, why this PC doesn't listen where it connects
/// (when it doesn't), and the address to give it.
fn elsewhere_lines(lang: crate::model::text::Lang, e: &Elsewhere) -> Vec<String> {
    let (port, wanted) = (e.port, e.wanted);
    let mut lines = vec![w!(lang, SetMaElsewhereLine, port = wanted)];
    if port != wanted {
        lines.push(match &e.refused {
            Some(PortRefusal::InUse) => w!(lang, SetMaPortInUse, wanted = wanted, port = port),
            Some(PortRefusal::StillClosing) => w!(lang, SetMaPortClosing, wanted = wanted, port = port),
            Some(PortRefusal::Unavailable(why)) => w!(lang, SetMaPortUnavailable, wanted = wanted, port = port, why = why),
            None => w!(lang, SetMaPortOther, wanted = wanted, port = port),
        });
    }
    match e.addresses.split_first() {
        None => lines.push(w!(lang, SetMaNoAddress)),
        Some((first, others)) => {
            lines.push(w!(lang, SetMaAddress, address = first));
            if !others.is_empty() {
                lines.push(w!(lang, SetMaOtherAddresses, addresses = &others.join(", ")));
            }
        }
    }
    lines
}

/// Where the set-up stands, in a few words for the bar.
pub(super) fn state_key(v: &MaView) -> crate::model::text::Key {
    use crate::model::text::Key::*;
    match v.offer {
        None | Some(false) => SetMaStateOff,
        Some(true) if v.failed.is_some() => SetMaStateFailed,
        Some(true) if v.paused && !v.paired_connection && v.paired_with.is_empty() => SetMaPairingPaused,
        Some(true) if !v.paired_with.is_empty() && v.found_by.is_none() => SetMaStateNotConnected,
        Some(true) if v.paired_connection && v.played.is_some() => SetMaStateReady,
        Some(true) => SetMaStateSettingUp,
    }
}

fn state_words(lang: crate::model::text::Lang, v: &MaView) -> String {
    words::tr(lang, state_key(v), &[])
}

impl ViewContent for MusicAssistantView {
    fn bar(&self, _snap: &Snapshot) -> ViewBar {
        let lang = self.port.lang();
        let v = self.port.music_assistant();
        ViewBar { title: w!(lang, MaName), line: Some(state_words(lang, &v)), button: None }
    }

    fn hidden(&mut self) { self.check = Default::default(); }

    fn page_input(&mut self, ui: &Ui) { self.check.page_input(ui); }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 8.0;
        let v = self.port.music_assistant();
        let id = crate::model::SpeakerId::music_assistant();
        let name = w!(lang, MaName);
        if let Some(way) = snap.scene.speaker(&id).and_then(|s| s.ways.first()) {
            if matches!(way.delay.from, crate::model::facts::DelayFrom::Measured(_)) {
                sentence(ui, &w!(lang, SetMatchedResult, speaker = &name, delay = &crate::model::panel::delay_figure(lang, way.delay)));
            }
        }
        self.check.show(ui, snap, &id, &name, self.port.as_ref(), ask);
        sentence(ui, &w!(lang, SetMaLeadExperimental));
        let Some(offer) = v.offer else {
            marked(ui, Mark::Info, Tone::Secondary, &w!(lang, SetMaOffForRun), &[]);
            return;
        };
        if let Some(on) = switch_line(ui, &w!(lang, SetMaOffer), offer) {
            self.port.act(Act::OfferToMa(on));
        }
        if let Some(why) = &v.failed {
            marked(ui, Mark::Error, Tone::Red, &w!(lang, SetMaFailed, why = why), &[]);
        }
        if !offer {
            sentence(ui, &w!(lang, SetMaOfferLine));
            return;
        }
        if v.paused && marked(ui, Mark::Warning, Tone::Primary, &w!(lang, SetMaPausedBoth), &[&w!(lang, SetMaAllowAgain)]).is_some() {
            self.port.act(Act::AllowPairingAgain);
        }
        let pairing_paused = state_key(&v) == crate::model::text::Key::SetMaPairingPaused;
        if !pairing_paused { thin(ui); }
        let pc = v.previous_name.as_deref().unwrap_or(&v.appears_as);
        let connected = v.found_by.is_some();
        let paired = !v.paired_with.is_empty();
        let played = v.paired_connection && v.played.is_some();
        if v.failed.is_some() {
            sentence(ui, &w!(lang, SetMaRetryOffer));
            self.paired_lines(ui, lang, &v);
        } else if paired && !connected {
            // Set up earlier and not connected now. The steps would show a
            // later one done under an earlier one that isn't, so the view
            // says what holds in plain lines.
            sentence(ui, &w!(lang, SetMaNotConnected));
            public_network(ui, lang, &v, ask);
            self.elsewhere_part(ui, lang);
            self.paired_lines(ui, lang, &v);
        } else if !pairing_paused {
            let mark = |done: bool, current: bool| {
                if done {
                    StepMark::Done
                } else if current {
                    StepMark::Current
                } else {
                    StepMark::Later
                }
            };
            step(ui, 1, mark(connected, !connected), &w!(lang, SetMaStep1), |ui| match &v.found_by {
                Some(server) => sentence(ui, &w!(lang, SetMaFound, server = server, pc = pc)),
                None => {
                    sentence(ui, &w!(lang, SetMaStep1Line, pc = pc));
                    public_network(ui, lang, &v, ask);
                    self.elsewhere_part(ui, lang);
                }
            });
            step(ui, 2, mark(v.paired_connection, connected && !v.paired_connection), &w!(lang, SetMaStep2), |ui| {
                if paired { self.paired_lines(ui, lang, &v); }
                if !v.paired_connection && !v.paused {
                    let how = w!(lang, SetMaStep2Line, pc = pc);
                    if let Some((code, left)) = &v.code {
                        sentence(ui, &format!("{how} {}", w!(lang, SetMaTypeCode)));
                        code_box(ui, lang, &mut self.st, code, *left);
                    } else {
                        sentence(ui, &how);
                    }
                }
            });
            step(ui, 3, mark(played, v.paired_connection && !played), &w!(lang, SetMaStep3), |ui| match v.played.filter(|_| v.paired_connection) {
                Some(Some(d)) => sentence(ui, &w!(lang, SetMaPlayedOn, date = &words::date(lang, d))),
                Some(None) => sentence(ui, &w!(lang, SetMaPlayed)),
                None if v.paired_connection && v.picked => sentence(ui, &w!(lang, SetMaPickedWaiting)),
                None => {
                    sentence(ui, &w!(lang, SetMaStep3Line, pc = pc));
                    if v.paired_connection && Button::standard(&w!(lang, SetMaPickHere)).show(ui).clicked() {
                        ask(Ask::Command(crate::model::Command::Switch { place: crate::model::state::Place::MusicAssistant, way: None }));
                    }
                }
            });
            if connected && paired && played {
                sentence(ui, &w!(lang, SetMaAllDone));
            }
        }
        thin(ui);
        if let Some(n) = field_line(ui, &mut self.st, "appears-as", &w!(lang, SetMaAppearsAs), &v.appears_as) {
            if !n.is_empty() {
                self.port.act(Act::AppearsAs(n));
            }
        }
        if v.previous_name.is_some() { sentence(ui, &w!(lang, SetMaRenameWhen)); }
        sentence(ui, &w!(lang, SetMaDelayLine));
        if let Some(token) = &v.token {
            thin(ui);
            sentence(ui, &w!(lang, SetMaTokenLine));
            if self.st.token_shown { crate::settings::widgets::mono(ui, token); }
            super::parts::buttons(ui, |ui| {
                crate::settings::widgets::copy_button(ui, &mut self.st, "ma-token", &w!(lang, SetCopyToken), &w!(lang, SetCopied), token);
                let label = if self.st.token_shown { w!(lang, SetHideToken) } else { w!(lang, SetShowToken) };
                if Button::standard(&label).show(ui).clicked() {
                    self.st.token_shown = !self.st.token_shown;
                }
            });
        }
    }

    fn holds_unused_text(&self) -> bool {
        let shown = self.port.music_assistant().appears_as;
        self.st.typing.get("appears-as").is_some_and(|t| t.trim() != shown)
    }
}

/// While Music Assistant isn't connected: that Windows treats the network
/// as public, where it does. Music Assistant has to reach this PC.
fn public_network(ui: &mut Ui, lang: crate::model::text::Lang, v: &MaView, ask: &mut dyn FnMut(Ask)) {
    let Some(network) = &v.public_network else { return };
    if marked(ui, Mark::Warning, Tone::Primary, &w!(lang, SetMaPublicLine, network = network), &[&w!(lang, SetOpenNetworkSettings)]).is_some() {
        ask(Ask::Open(crate::model::command::Open::NetworkSettings));
    }
}

/// The code to type in Music Assistant, large, with *Copy* and the time it
/// has left.
fn code_box(ui: &mut Ui, lang: crate::model::text::Lang, st: &mut PageState, code: &str, left: Option<u32>) {
    let t = crate::ui::theme::Theme::of(ui.ctx());
    egui::Frame::none().fill(t.c.accent_soft).rounding(6.0).inner_margin(egui::Margin::symmetric(12.0, 8.0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let g = ui.painter().layout_no_wrap(crate::settings::common::spaced_code(code), t.strong(26.0), t.c.text);
            let (r, _) = ui.allocate_exact_size(g.size(), egui::Sense::hover());
            ui.painter().galley(r.min, g, t.c.text);
            crate::settings::widgets::copy_button(ui, st, "ma-code", &w!(lang, SetCopy), &w!(lang, SetCopied), code);
            if let Some(s) = left {
                ui.add(
                    egui::Label::new(egui::RichText::new(words::left(lang, s)).font(t.font(crate::ui::theme::size::CAPTION)).color(t.c.text_secondary))
                        .extend(),
                );
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::text::Lang;

    fn on(port: u16, refused: Option<PortRefusal>, addresses: &[&str]) -> Vec<String> {
        let e = Elsewhere { addresses: addresses.iter().map(|a| a.to_string()).collect(), port, wanted: 8928, refused };
        elsewhere_lines(Lang::English, &e)
    }

    #[test]
    fn music_assistant_elsewhere_is_told_where_to_put_this_pcs_address() {
        let text = on(8928, None, &["192.168.1.20", "10.0.0.5"]);
        assert!(text[0].contains("“Manual IP addresses for discovery”") && text[0].contains("port 8928"), "{}", text[0]);
        assert_eq!(text[1], "This PC’s address: 192.168.1.20");
        assert!(text[2].ends_with("use that one’s address instead: 10.0.0.5."), "{}", text[2]);
        // Nothing says an entry may carry a port.
        assert!(text.iter().all(|t| !t.contains(":8928")));
        assert_eq!(on(8928, None, &["192.168.1.20"]).len(), 2);
        assert_eq!(on(8928, None, &[])[1], "This PC has no network address right now.");
    }

    #[test]
    fn a_port_this_pc_couldnt_have_is_said_with_what_to_do() {
        // Another program holds it: named, with what to do; the address
        // stays shown.
        let text = on(50123, Some(PortRefusal::InUse), &["192.168.1.20"]);
        assert!(text[1].contains("is in use by another program, so this PC listens on port 50123"), "{}", text[1]);
        assert!(text[1].contains("close the program that uses port 8928"), "{}", text[1]);
        assert_eq!(text[2], "This PC’s address: 192.168.1.20");
        // Refused for another reason (a range Windows reserved): no culprit,
        // nothing to close, the system's words.
        let reserved = PortRefusal::Unavailable("An attempt was made to access a socket … (os error 10013)".into());
        let text = on(50123, Some(reserved), &["192.168.1.20"]);
        assert!(text[1].contains("can’t be used on this PC right now") && text[1].contains("listens on port 50123"), "{}", text[1]);
        assert!(text[1].ends_with("(os error 10013)") && !text[1].contains("program") && !text[1].contains("close"), "{}", text[1]);
        // Its own port, not free yet after a quick off and on: no other
        // program is blamed.
        let text = on(50123, Some(PortRefusal::StillClosing), &["192.168.1.20"]);
        assert!(text[1].contains("wasn’t free yet when this was turned on again"), "{}", text[1]);
        assert!(text[1].contains("off and on again") && !text[1].contains("program"), "{}", text[1]);
        // On its usual port, nothing about ports.
        assert!(on(8928, None, &["192.168.1.20"]).iter().all(|t| !t.contains("listens on")));
    }
}
