//! Finding a missing speaker, from network and visibility checks to adding its address.

use std::sync::Arc;

use egui::Ui;

use crate::model::situation::RowState;
use crate::model::Snapshot;
use crate::shell::{Ask, ViewBar, ViewContent};
use crate::ui::button::Button;
use crate::ui::inputs::{Choice, TextField};
use crate::ui::text::{Mark, Tone};

use super::parts::{control_line, gap, marked, plain, sentence, thin};
use crate::settings::port::*;
use crate::settings::widgets::{check_line, Found as Mark2};
use crate::settings::words::{self, w};
use crate::settings::SettingsPort;

pub struct MissingView {
    port: Arc<dyn SettingsPort>,
    address: String,
    /// *Add* was pressed: a speaker found one way is added at once.
    adding: bool,
    /// The way chosen when two answered.
    way: Option<Way>,
    /// The details typed by hand: shown, AirPlay or UPnP, port,
    /// description address.
    by_hand: bool,
    airplay: bool,
    pub(super) port_typed: String,
    description: String,
    /// The name of the speaker last added, for the line that says so.
    pub(super) added: Option<String>,
    /// The speaker last added was one of the ways that answered at its
    /// address: *Add* looks the address up again, for the other way.
    other_way: bool,
    /// Put the keyboard in the address field (opened to add a speaker).
    focus_address: bool,
    focus_networks: bool,
    target: Option<crate::model::SpeakerId>,
}

impl MissingView {
    pub fn new(port: Arc<dyn SettingsPort>) -> Self {
        port.act(Act::ResetProbe);
        MissingView {
            port,
            address: String::new(),
            adding: false,
            way: None,
            by_hand: false,
            airplay: true,
            port_typed: String::new(),
            description: String::new(),
            added: None,
            other_way: false,
            focus_address: false,
            focus_networks: false,
            target: None,
        }
    }

    pub fn for_target(mut self, target: Option<crate::model::SpeakerId>) -> Self {
        self.target = target;
        self
    }

    /// Opened to add a speaker by its address: the keyboard in its field.
    pub fn to_add(mut self) -> Self {
        self.focus_address = true;
        self
    }

    pub fn to_networks(mut self) -> Self {
        self.focus_networks = true;
        self
    }

    /// With an address typed (pictures and tests).
    pub fn with_address(mut self, address: &str) -> Self {
        self.address = address.into();
        self
    }

    /// With the fields for the details by hand open (pictures).
    pub fn by_hand(mut self) -> Self {
        self.by_hand = true;
        self
    }

    /// With the fields for a UPnP speaker by hand open (pictures).
    pub fn by_hand_upnp(mut self) -> Self {
        self.by_hand = true;
        self.airplay = false;
        self
    }
}

impl ViewContent for MissingView {
    fn bar(&self, _snap: &Snapshot) -> ViewBar {
        ViewBar { title: w!(self.port.lang(), SpeakerMissing), ..Default::default() }
    }

    fn show(&mut self, ui: &mut Ui, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let lang = self.port.lang();
        ui.spacing_mut().item_spacing.y = 8.0;
        let v = self.port.speakers();
        if let Some(id) = &self.target {
            let name = snap.scene.speaker_name(id);
            let place = crate::model::Place::of_speaker(id);
            let row = snap.panel.list.rows.iter().find(|r| r.place == place);
            let state = row.map(|r| r.state).or_else(|| v.speakers.iter().chain(&v.hidden)
                .find(|r| r.id == id.as_str() && r.presence == Presence::CantPlay).map(|_| RowState::CantPlay));
            match state {
                Some(RowState::PairWaiting { found, of }) => pair_waiting(ui, lang, &name, found, of),
                Some(RowState::CantPlay) => {
                    check_line(ui, Mark2::Warning, &w!(lang, SpeakerCantPlay, speaker = &name), Some(&w!(lang, SetUnsupportedAirPlay)), |_| ());
                }
                None | Some(RowState::NotFound) => {
                    let details = self.port.speaker(id.as_str());
                    let last_seen = details.as_ref().and_then(|s| match s.row.presence {
                        Presence::NotFound { last_seen } => last_seen,
                        _ => None,
                    });
                    let manual = details.filter(|v| v.row.added_by_address).and_then(|v| v.details.address);
                    let (title, line) = match manual {
                        Some(address) => (w!(lang, SetMissingByAddress, speaker = &name, address = &address), w!(lang, SetMissingByAddressLine)),
                        None => (w!(lang, SetMissingNotFound, speaker = &name), w!(lang, SetMissingNotFoundLine)),
                    };
                    check_line(ui, Mark2::Warning, &title, Some(&line), |ui| {
                        if let Some(when) = last_seen {
                            sentence(ui, &w!(lang, SetMissingLastFound, when = &words::seen(lang, when)));
                        }
                    });
                }
                Some(RowState::NotResponding) => {
                    check_line(ui, Mark2::Warning, &w!(lang, SetMissingNotResponding, speaker = &name), None, |ui| {
                        if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &name)).max_width(ui.available_width()).show(ui).clicked() {
                            ask(Ask::Command(crate::model::Command::TryAgain(id.clone())));
                        }
                    });
                }
                Some(RowState::BlockedHere) => {
                    check_line(ui, Mark2::Warning, &w!(lang, BlockingHere, speaker = &name), None, |ui| {
                        if Button::standard(&w!(lang, TrySpeakerAgain, speaker = &name)).max_width(ui.available_width()).show(ui).clicked() {
                            ask(Ask::Command(crate::model::Command::TryAgain(id.clone())));
                        }
                    });
                    blocked_here_by(ui, lang);
                }
                Some(_) => {
                    check_line(ui, Mark2::Good, &w!(lang, SetMissingFoundAgain, speaker = &name), None, |ui| {
                        if let Some(cmd @ crate::model::Command::Switch { .. }) = row.and_then(|r| r.command.as_ref()) {
                            if Button::standard(&w!(lang, SwitchToSpeaker, speaker = &name)).max_width(ui.available_width()).show(ui).clicked() {
                                ask(Ask::Command(cmd.clone()));
                            }
                        }
                    });
                }
            }
        }
        for row in &snap.panel.list.rows {
            if let RowState::PairWaiting { found, of } = row.state {
                if !self.target.as_ref().is_some_and(|id| row.place == crate::model::Place::of_speaker(id)) {
                    pair_waiting(ui, lang, &row.name, found, of);
                }
            }
        }
        if self.target.is_none() { sentence(ui, &w!(lang, SetShowsUpWhen)); }
        if snap.scene.search.phase == crate::model::facts::SearchPhase::Off {
            sentence(ui, &w!(lang, SetFindSearchOff));
        } else {
            self.search(ui, snap, &v, ask);
        }
        // Hidden ones, and ones this app can't play to.
        if !v.hidden.is_empty() {
            thin(ui);
            sentence(ui, &w!(lang, SetHiddenFromList));
            for r in &v.hidden {
                let show = w!(lang, SetShow);
                let kind = words::kind_short(lang, &r.kind);
                let clicked = control_line(ui, &r.name, Some(&kind), |ui| {
                    Button::standard(&show).accessible_name(w!(lang, SetShowNamed, speaker = &r.name)).show(ui).clicked()
                });
                if clicked {
                    self.port.act(Act::ShowSpeaker(r.id.clone()));
                }
            }
        }
        let cant: Vec<&SpeakerRow> = v.speakers.iter().chain(v.hidden.iter()).filter(|r| r.presence == Presence::CantPlay && self.target.as_ref().is_none_or(|id| id.as_str() != r.id)).collect();
        if !cant.is_empty() {
            thin(ui);
            sentence(ui, &w!(lang, SetCantPlayHeading));
            for r in cant {
                let why = w!(lang, SetUnsupportedAirPlay);
                let line = w!(lang, SetKindStatus, kind = &words::kind_short(lang, &r.kind), status = &why);
                control_line(ui, &r.name, Some(&line), |_| ());
            }
        }
        thin(ui);
        plain(ui, &w!(lang, SetOtherKinds));
        sentence(ui, &w!(lang, KindsBluetooth));
        super::parts::open_sound_settings(ui, lang, ask);
        sentence(ui, &w!(lang, KindsCast));
        if let Some(on) = v.sendspin {
            let label = w!(lang, SetUseSendspin);
            let under = format!("{} {}", w!(lang, SetExperimentalCap), w!(lang, SetSendspinLine));
            let switched = crate::settings::widgets::switch_row(ui, &label, Some(&under), on, false);
            if let Some(on) = switched {
                self.port.act(Act::SendspinSpeakers(on));
            }
            sentence(ui, &w!(lang, SetMissingViaMa));
            if Button::link(&w!(lang, SetMissingViaMaLink)).show(ui).clicked() {
                ask(Ask::Open(crate::model::Open::MusicAssistantSettings));
            }
        }
        thin(ui);
        self.address_part(ui, lang, snap, ask);
    }

    fn holds_unused_text(&self) -> bool {
        [&self.address, &self.port_typed, &self.description].iter().any(|field| !field.is_empty())
            && !(self.added.is_some() && matches!(self.port.probe(), Probe::Added(_)))
    }
}

impl MissingView {
    /// *Add a speaker by its address*: the field and *Add*; the result in
    /// place. What was added isn't sent again until something in it is
    /// changed: the next thing offered is to try the new speaker. That
    /// holds while the speaker is in the list (removed, the page no longer
    /// says *Added*, and the entry can be sent again), and for the way it
    /// was added by: where the address answered in two ways, *Add* looks
    /// it up again for the other one.
    fn address_part(&mut self, ui: &mut Ui, lang: crate::model::text::Lang, snap: &Snapshot, ask: &mut dyn FnMut(Ask)) {
        let probe = self.port.probe();
        let sent = self.added.is_some() && matches!(probe, Probe::Added(_)) && !self.other_way;
        plain(ui, &w!(lang, SetAddByItsAddress));
        sentence(ui, &w!(lang, SetAddressWhere));
        let add = w!(lang, SetAddButton);
        let mut go = false;
        ui.horizontal(|ui| {
            let button_w = ui
                .painter()
                .layout_no_wrap(add.clone(), crate::ui::theme::Theme::of(ui.ctx()).font(crate::ui::theme::size::CONTROL), egui::Color32::PLACEHOLDER)
                .size()
                .x
                + 34.0;
            let field_w = if self.by_hand { ui.available_width() } else { (ui.available_width() - button_w - 8.0).max(80.0) };
            let r = TextField::new(&mut self.address, &w!(lang, SetAddress)).hint(&w!(lang, SetAddressHint)).width(field_w).show(ui);
            if r.changed() { self.added = None; self.adding = false; self.other_way = false; }
            if std::mem::take(&mut self.focus_address) {
                r.request_focus();
                r.scroll_to_me(Some(egui::Align::Center));
            }
            if crate::ui::inputs::submitted(&r) {
                go = true;
            }
            if self.by_hand { return; }
            let checking = matches!(probe, Probe::Checking { .. });
            // At the right edge, whatever its width turns out to be.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Button::standard(&add).enabled(!self.address.trim().is_empty() && !checking && !sent).show(ui).clicked() {
                    go = true;
                }
            });
        });
        if self.by_hand {
            if Button::link(&w!(lang, SetFindDetailsLink)).show(ui).clicked() {
                self.by_hand = false;
            } else {
                self.by_hand_fields(ui, lang, go, sent);
                if let (Some(name), Probe::Added(id)) = (&self.added, &probe) {
                    marked(ui, Mark::Done, Tone::Secondary, &w!(lang, SetAddedNamed, speaker = name), &[]);
                    try_added(ui, lang, snap, id, ask);
                }
                if let Probe::Invalid(why) = &probe { marked(ui, Mark::Error, Tone::Red, why, &[]); }
            }
            return;
        }
        if go && !sent && !self.address.trim().is_empty() && !matches!(probe, Probe::Checking { .. }) {
            self.adding = true;
            self.way = None;
            self.added = None;
            self.port.act(Act::Find { address: self.address.trim().to_string(), name: String::new() });
        }
        match &probe {
            Probe::Checking { address } => {
                marked(ui, Mark::Busy, Tone::Secondary, &w!(lang, SetCheckingAddress, address = address), &[]);
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            }
            Probe::Nothing { address } => {
                marked(ui, Mark::Error, Tone::Red, &w!(lang, SetNothingAt, address = address), &[]);
            }
            Probe::Invalid(why) => {
                marked(ui, Mark::Error, Tone::Red, why, &[]);
            }
            Probe::Found { address, ways } => self.found(ui, lang, address, ways),
            Probe::Added(id) => {
                if let Some(name) = &self.added {
                    marked(ui, Mark::Done, Tone::Secondary, &w!(lang, SetAddedNamed, speaker = name), &[]);
                    try_added(ui, lang, snap, id, ask);
                }
            }
            Probe::Idle => {}
        }
        if Button::link(&w!(lang, SetByHandLink)).text_size(crate::ui::theme::size::SECONDARY).show(ui).clicked() {
            self.by_hand = true;
            self.adding = false;
            self.added = None;
            self.other_way = false;
            self.port.act(Act::ResetProbe);
        }
    }

    /// What answered: one way is added at once; two ways ask which.
    fn found(&mut self, ui: &mut Ui, lang: crate::model::text::Lang, address: &str, ways: &[Found]) {
        let Some(first) = ways.first() else { return };
        if ways.len() == 1 {
            if self.adding {
                self.adding = false;
                self.added = Some(first.name.clone());
                self.other_way = false;
                self.port.act(Act::AddFound { way: first.way, name: first.name.clone() });
            }
            let line = w!(lang, SetFoundLine, kind = &words::kind_short(lang, &first.kind), address = address, delay = &words::estimated_delay(lang, first.delay_ms));
            marked(ui, Mark::Done, Tone::Secondary, &w!(lang, SetFoundNamed, speaker = &first.name), &[]);
            sentence(ui, &line);
            return;
        }
        plain(ui, &w!(lang, SetFoundTwoWaysNamed, speaker = &first.name));
        let way = self.way.unwrap_or(first.way);
        let selected = ways.iter().position(|f| f.way == way).unwrap_or(0);
        let group = crate::ui::inputs::RadioGroup::new(ui, "found-ways", selected, ways.len(), true);
        for (index, f) in ways.iter().enumerate() {
            let label = match f.way {
                Way::Upnp if ways.iter().filter(|w| w.way != f.way).all(|w| f.delay_ms < w.delay_ms) =>
                    w!(lang, SetWayLessDelay, way = &f.kind.native_connection(lang)),
                Way::Upnp => f.kind.native_connection(lang),
                Way::AirPlay => w!(lang, SetWayPlain, way = &w!(lang, KindAirPlay)),
            };
            if Choice::new(f.way == way, &label).description(&words::estimated_delay(lang, f.delay_ms)).clicked(ui, Some((&group, index))) {
                self.way = Some(f.way);
            }
        }
        let chosen = ways.iter().find(|f| f.way == way).unwrap_or(first);
        let add = w!(lang, SetAddNamed, speaker = &chosen.name);
        let short = w!(lang, SetAddButton);
        let label = crate::settings::widgets::fitting(ui, &add, &short);
        if Button::primary(label).accessible_name(add.clone()).show(ui).clicked() {
            self.added = Some(chosen.name.clone());
            self.other_way = true;
            self.port.act(Act::AddFound { way, name: chosen.name.clone() });
        }
    }

    /// The details by hand: AirPlay or UPnP, the port or the description
    /// address, *Add*.
    fn by_hand_fields(&mut self, ui: &mut Ui, lang: crate::model::text::Lang, enter: bool, sent: bool) {
        gap(ui);
        let label = w!(lang, SetConnectsBy);
        let options = manual_kinds(lang);
        let refs: Vec<&str> = options.iter().map(String::as_str).collect();
        if let Some(i) = super::parts::drop_line(ui, "by-hand-kind", &label, Some(&w!(lang, SetConnectionHint)), &refs, if self.airplay { 0 } else { 1 }) {
            if self.airplay != (i == 0) { self.added = None; }
            self.airplay = i == 0;
        }
        let detail = if self.airplay {
            let p = w!(lang, SetPort);
            plain(ui, &p);
            let response = TextField::new(&mut self.port_typed, &p).show(ui);
            sentence(ui, &w!(lang, SetPortHint));
            response
        } else {
            let d = w!(lang, SetDescriptionAddress);
            plain(ui, &d);
            let response = TextField::new(&mut self.description, &d).show(ui);
            sentence(ui, &w!(lang, SetDescriptionHint));
            response
        };
        if detail.changed() { self.added = None; }
        let enter = enter || crate::ui::inputs::submitted(&detail);
        let ready = !sent && if self.airplay { !self.address.trim().is_empty() } else { !self.description.trim().is_empty() };
        if Button::standard(&w!(lang, SetAddButton)).enabled(ready).show(ui).clicked() || (enter && ready) {
            self.added = Some(if self.airplay { &self.address } else { &self.description }.trim().to_string());
            self.other_way = false;
            self.port.act(Act::AddByHand {
                airplay: self.airplay,
                host: self.address.trim().to_string(),
                port: self.port_typed.trim().to_owned(),
                description: self.description.trim().to_string(),
                name: String::new(),
            });
        }
    }
}

/// Under *Added Garage.*: the next thing to do with the new speaker is to
/// try it. In the welcome that is the chime its row there plays, and the
/// welcome goes on with it. Elsewhere it is a test chime, on the speaker's
/// own page, where a question about the chime shows.
fn try_added(ui: &mut Ui, lang: crate::model::text::Lang, snap: &Snapshot, id: &str, ask: &mut dyn FnMut(Ask)) {
    use crate::model::command::FirstRunAction;
    use crate::model::situation::FirstRunStep;
    use crate::model::{Command, Open};
    let id = crate::model::SpeakerId::new(id);
    if !snap.scene.situation.speaker(&id).is_some_and(|s| s.can_chime) {
        return;
    }
    if Button::standard(&w!(lang, PlayTestChime)).show(ui).clicked() {
        if snap.scene.situation.first_run == Some(FirstRunStep::One) {
            ask(Ask::Command(Command::FirstRunAction(FirstRunAction::Chime(id))));
            ask(Ask::Back);
        } else {
            ask(Ask::Command(Command::PlayChime { speaker: id.clone(), confirmed: false }));
            ask(Ask::Open(Open::SpeakerSettings(id)));
        }
    }
}

/// Each HomePod pair that waits for one of its HomePods, as its row says:
/// what that is and what to do, before the rest of the page.
fn pair_waiting(ui: &mut Ui, lang: crate::model::Lang, name: &str, found: u8, of: u8) {
    let title = w!(lang, SetPairWaiting, speaker = name, found = found, of = of);
    check_line(ui, Mark2::Info, &title, Some(&w!(lang, SetPairWaitingLine, speaker = name)), |_| ());
}

/// *Looking on Wi-Fi “HomeNet”*: where the app looks, without a count.
fn looking_words(lang: crate::model::text::Lang, n: &Networks) -> String {
    if let Some(addr) = &n.pinned {
        return w!(lang, SetLookingPinned, address = addr);
    }
    match &n.looking {
        Looking::On(places) if !places.is_empty() => {
            let names: Vec<String> = places
                .iter()
                .map(|p| match &p.network {
                    Some(net) => w!(lang, SetNetworkNamedShort, adapter = &p.adapter, network = net),
                    None => p.adapter.clone(),
                })
                .collect();
            let list = match names.as_slice() {
                [one] => one.clone(),
                [rest @ .., last] => w!(lang, SetListAnd, list = &rest.join(", "), last = last),
                [] => String::new(),
            };
            w!(lang, SetLookingOnShort, networks = &list)
        }
        Looking::AdapterOff { adapter } => w!(lang, SetNotLookingOff, adapter = adapter),
        _ => w!(lang, SetLookingNowhere),
    }
}

fn network_place(lang: crate::model::Lang, place: &NetworkPlace) -> String {
    match &place.network {
        Some(net) => w!(lang, SetNetworkNamed, adapter = &place.adapter, network = net, address = &place.address),
        None => w!(lang, SetNetworkPlain, adapter = &place.adapter, address = &place.address),
    }
}

/// What blocks a connection on this PC, and what to do about it: the line
/// under the one that says this PC blocked the connection to a speaker.
pub(super) fn blocked_here_by(ui: &mut Ui, lang: crate::model::Lang) {
    check_line(ui, Mark2::Info, &w!(lang, SetBlockedHereBy), Some(&w!(lang, SetBlockedHereLine)), |_| ());
}

pub(super) fn network_warning(ui: &mut Ui, port: &dyn SettingsPort, ask: &mut dyn FnMut(Ask), line: &FindLine) {
    let lang = port.lang();
    match line {
        FindLine::Vpn { vpn, only } => {
            check_line(ui, Mark2::Warning, &w!(lang, SetFindVpn, network = &network_place(lang, vpn)), Some(&w!(lang, SetFindVpnLine, adapter = &only.name)), |ui| {
                if Button::standard(&w!(lang, SetLookOnlyOn, adapter = &only.name)).show(ui).clicked() {
                    port.act(Act::LookOnlyOn(only.key.clone()));
                }
            })
        }
        FindLine::Profile { network, private: false } => {
            check_line(ui, Mark2::Warning, &w!(lang, SetFindPublic, network = network), Some(&w!(lang, SetFindPublicLine)), |ui| {
                if Button::standard(&w!(lang, SetOpenNetworkSettings)).show(ui).clicked() {
                    ask(Ask::Open(crate::model::command::Open::NetworkSettings));
                }
            })
        }
        _ => {}
    }
}

impl MissingView {
    fn search(&mut self, ui: &mut Ui, snap: &Snapshot, v: &SpeakersView, ask: &mut dyn FnMut(Ask)) {
        let lang = self.port.lang();
        // Where the app looks.
        if let Some(n) = &v.networks {
            let looking = looking_words(lang, n);
            match &n.looking {
                Looking::AdapterOff { .. } if n.pinned.is_none() => {
                    if control_line(ui, &looking, None, |ui| Button::standard(&w!(lang, SetLookEverywhere)).show(ui).clicked()) {
                        self.port.act(Act::LookOn(None));
                    }
                }
                Looking::On(places) if !places.is_empty() => {
                    let searching = snap.scene.search.searching;
                    if control_line(ui, &looking, None, |ui| Button::standard(&w!(lang, SetSearchAgain)).enabled(!searching).show(ui).clicked()) {
                        self.port.act(Act::SearchAgain);
                    }
                    if searching {
                        marked(ui, Mark::Busy, Tone::Secondary, &w!(lang, Searching), &[]);
                    }
                }
                _ => sentence(ui, &looking),
            }
        } else if snap.scene.search.searching {
            marked(ui, Mark::Busy, Tone::Secondary, &w!(lang, Searching), &[]);
        }
        let names: Vec<_> = snap.panel.list.rows.iter().map(|row| row.name.as_str()).collect();
        sentence(ui, &if names.is_empty() { w!(lang, NoSpeakersListed) } else { w!(lang, SetInListNow, list = &names.join(", ")) });
        // The networks to look on.
        if let Some(n) = &v.networks {
            if n.pinned.is_none() {
                if std::mem::take(&mut self.focus_networks) {
                    ui.scroll_to_cursor(Some(egui::Align::Center));
                }
                let label = w!(lang, SetLookOn);
                let mut options = vec![w!(lang, SetAllNetworks)];
                options.extend(n.adapters.iter().map(|a| a.name.clone()));
                let chosen = match &n.chosen {
                    None => 0,
                    Some(key) => n.adapters.iter().position(|a| &a.key == key).map(|i| i + 1).unwrap_or_else(|| {
                        let name = match &n.looking { Looking::AdapterOff { adapter } => adapter, _ => key };
                        options.push(name.clone());
                        options.len() - 1
                    }),
                };
                let refs: Vec<&str> = options.iter().map(String::as_str).collect();
                if let Some(i) = super::parts::drop_line(ui, "look-on", &label, None, &refs, chosen) {
                    self.port.act(Act::LookOn(if i == 0 { None } else { n.adapters.get(i - 1).map(|a| a.key.clone()) }));
                }
            }
        }
        let c = self.port.discovery_check();
        for line in &c.lines {
            match line {
                FindLine::AdapterOff { .. } => {} // The adapter and recovery action are shown above.
                FindLine::LookingOn { place: p, .. } => check_line(ui, Mark2::Good, &w!(lang, SetFindLooking, network = &network_place(lang, p)), None, |_| ()),
                FindLine::Vpn { .. } | FindLine::Profile { private: false, .. } => network_warning(ui, self.port.as_ref(), ask, line),
                FindLine::Profile { network, private: true } => check_line(ui, Mark2::Good, &w!(lang, SetFindPrivate, network = network), None, |_| ()),
                FindLine::AirPlaySearchFailed => {
                    check_line(ui, Mark2::Warning, &w!(lang, SetFindAirPlayFailed), Some(&w!(lang, SetFindAirPlayFailedLine)), |_| ())
                }
                FindLine::SendspinSearchFailed => {
                    check_line(ui, Mark2::Warning, &w!(lang, SetFindSendspinFailed), Some(&w!(lang, SetFindKeepsTrying)), |_| ())
                }
                FindLine::Failed { adapter, why } => check_line(ui, Mark2::Bad, &w!(lang, SetFindFailed, adapter = adapter), Some(why), |_| ()),
            }
        }
        let [first, second] = manual_kinds(lang);
        sentence(ui, &w!(lang, SetFindSameNetworkLine, first = &first, second = &second));
    }
}

fn manual_kinds(lang: crate::model::text::Lang) -> [String; 2] {
    [w!(lang, KindAirPlay), w!(lang, SetUpnpKind)]
}
