//! A Settings port that answers from memory: an example home
//! (Kitchen, a Sonos; Living Room + Dining Room; Bedroom, a
//! HomePod pair; Office, an AirPlay speaker; Garage, added by address; Den
//! TV; Desk Speaker), for pictures and tests. Every act is recorded, and
//! the ones that change a setting change it at once, as the real app does.

use std::sync::Mutex;

use crate::model::text::LocalTime;

use super::port::*;

/// The names the example speakers get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    Usual,
    /// Kitchen is called something long.
    Long,
    /// Kitchen has a long name in Chinese.
    Chinese,
}

pub const LONG_NAME: &str = "Living Room Sonos Arc and Sub by the Window";
pub const CHINESE_NAME: &str = "客厅里的索诺斯音箱和餐厅的音箱";

/// Everything the scripted app knows, all of it changeable.
#[derive(Clone, Debug)]
pub struct State {
    pub speakers: SpeakersView,
    pub pages: Vec<SpeakerView>,
    pub general: GeneralView,
    pub key_save_fails: bool,
    pub rejected_shortcut: Option<Vec<String>>,
    pub ma: MaView,
    /// What a Music Assistant on another network is told.
    pub ma_elsewhere: Option<Elsewhere>,
    pub privacy: PrivacyView,
    pub about: AboutView,
    pub advanced: AdvancedSettings,
    pub carried_over: Option<CarriedOver>,
    pub counters: Option<Vec<(String, String)>>,
    pub chime: ChimeCheck,
    /// What the test speaker said about its mute at the chime.
    pub chime_muted: Option<bool>,
    pub playback: PlaybackCheck,
    pub driver_again: DriverAgain,
    pub report_save: ReportSave,
    pub pending_save: Option<crossbeam_channel::Receiver<ReportSave>>,
    pub issue_result: Result<(), String>,
    /// How many reports were made (the real one reads the log file).
    pub reports_made: usize,
    #[cfg(test)]
    pub saved_report: Option<String>,
    pub discovery: DiscoveryCheck,
    pub wanted: Option<Wanted>,
    /// A password typed now is used for one connection and not saved.
    pub password_once: bool,
    pub probe: Probe,
    pub tones: Vec<(String, ToneView)>,
}

pub struct ScriptedSettings {
    state: Mutex<State>,
    acts: Mutex<Vec<Act>>,
}

impl ScriptedSettings {
    /// The usual example home, playing on Kitchen.
    pub fn new() -> Self {
        Self::with_names(Names::Usual)
    }

    pub fn with_names(names: Names) -> Self {
        let mut s = example();
        let kitchen = match names {
            Names::Usual => None,
            Names::Long => Some(LONG_NAME),
            Names::Chinese => Some(CHINESE_NAME),
        };
        if let Some(n) = kitchen {
            rename(&mut s, "kitchen", n);
        }
        ScriptedSettings { state: Mutex::new(s), acts: Mutex::new(Vec::new()) }
    }

    /// Change the state (a scene's or a test's set-up).
    pub fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Every act sent so far, oldest first.
    pub fn acts(&self) -> Vec<Act> {
        self.acts.lock().unwrap().clone()
    }

    pub fn take_acts(&self) -> Vec<Act> {
        std::mem::take(&mut self.acts.lock().unwrap())
    }
}

impl Default for ScriptedSettings {
    fn default() -> Self {
        Self::new()
    }
}

fn rename(s: &mut State, id: &str, name: &str) {
    for r in s.speakers.speakers.iter_mut().chain(s.speakers.hidden.iter_mut()) {
        if r.id == id {
            r.name = name.into();
        }
    }
    for p in &mut s.pages {
        if p.row.id == id {
            p.row.name = name.into();
            if p.show_as.is_some() {
                p.show_as = Some(name.into());
            }
        }
    }
    for (tid, t) in &mut s.tones {
        if tid == id {
            t.name = name.into();
        }
    }
    s.playback.speaker = Some(name.into());
}

impl SettingsPort for ScriptedSettings {
    fn accepts_shortcuts(&self, keys: &crate::platform::DelayKeys) -> bool {
        let s = self.state.lock().unwrap();
        keys.0[0] != keys.0[1] && s.rejected_shortcut.as_ref().is_none_or(|rejected| !keys.0.contains(rejected))
    }

    fn speakers(&self) -> SpeakersView {
        self.state.lock().unwrap().speakers.clone()
    }
    fn speaker(&self, id: &str) -> Option<SpeakerView> {
        self.state.lock().unwrap().pages.iter().find(|p| p.row.id == id).cloned()
    }
    fn general(&self) -> GeneralView {
        self.state.lock().unwrap().general.clone()
    }
    fn music_assistant(&self) -> MaView {
        self.state.lock().unwrap().ma.clone()
    }
    fn music_assistant_elsewhere(&self) -> Option<Elsewhere> {
        self.state.lock().unwrap().ma_elsewhere.clone()
    }
    fn privacy(&self) -> PrivacyView {
        let s = self.state.lock().unwrap();
        let mut privacy = s.privacy.clone();
        // As the real app lists them: a device allowed since for the
        // speaker it asked beside is listed with that speaker's allowed
        // ones, not as refused.
        if let Some(refused) = &mut privacy.refused {
            refused.retain(|r| (privacy.mode == crate::user_config::ListeningMode::AlwaysBlock || r.group_of.is_none()) && !allowed_beside(&s, r) && !(r.group_of.is_none() && privacy.permissions.iter().any(|p| p.speaker.is_empty() && p.device.address == r.address)));
        }
        for page in &s.pages {
            for device in &page.allowed {
                let temporary = s.privacy.refused.iter().flatten().any(|r| r.temporary && r.address == device.address
                    && r.group_of.as_ref().is_some_and(|(id, _)| id == &page.row.id));
                privacy.permissions.push(ListeningPermission { speaker: page.row.id.clone(), speaker_name: page.row.name.clone(), device: device.clone(), scope: if temporary { ListeningScope::UntilClose } else { ListeningScope::Remembered }, unsaved: false });
            }
        }
        if let Some(a) = &mut privacy.api {
            a.usable = a.on && a.key.is_some();
        }
        privacy
    }
    fn about(&self) -> AboutView {
        self.state.lock().unwrap().about.clone()
    }
    fn advanced(&self) -> AdvancedSettings {
        self.state.lock().unwrap().advanced
    }
    fn carried_over(&self) -> Option<CarriedOver> {
        self.state.lock().unwrap().carried_over.clone()
    }
    fn live_counters(&self) -> Option<Vec<(String, String)>> {
        self.state.lock().unwrap().counters.clone()
    }
    fn start_delay_check(&self, connection: u64, way: crate::model::situation::WayChoice, shown_ms: u32) -> Option<crate::delay::check::Check> {
        use crate::delay::check::{Check, Route, Setting};
        use crate::airplay::record::AirPlayWay;
        use crate::model::situation::WayChoice;
        let route = match way {
            WayChoice::Native => Route::Upnp(crate::stream_profile::StreamProfile::Wav),
            WayChoice::AirPlayShort => Route::AirPlay(AirPlayWay::AIRPLAY2_REALTIME),
            WayChoice::AirPlaySteady => Route::AirPlay(AirPlayWay::AIRPLAY2_BUFFERED),
        };
        Some(Check::new(String::new(), connection, way, Setting { route, own_ms: 150, floor_ms: 0, change_ms: 0 }, shown_ms))
    }
    fn finish_delay_check(&self, _run: &crate::delay::check::Check, _heard: crate::airplay::record::Heard) -> bool { true }
    fn chime_check(&self, _: &crate::model::SpeakerId) -> ChimeCheck { self.state.lock().unwrap().chime.clone() }
    fn chime_muted(&self, _: &crate::model::SpeakerId) -> Option<bool> { self.state.lock().unwrap().chime_muted }
    fn playback_check(&self, _: &crate::model::scene::Scene) -> PlaybackCheck {
        self.state.lock().unwrap().playback.clone()
    }
    fn driver_again(&self) -> DriverAgain {
        self.state.lock().unwrap().driver_again.clone()
    }
    fn driver_page_hidden(&self) {
        let mut state = self.state.lock().unwrap();
        if matches!(state.driver_again, DriverAgain::Ended(_)) {
            state.driver_again = DriverAgain::Ready;
        }
    }
    fn discovery_check(&self) -> DiscoveryCheck {
        self.state.lock().unwrap().discovery.clone()
    }
    fn wanted_dialog(&self) -> Option<Wanted> {
        self.state.lock().unwrap().wanted.clone()
    }
    fn password_once(&self, _id: &str) -> bool {
        self.state.lock().unwrap().password_once
    }
    fn probe(&self) -> Probe {
        self.state.lock().unwrap().probe.clone()
    }
    fn tone(&self, id: &str) -> Option<ToneView> {
        let s = self.state.lock().unwrap();
        if let Some((_, v)) = s.tones.iter().find(|(t, _)| t == id) {
            return Some(v.clone());
        }
        // Any other speaker: flat.
        let name = s.pages.iter().find(|p| p.row.id == id)?.row.name.clone();
        Some(ToneView { name, eq: EqSettings::default(), headroom_db: None })
    }
    fn report_for(&self, parts: ReportParts, _speaker: Option<&str>) -> String {
        self.state.lock().unwrap().reports_made += 1;
        let mut lines = Vec::new();
        if parts.versions {
            lines.push("Stream To Speaker 0.2.0 · Windows".to_string());
        }
        if parts.diagnostics {
            lines.push("Windows audio: playing".into());
            if parts.speakers {
                lines.push("Speaker: Kitchen".into());
                lines.push("Last message: Kitchen stopped responding".into());
            }
        }
        if parts.speakers {
            lines.push("Speakers: Kitchen (Sonos, 192.168.1.20)".into());
        }
        if parts.log && parts.speakers {
            lines.push("driver: stream start".into());
        }
        lines.join("\n")
    }

    fn open_report_issue(&self) -> Result<(), String> { self.state.lock().unwrap().issue_result.clone() }

    fn save_report(&self, _text: &str) -> crossbeam_channel::Receiver<ReportSave> {
        let mut s = self.state.lock().unwrap();
        #[cfg(test)]
        { s.saved_report = Some(_text.to_owned()); }
        if let Some(wait) = s.pending_save.take() { return wait; }
        let (send, result) = crossbeam_channel::bounded(1);
        send.send(s.report_save.clone()).unwrap();
        result
    }

    fn act(&self, act: Act) {
        apply(&mut self.state.lock().unwrap(), &act);
        self.acts.lock().unwrap().push(act);
    }
}

/// Whether the device refused in `r` is allowed for the speaker it asked
/// beside.
fn allowed_beside(s: &State, r: &Refused) -> bool {
    r.group_of.as_ref().is_some_and(|(id, _)| {
        s.pages.iter().any(|p| p.row.id == *id && p.allowed.iter().any(|a| a.address == r.address))
    })
}

/// What an act changes in the scripted app.
fn apply(s: &mut State, act: &Act) {
    match act {
        Act::LookOn(k) => {
            if let Some(n) = &mut s.speakers.networks {
                n.chosen = k.clone();
            }
        }
        Act::ShowSpeaker(id) => {
            if let Some(i) = s.speakers.hidden.iter().position(|r| &r.id == id) {
                let r = s.speakers.hidden.remove(i);
                s.speakers.speakers.push(r);
            }
        }
        Act::HideSpeaker(id) => {
            if let Some(i) = s.speakers.speakers.iter().position(|r| &r.id == id) {
                let r = s.speakers.speakers.remove(i);
                s.speakers.hidden.push(r);
            }
        }
        Act::SendspinSpeakers(on) => s.speakers.sendspin = Some(*on),
        Act::VolumeLimit(id, v) => {
            if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == id) {
                p.volume_limit = Some(*v);
            }
        }
        Act::Tone(id, t) => {
            if !s.tones.iter().any(|(tid, _)| tid == id) {
                if let Some(name) = s.pages.iter().find(|p| &p.row.id == id).map(|p| p.row.name.clone()) {
                    s.tones.push((id.clone(), ToneView { name, eq: EqSettings::default(), headroom_db: None }));
                }
            }
            if let Some((_, tv)) = s.tones.iter_mut().find(|(tid, _)| tid == id) {
                match t {
                    ToneAct::Band(i, db) => tv.eq.bands_db[*i] = *db,
                    ToneAct::Preamp(db) => tv.eq.preamp_db = *db,
                    ToneAct::Flat => tv.eq = EqSettings::default(),
                    ToneAct::Bass(b) => {
                        tv.eq.bands_db[0] = *b;
                        tv.eq.bands_db[1] = *b;
                        tv.eq.bands_db[2] = (b / 2.0 * 2.0).round() / 2.0;
                    }
                    ToneAct::Treble(tr) => {
                        tv.eq.bands_db[7] = *tr;
                        tv.eq.bands_db[8] = *tr;
                        tv.eq.bands_db[9] = *tr;
                    }
                    ToneAct::Preset(i) => tv.eq.bands_db = crate::equalizer::EQ_PRESETS[*i].bands_db,
                }
                let (b, tr) = (tv.eq.bands_db[0], tv.eq.bands_db[9]);
                if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == id) {
                    p.tone = Some((b, tr));
                }
            }
        }
        Act::SongTitles(id, on) => {
            if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == id) {
                p.song_titles = Some(*on);
            }
        }
        Act::ShowAs(id, name) => {
            if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == id) {
                p.show_as = Some(name.clone());
                p.row.name = name.clone();
            }
            if let Some(r) = s.speakers.speakers.iter_mut().find(|r| &r.id == id) {
                r.name = name.clone();
            }
        }
        Act::WhatPlays(m) => s.general.what_plays = Some(*m),
        Act::PlayCalls(on) => s.general.play_calls = Some(*on),
        Act::StartAtSignIn(on) => s.general.start_at_sign_in = Some(Ok(*on)),
        Act::SwitchBackAfterQuiet(on) => s.general.switch_back_after_quiet = *on,
        Act::NotesByClock(on) => s.general.notes_by_clock = *on,
        Act::Shortcuts(on) => {
            if let Some(k) = &mut s.general.shortcuts {
                k.on = *on;
            }
        }
        Act::ShortcutKeys(keys) => {
            if let Some(k) = &mut s.general.shortcuts {
                [k.remove, k.add] = keys.0.clone();
            }
        }
        Act::Language(l) => s.general.language = Some(l.clone()),
        Act::OfferToMa(on) => s.ma.offer = Some(*on),
        Act::ForgetPassword(id) | Act::ForgetPairing(id) => {
            if let Some(page) = s.pages.iter_mut().find(|p| &p.row.id == id) {
                if matches!(act, Act::ForgetPassword(_)) { page.saved_password = false; } else { page.saved_pairing = false; }
            }
        }
        Act::Unpair(server) => {
            s.ma.paired_with.retain(|(id, _)| id != server);
            if s.ma.paired_with.is_empty() { s.ma.played = None; }
            if s.ma.paired_with.is_empty() || s.ma.connected_at.as_ref().is_some_and(|(id, _)| id == server) {
                s.ma.connected_at = None;
                s.ma.picked = false;
                s.ma.paired_connection = false;
                s.ma.found_by = None;
            }
        }
        Act::AllowPairingAgain => s.ma.paused = false,
        Act::AppearsAs(n) => s.ma.appears_as = n.clone(),
        Act::AllowAgain(address) => s.privacy.blocked.retain(|d| d.address != *address),
        Act::ListeningMode(mode) => {
            s.privacy.mode = *mode;
            s.privacy.only_playing_unsaved &= *mode == crate::user_config::ListeningMode::AlwaysBlock;
        }
        Act::SaveAgain => {
            for page in &mut s.pages { page.password_removal_unsaved = false; }
            if let Some(api) = &mut s.privacy.api { api.off_unsaved = false; }
            s.privacy.only_playing_unsaved = false;
            if let Some(p) = &mut s.privacy.phone {
                (p.moved_unsaved, p.off_unsaved) = (false, false);
            }
            if let Some(a) = &mut s.privacy.api {
                a.moved_unsaved = false;
            }
        }
        // A device that asked beside no speaker can listen for this run.
        Act::Allow { address, speaker, .. } if speaker.is_empty() => {
            if let Some(r) = &mut s.privacy.refused {
                if let Some(row) = r.iter().find(|x| &x.address == address && x.group_of.is_none()) {
                    s.privacy.permissions.push(ListeningPermission { speaker: String::new(), speaker_name: String::new(), device: Allowed { address: address.clone(), name: row.name.clone() }, scope: ListeningScope::UntilClose, unsaved: false });
                }
            }
        }
        // For a speaker: on its page's list, and said allowed where it was
        // said refused.
        Act::Allow { address, speaker, .. } => {
            let refused = s.privacy.refused.iter().flatten()
                .find(|r| &r.address == address && r.group_of.as_ref().is_some_and(|(id, _)| id == speaker))
                .map(|r| r.name.clone())
                .or_else(|| s.playback.turned_away.iter().find(|t| &t.address == address).map(|t| t.device.clone()));
            let Some(name) = refused else { return };
            if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == speaker) {
                if !p.allowed.iter().any(|a| &a.address == address) {
                    p.allowed.push(Allowed { name, address: address.clone() });
                }
            }
            for t in s.playback.turned_away.iter_mut().filter(|t| &t.address == address) {
                t.allowed = true;
            }
        }
        Act::StopAllowing { address, speaker } => {
            s.privacy.permissions.retain(|p| p.speaker != *speaker || p.device.address != *address);
            if let Some(p) = s.pages.iter_mut().find(|p| &p.row.id == speaker) {
                p.allowed.retain(|a| &a.address != address);
            }
            for t in s.playback.turned_away.iter_mut().filter(|t| &t.address == address) {
                t.allowed = false;
            }
        }
        Act::Phone(on) => {
            if let Some(p) = &mut s.privacy.phone {
                p.on = *on;
                p.off_unsaved &= !*on;
                p.link = on.then(|| "http://192.168.1.23:5901/r/2f7a9c41d0b85e63a1c4f09b7d2e8a56/".into());
            }
        }
        Act::NewKey if !s.key_save_fails => {
            if let Some(a) = &mut s.privacy.api {
                a.key = Some(crate::web_access::WebSecret::generate().unwrap().to_hex());
            }
        }
        Act::Api(on) => {
            if let Some(a) = &mut s.privacy.api {
                a.on = *on;
            }
        }
        Act::DailyUpdateCheck(on) => s.about.updates.daily = Some(*on),
        Act::Advanced(v) => {
            if let Some(n) = v.at_once { s.advanced.at_once = Some(n); }
            if let Some(n) = v.realtime { s.advanced.realtime = Some(n); }
            if let Some(n) = v.mfi { s.advanced.mfi = Some(n); }
            if let Some(n) = v.uncompressed_alac { s.advanced.uncompressed_alac = Some(n); }
            if let Some(n) = v.catch_up_frames { s.advanced.catch_up_frames = Some(n); }
            if let Some(n) = v.drift_ppm { s.advanced.drift_ppm = Some(n); }
            if let Some(n) = v.silence_pace_ms { s.advanced.silence_pace_ms = Some(n); }
        }
        Act::ResetCarriedOver => s.carried_over = None,
        Act::Find { address, .. } => s.probe = Probe::Checking { address: address.clone() },
        // Added under the id the app gives a speaker at that address, or
        // refused in the app's words.
        Act::AddFound { way, name } => {
            use crate::manual_speakers::{validate, ManualKind};
            if let Probe::Found { address, .. } = &s.probe {
                let entry = match way {
                    Way::AirPlay => validate(ManualKind::AirPlay, name, address, "7000", &[]),
                    Way::Upnp => validate(ManualKind::Upnp, name, &format!("http://{address}:1400/xml/device_description.xml"), "", &[]),
                };
                s.probe = entry.map_or_else(Probe::Invalid, |e| Probe::Added(e.id()));
            }
        }
        Act::AddByHand { airplay, host, port, description, name } => {
            use crate::manual_speakers::{validate, ManualKind};
            let entry = if *airplay { validate(ManualKind::AirPlay, name, host, port, &[]) } else { validate(ManualKind::Upnp, name, description, "", &[]) };
            s.probe = entry.map_or_else(Probe::Invalid, |e| Probe::Added(e.id()));
        }
        Act::ResetProbe => s.probe = Probe::Idle,
        Act::SubmitCode { .. } | Act::CancelPairing(_) | Act::CancelPassword(_) | Act::CancelSendspin(_) | Act::CloseMaCode => s.wanted = None,
        // Windows asks for approval first.
        Act::ReinstallDriver => s.driver_again = DriverAgain::Asking,
        Act::UnmuteTested(_) => s.chime_muted = Some(false),
        _ => {}
    }
}

fn row(id: &str, name: &str, kind: SpeakerKind, presence: Presence) -> SpeakerRow {
    SpeakerRow {
        id: id.into(),
        name: name.into(),
        kind,
        presence,
        added_by_address: false,
    }
}

fn page(row: SpeakerRow, model: Option<&str>) -> SpeakerView {
    let name = row.name.clone();
    SpeakerView {
        saved_password: false,
        password_removal_unsaved: false,
        saved_pairing: false,
        row,
        volume_limit: Some(100),
        tone: Some((0.0, 0.0)),
        song_titles: None,
        show_as: Some(name),
        can_hide: true,
        allowed: Vec::new(),
        details: Details { model: model.map(Into::into), ..Default::default() },
        group: None,
    }
}

/// The example home.
pub fn example() -> State {
    let kitchen_row = row("kitchen", "Kitchen", SpeakerKind::Sonos, Presence::PlayingNow);
    let living = row("living", "Living Room + Dining Room", SpeakerKind::SonosGroup, Presence::Available);
    let bedroom = row("bedroom", "Bedroom", SpeakerKind::HomePodPair, Presence::Available);
    let office = row("office", "Office", SpeakerKind::Sonos, Presence::Available);
    let mut garage = row("garage", "Garage", SpeakerKind::AirPlay, Presence::NotFound { last_seen: Some(Seen::Yesterday(LocalTime::new(22, 10))) });
    garage.added_by_address = true;
    let den = row("den", "Den TV", SpeakerKind::AppleTv, Presence::Available);
    let desk = row("desk", "Desk Speaker", SpeakerKind::Sendspin, Presence::Available);
    let neighbour = row("neighbour", "Neighbour’s TV", SpeakerKind::AppleTv, Presence::Available);

    let mut kitchen = page(kitchen_row.clone(), Some("Sonos One"));
    kitchen.volume_limit = Some(70);
    kitchen.tone = Some((-2.0, 1.0));
    kitchen.song_titles = Some(true);
    kitchen.show_as = Some("Kitchen".into());
    kitchen.details = Details {
        model: Some("Sonos One".into()),
        address: Some("192.168.1.40".into()),
        connection: Some("UPnP, Sonos".into()),
    };

    let mut living_p = page(living.clone(), None);
    living_p.group = Some(GroupRooms { group_volume: true, leader: "Living Room".into(), others: vec!["Dining Room".into()] });
    living_p.song_titles = Some(true);
    living_p.show_as = Some("Living Room + Dining Room".into());

    let mut bedroom_p = page(bedroom.clone(), None);
    bedroom_p.show_as = Some("Bedroom".into());
    bedroom_p.details.connection = Some("AirPlay 2, realtime".into());

    let mut office_p = page(office.clone(), None);
    office_p.song_titles = Some(true);
    office_p.details = Details {
        model: Some("Sonos One".into()),
        address: Some("192.168.1.44".into()),
        connection: Some("Sonos / AirPlay".into()),
    };

    let garage_p = page(garage.clone(), None);

    let den_p = page(den.clone(), None);

    let desk_p = page(desk.clone(), None);

    let neighbour_p = page(neighbour.clone(), None);

    State {
        speakers: SpeakersView {
            networks: Some(Networks {
                adapters: vec![Adapter { key: "wifi".into(), name: "Wi-Fi".into() }, Adapter { key: "eth2".into(), name: "Ethernet 2".into() }],
                chosen: None,
                looking: Looking::On(vec![
                    NetworkPlace { adapter: "Wi-Fi".into(), network: Some("HomeNet".into()), address: "192.168.1.23".into() },
                    NetworkPlace { adapter: "Ethernet 2".into(), network: None, address: "10.8.0.4".into() },
                ]),
                pinned: None,
            }),
            speakers: vec![kitchen_row, living, bedroom, office, garage, den, desk],
            hidden: vec![neighbour],
            sendspin: Some(false),
        },
        pages: vec![kitchen, living_p, bedroom_p, office_p, garage_p, den_p, desk_p, neighbour_p],
        key_save_fails: false,
        rejected_shortcut: None,
        general: GeneralView {
            what_plays: Some(WhatPlays::Everything),
            play_calls: Some(false),
            start_at_sign_in: Some(Ok(true)),
            switch_back_after_quiet: false,
            notes_by_clock: true,
            shortcuts: Some(Shortcuts {
                on: true,
                remove: vec!["Ctrl".into(), "Win".into(), ",".into()],
                add: vec!["Ctrl".into(), "Win".into(), ".".into()],
                larger: "Shift".into(),
                status: [crate::platform::KeyStatus::Registered; 3],
            }),
            language: Some(None),
        },
        ma: MaView {
            previous_name: None,
            offer: Some(true),
            failed: None,
            appears_as: "DESKTOP-7Q".into(),
            // As the app is told: Music Assistant's name, without its
            // address.
            found_by: Some("Music Assistant (Home)".into()),
            paired_connection: false,
            connected_at: None,
            picked: false,
            code: Some(("482917".into(), Some(102))),
            paired_with: vec![],
            played: None,
            paused: false,
            token: Some("SP:0f3a9c2e7b5d41a8c6e0b9d2f1a47e3c".into()),
            public_network: None,
        },
        ma_elsewhere: Some(Elsewhere { addresses: vec!["192.168.1.23".into()], port: 8928, wanted: 8928, refused: None }),
        privacy: PrivacyView {
            speaker_addresses: Vec::new(),
            permissions: vec![],
            mode: crate::user_config::ListeningMode::AlwaysBlock,
            blocked: vec![], notices: vec![],
            only_playing_unsaved: false,
            refused: Some(vec![
                Refused {
                    part_of: true, temporary: false,
                    name: Some("Kitchen Sub".into()),
                    address: "192.168.1.51".into(),
                    at: Seen::Today(LocalTime::new(20, 40)),
                    group_of: Some(("kitchen".into(), "Kitchen".into())),
                },
                Refused { part_of: false, temporary: false, name: None, address: "192.168.1.77".into(), at: Seen::Today(LocalTime::new(21, 12)), group_of: None },
            ]),
            phone: Some(Phone { on: true, link: Some("http://192.168.1.23:5901/r/2f7a9c41d0b85e63a1c4f09b7d2e8a56/".into()), problem: None, moved: None, moved_unsaved: false, off_unsaved: false }),
            // `usable` follows `on` and `key` (see `privacy`): no key while on
            // is a key that can't be read.
            api: Some(Api { off_unsaved: false, address: "http://192.168.1.23:5901/api".into(), on: false, key: Some("2f7a9c41d0b85e63a1c4f09b7d2e8a56".into()), usable: false, moved: None, moved_unsaved: false }),
        },
        about: AboutView {
            version: "0.2.0".into(),
            updates: Updates {
                speaker: None,
                daily: Some(true),
                state: UpdateState::Available { version: "0.2.1".into(), at: Some(Seen::Today(LocalTime::new(9, 12))) },
                installs_here: false,
                stopped: None,
            },
        },
        advanced: AdvancedSettings {
            at_once: Some(false),
            catch_up_frames: Some(4),
            drift_ppm: Some(0),
            silence_pace_ms: Some(10),
            realtime: Some(false),
            mfi: Some(false),
            uncompressed_alac: Some(false),
        },
        counters: Some(vec![
            ("Packets sent".into(), "1 284 220".into()),
            ("Listeners".into(), "1".into()),
            ("Resent".into(), "12".into()),
            ("Up for".into(), "2 h 14 min".into()),
            ("Last problem".into(), "none".into()),
        ]),
        carried_over: None,
        report_save: ReportSave::Saved("report.txt".into()),
        issue_result: Ok(()),
        pending_save: None,
        reports_made: 0,
        #[cfg(test)]
        saved_report: None,
        chime: ChimeCheck::Unknown,
        chime_muted: None,
        playback: PlaybackCheck {
            speaker: Some("Kitchen".into()),
            playing: Some(Ok(None)),
            windows: Some(Ok(WindowsSends::ToUs)),
            connected: Some(Ok(())),
            taking: Some(Taking::Yes),
            group_leader: None,
            turned_away: Vec::new(),
            public_network: None,
            public_network_near: false,
            not_reached: false,
            airplay: None,
            volume: Some(Ok(Volume::Level(32))),
            untested: false,
            apple_tv: false,
            on_short: false,
            server_away: false,
        },
        driver_again: DriverAgain::Ready,
        discovery: DiscoveryCheck {
            lines: vec![
                FindLine::LookingOn {
                    place: NetworkPlace { adapter: "Wi-Fi".into(), network: Some("HomeNet".into()), address: "192.168.1.x".into() },
                    found: 4,
                },
                FindLine::Vpn {
                    vpn: NetworkPlace { adapter: "Corp VPN".into(), network: None, address: "10.8.0.x".into() },
                    only: Adapter { key: "wifi".into(), name: "Wi-Fi".into() },
                },
                FindLine::Profile { network: "HomeNet".into(), private: true },
            ],
        },
        wanted: None,
        password_once: false,
        probe: Probe::Idle,
        tones: vec![(
            "kitchen".into(),
            ToneView {
                name: "Kitchen".into(),
                eq: EqSettings { enabled: true, preamp_db: 0.0, bands_db: [-2.0, -2.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0] },
                headroom_db: Some(-3.0),
            },
        )],
    }
}
