//! The Settings port on the running app: [`AppSettings`].
//!
//! Every view is read from [`App`] and its settings file when a page asks;
//! every act changes the setting at once and saves it. What the app can't
//! do yet is `None` in the views, so the page leaves that control out.
//! Work that touches the network (connecting, probing an address) runs on
//! a thread of its own; nothing here waits for a speaker.

use crate::user_config::ListeningMode;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::app::{App, UpdateOutcome};
use crate::delay::Kind;
use crate::discovery_net::{NetAdapter, Resolved};
use crate::equalizer::EQ_PRESETS;
use crate::manual_speakers::{self, ManualKind};
use crate::model::facts::NetworkSeen;
use crate::model::situation::ConnKind;
use crate::model::text::{Lang, LocalTime};
use crate::sendspin_app::{is_sendspin_id, MA_OUTPUT_ID};

use super::port::*;
use super::words::w;

/// What the app asks of the desktop around it: opening a page in the
/// browser or a folder, and the time zone. Behind a trait so tests can see
/// what was opened.
pub trait Desktop: Send + Sync {
    fn open_url(&self, url: &str) -> std::io::Result<()>;
    fn report_destination(&self, _owner: isize, _title: &str, _suggested: &str) -> std::io::Result<Option<std::path::PathBuf>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn open_folder(&self, dir: &std::path::Path) -> std::io::Result<()>;
    fn show_file(&self, _file: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// The local time's offset from UTC now, in seconds.
    fn utc_offset_secs(&self) -> i64;
    /// Whether this copy can install its sound driver again.
    fn can_reinstall_driver(&self) -> bool {
        false
    }
    /// Installs the sound driver again with administrator approval, calling
    /// `approved` once Windows has started the approved helper.
    fn reinstall_driver(&self, approved: &mut dyn FnMut()) -> crate::platform::Reinstall {
        let _ = approved;
        crate::platform::Reinstall::Failed(crate::platform::ReinstallFailure::Other(None))
    }
}

/// The desktop of the PC the app runs on.
pub struct SystemDesktop;

impl Desktop for SystemDesktop {
    fn open_url(&self, url: &str) -> std::io::Result<()> {
        #[cfg(windows)]
        { crate::open_url(url) }
        #[cfg(not(windows))]
        { Err(std::io::Error::new(std::io::ErrorKind::Unsupported, url.to_owned())) }
    }

    #[cfg(windows)]
    fn report_destination(&self, owner: isize, title: &str, suggested: &str) -> std::io::Result<Option<std::path::PathBuf>> {
        super::save_dialog::choose(owner, title, suggested).map_err(std::io::Error::other)
    }

    fn open_folder(&self, dir: &std::path::Path) -> std::io::Result<()> {
        #[cfg(windows)]
        { crate::shell_open(dir.as_os_str()) }
        #[cfg(not(windows))]
        { Err(std::io::Error::new(std::io::ErrorKind::Unsupported, format!("cannot open {}", dir.display()))) }
    }

    fn show_file(&self, file: &std::path::Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut arg = std::ffi::OsString::from("/select,\"");
            arg.push(file);
            arg.push("\"");
            std::process::Command::new("explorer.exe").raw_arg(arg).spawn().map(|_| ())
        }
        #[cfg(not(windows))]
        { self.open_folder(file.parent().unwrap_or(file)) }
    }

    fn utc_offset_secs(&self) -> i64 {
        local_offset()
    }

    fn can_reinstall_driver(&self) -> bool {
        crate::platform::can_reinstall_driver()
    }

    fn reinstall_driver(&self, approved: &mut dyn FnMut()) -> crate::platform::Reinstall {
        crate::platform::reinstall_driver(approved)
    }
}

/// The local time's offset from UTC: Windows' local and UTC clocks read
/// together.
#[cfg(windows)]
fn local_offset() -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: both point at SYSTEMTIME values this function owns; the calls
    // only write them.
    unsafe {
        GetLocalTime(&mut local);
        GetSystemTime(&mut utc);
    }
    let secs = |t: &SYSTEMTIME| days_from_civil(t.wYear as i64, t.wMonth as i64, t.wDay as i64) * 86_400 + t.wHour as i64 * 3600 + t.wMinute as i64 * 60;
    // Round to the quarter hour (the two reads may straddle a minute).
    let raw = secs(&local) - secs(&utc);
    (raw as f64 / 900.0).round() as i64 * 900
}

#[cfg(not(windows))]
fn local_offset() -> i64 {
    0
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
#[cfg(any(windows, test))]
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01: (year, month, day).
pub(crate) fn civil_from_days(z: i64) -> (i64, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// When `unix` was, as rows say it, seen from `now_unix`, in the zone
/// `offset` seconds from UTC.
pub fn seen_at(unix: u64, now_unix: u64, offset: i64) -> Seen {
    let local = unix as i64 + offset;
    let today = (now_unix as i64 + offset).div_euclid(86_400);
    let day = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let t = LocalTime::new((secs / 3600) as u8, ((secs % 3600) / 60) as u8);
    if day == today {
        Seen::Today(t)
    } else if day == today - 1 {
        Seen::Yesterday(t)
    } else {
        let (_, month, d) = civil_from_days(day);
        Seen::On(Date { day: d, month })
    }
}

/// Whether the check says that an AirPlay speaker hasn't reached this PC:
/// of a speaker that stays silent until it has, and of any other on a
/// network Windows treats as public, where Windows Firewall may be why. A
/// speaker of the second kind may play without ever reaching this PC.
pub fn says_not_reached(reached: Option<crate::airplay::Reached>, public: bool) -> bool {
    matches!(reached, Some(crate::airplay::Reached::No { silent }) if silent || public)
}

/// The whole seconds left until `until`, rounded up: what a countdown
/// shows.
pub fn seconds_until(until: Instant) -> u32 {
    until.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000) as u32
}

/// The day `unix` fell on, in the zone `offset` seconds from UTC, unless
/// that is `now_unix`'s own day.
pub fn earlier_day(unix: u64, now_unix: u64, offset: i64) -> Option<Date> {
    let day = (unix as i64 + offset).div_euclid(86_400);
    ((now_unix as i64 + offset).div_euclid(86_400) != day).then(|| {
        let (_, month, d) = civil_from_days(day);
        Date { day: d, month }
    })
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The Settings port on the running app.
pub struct AppSettings {
    app: Arc<App>,
    desktop: Arc<dyn Desktop>,
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    probe: Probe,
    probed_airplay: Option<crate::airplay::AirPlayRenderer>,
    /// Counts the probes started, so a late answer to an earlier *Find*
    /// is dropped.
    probe_seq: u64,
    /// Music Assistant's code whose window was closed.
    ma_code_closed: Option<String>,
    phone_problem: Option<String>,
    sign_in_problem: Option<String>,
    /// Installing the driver again once it was asked for: asking, running
    /// or how it ended.
    driver_again: Option<DriverAgain>,
    /// The page was left while the helper was running.
    driver_page_hidden: bool,
    /// Whether this copy can install its driver again, and when that was
    /// last looked at (the page reads it at every frame).
    driver_offered: Option<(bool, Instant)>,
}

/// How long the answer to whether this copy can install its driver again
/// is kept.
const DRIVER_OFFER_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// The repository's pages.
pub(super) const REPOSITORY: &str = "https://github.com/Mihonarium/StreamToSpeaker";
const DONATE: &str = "https://buymeacoffee.com/ms00";

impl AppSettings {
    pub(super) fn about_as(&self, dev: bool) -> AboutView {
        let app = &self.app;
        let st = app.update_state();
        let skipped = |tag: &str| app.skipped_version(tag) && !st.manual_offer.as_deref()
            .is_some_and(|manual| crate::update_check::same_version(manual, tag));
        let cached = app.user_config.lock().unwrap().update_latest_tag.clone();
        let checked = if dev {
            UpdateState::DevBuild
        } else if st.checking {
            UpdateState::Checking
        } else {
            match st.last {
                Some((UpdateOutcome::UpToDate, at)) => UpdateState::UpToDate { at: self.seen(at) },
                Some((UpdateOutcome::Available(r), _)) if skipped(&r.tag) =>
                    UpdateState::Skipped { version: crate::update_check::shown_version(&r.tag) },
                Some((UpdateOutcome::Available(r), at)) => {
                    UpdateState::Available { version: crate::update_check::shown_version(&r.tag), at: Some(self.seen(at)) }
                }
                Some((UpdateOutcome::Failed(why), _)) => UpdateState::Failed { why },
                Some((UpdateOutcome::DevBuild, _)) => UpdateState::DevBuild,
                None if cached.as_deref().is_some_and(|tag| skipped(tag) && crate::update_check::parse_tag_version(tag).ok()
                    .zip(semver::Version::parse(crate::display_version()).ok()).is_some_and(|(release, current)| release > current)) =>
                    UpdateState::Skipped { version: crate::update_check::shown_version(cached.as_deref().unwrap_or_default()) },
                None => match app.update_banner() {
                    Some(r) => UpdateState::Available { version: crate::update_check::shown_version(&r.tag), at: None },
                    None => UpdateState::NeverChecked,
                },
            }
        };
        let (progress, stop) = app.update_install.view();
        let speaker = || {
            let view = app.engine_view()?;
            let id = view.scene.situation.place_speaker()?;
            Some(view.scene.speaker_name(id))
        };
        let (state, stopped) = update_view(checked, progress, stop);
        AboutView {
            version: crate::display_version().to_string(),
            updates: Updates { speaker: speaker(), daily: (!dev).then(|| app.is_check_for_updates()), state, installs_here: app.installs_here(), stopped },
        }
    }

    pub fn new(app: Arc<App>) -> Self {
        Self::with_desktop(app, Arc::new(SystemDesktop))
    }

    pub fn with_desktop(app: Arc<App>, desktop: Arc<dyn Desktop>) -> Self {
        AppSettings { app, desktop, inner: Arc::new(Mutex::new(Inner::default())) }
    }

    fn lang(&self) -> Lang {
        Lang::English
    }

    fn seen(&self, unix: u64) -> Seen {
        seen_at(unix, now_unix(), self.desktop.utc_offset_secs())
    }

    /// This PC's network connections as Windows describes them.
    fn networks(&self) -> Vec<NetworkSeen> {
        self.app.engine_view().map(|view| view.scene.networks.clone()).unwrap_or_default()
    }

    /// The speaker for whose connection the device asked for sound.
    fn beside(&self, r: &crate::app::ListeningRequest) -> Option<crate::model::SpeakerId> {
        r.speaker.as_deref().map(|id| crate::engine::place_driver::speaker_for_pick(&self.app, id))
    }

    /// Whether the device refused in `r` was allowed since for the
    /// speaker it asked beside.
    fn allowed_since(&self, r: &crate::app::ListeningRequest) -> bool {
        self.app.allowed_for(r.speaker.as_deref().unwrap_or("")).iter().any(|d| d.address == r.address)
    }

    fn seen_of(&self, at: std::time::SystemTime) -> Seen {
        self.seen(at.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
    }

    /// The devices that asked for the sound today during the present
    /// connection to `speaker` and that privacy turned away, first asked first,
    /// each with whether it was allowed since. One that last asked on an
    /// earlier day isn't said beside today's silence: the speaker's page
    /// lists it, with its day. None while any device may listen.
    fn turned_away_now(&self, speaker: &crate::model::SpeakerId) -> Vec<TurnedAway> {
        let app = &self.app;
        if app.listening_mode() != ListeningMode::AlwaysBlock {
            return Vec::new();
        }
        let Some((_, session)) = app.listening_connection() else { return Vec::new() };
        app.listening_requests()
            .into_iter()
            .filter(|r| !r.playing && !r.stopped && r.session == session && self.beside(r).as_ref() == Some(speaker))
            .map(|r| {
                let address = r.address.to_string();
                TurnedAway { allowed: self.allowed_since(&r), at: self.seen_of(r.at), device: (r.name != address).then_some(r.name), address }
            })
            .filter(|t| matches!(t.at, Seen::Today(_)))
            .collect()
    }

    /// The refusal of `address` listed beside `speaker` (beside none, for
    /// an empty one).
    fn refusal(&self, address: crate::stream_gate::Peer, speaker: &str) -> Option<crate::app::ListeningRequest> {
        self.app.listening_requests().into_iter().find(|r| {
            !r.playing && !r.stopped && r.address == address && self.beside(r).as_ref().map_or("", |id| id.as_str()) == speaker
        })
    }

    /// A Sonos group's settings and device allowances belong to its leading room.
    fn group_rooms(&self, id: &str) -> Option<GroupRooms> {
        use crate::ssdp::Renderer;
        // The level goes through the controls of `controls`.
        let rooms = |r: &Renderer, controls: &Renderer| r.is_group().then(|| GroupRooms {
            group_volume: controls.group_volume_control_url().is_some(),
            leader: r.room_name().to_owned(),
            others: r.group_members.clone(),
        });
        let bound = match self.app.session.lock().unwrap().as_ref().filter(|s| s.stable_id() == id) {
            Some(crate::app::ActiveSession::Upnp(s)) => Some(s.renderer.clone()),
            _ => None,
        };
        // A search lists the rooms as they are now. The playing session
        // learns of a change only from the speaker's own events.
        let listed = self.app.discovery.as_ref().and_then(|d| d.find_by_id(id));
        listed.as_ref().and_then(|r| rooms(r, bound.as_ref().unwrap_or(r)))
            .or_else(|| bound.as_ref().and_then(|r| rooms(r, r)))
    }

    /// The devices allowed for the speaker whose page is `id`: those kept
    /// under any id the panel shows as that speaker.
    fn allowed_on_page(&self, id: &str) -> Vec<(String, crate::user_config::AllowedDevice)> {
        let app = &self.app;
        app.allowances().into_iter()
            .filter(|(key, _, _)| key == id || (!key.is_empty() && crate::engine::place_driver::speaker_for_pick(app, key).as_str() == id))
            .map(|(key, d, _)| (key, d)).collect()
    }

    /// The network this PC reaches the connected speaker over, by the name
    /// the search check gives it, where Windows treats it as public, and
    /// whether the speaker is on this PC's own part of it: Setup's rule
    /// lets in only this PC's own subnets there.
    fn public_network_toward_speaker(&self) -> Option<(String, bool)> {
        self.public_network_toward(self.app.selected_speaker()?.ip)
    }

    fn public_network_toward(&self, speaker: IpAddr) -> Option<(String, bool)> {
        let app = &self.app;
        let IpAddr::V4(ours) = app.local_ip_toward(speaker).ok()? else {
            return None;
        };
        let adapters = app.network_adapters();
        let adapter = adapters.iter().find(|a| a.ipv4.contains(&ours))?;
        let (network, private) = profile_of(&self.networks(), adapter)?;
        (!private).then(|| (network, !beyond_own_subnets(&crate::discovery_net::LanTargets::current(), speaker)))
    }

    /// Every speaker the app lists, hidden ones included, as rows.
    fn rows(&self) -> Vec<(SpeakerRow, bool)> {
        let app = &self.app;
        let view = app.speaker_view_opts(true);
        let listed = crate::engine::facts::speaker_list(app);
        let connecting = app.connecting_to();
        let sending = app.receiving_windows_audio();
        view.speakers
            .iter()
            .filter(|s| s.id != MA_OUTPUT_ID)
            .filter_map(|s| {
                let facts = listed.iter().find(|f| f.id.as_str() == s.id)?;
                if s.id.starts_with("airplay:") && facts.twin.is_some() { return None; }
                let name = &facts.own_name;
                let twin_active = facts.twin.as_ref().is_some_and(|id| Some(id.as_str()) == view.active_id.as_deref());
                let presence = if s.active || twin_active {
                    if sending {
                        Presence::PlayingNow
                    } else {
                        Presence::Ready
                    }
                } else if connecting.as_deref().is_some_and(|c| clean_name(c) == *name) {
                    Presence::Connecting
                } else if facts.presence == crate::model::facts::Presence::CantPlay {
                    Presence::CantPlay
                } else {
                    Presence::Available
                };
                let row = SpeakerRow {
                    id: s.id.clone(),
                    name: facts.name.clone(),
                    kind: facts.kind.clone(),
                    presence,
                    added_by_address: s.manual,
                };
                Some((row, s.hidden))
            })
            .collect()
    }

    /// What kind of speaker `id` is, from what discovery announced.
    fn kind_of(&self, id: &str) -> SpeakerKind {
        let app = &self.app;
        if is_sendspin_id(id) {
            return SpeakerKind::Sendspin;
        }
        if id.starts_with("airplay:pair:") {
            return SpeakerKind::HomePodPair;
        }
        if id.starts_with("airplay:") {
            return match app.find_airplay_renderer(id) {
                Some(r) if r.is_homepod() => SpeakerKind::HomePod,
                Some(r) if r.model.as_deref().is_some_and(|m| m.starts_with("AppleTV")) => SpeakerKind::AppleTv,
                _ => SpeakerKind::AirPlay,
            };
        }
        match app.discovery.as_deref().and_then(|d| d.find_by_id(id)) {
            Some(r) if r.is_sonos() && r.is_group() => SpeakerKind::SonosGroup,
            Some(r) if r.is_sonos() && r.stereo_pair => SpeakerKind::SonosPair,
            Some(r) if r.is_sonos() => SpeakerKind::Sonos,
            // What discovery says of it, never a guess from its name: many
            // a speaker's own name has a " + " in it.
            _ => SpeakerKind::Other { maker: None },
        }
    }

    /// The tone `id` plays with: its own, or the app-wide curve.
    fn tone_of(&self, id: &str) -> crate::equalizer::EqSettings {
        let uc = self.app.user_config.lock().unwrap();
        uc.speaker_settings.get(id).and_then(|s| s.tone.clone()).unwrap_or_else(|| uc.equalizer.clone())
    }

    /// Use the panel's identity check before applying a speaker setting to both ways.
    fn airplay_twin(&self, id: &str) -> Option<crate::airplay::AirPlayRenderer> {
        let native = self.app.discovery.as_ref()?.find_by_id(id)?;
        self.app.airplay_discovery.as_ref()?.renderers().into_iter().find(|r| {
            r.ip == native.ip && crate::engine::place_driver::speaker_for_pick(&self.app, &r.stable_id()).as_str() == id
        })
    }

    fn transport_ids(&self, id: &str) -> Vec<String> {
        let mut ids = vec![id.to_owned()];
        if let Some(twin) = self.airplay_twin(id) { ids.push(twin.stable_id()); }
        ids
    }

    /// Keep edits to both ways together with other fields the engine may have saved.
    fn change_speaker(&self, id: &str, edit: impl Fn(&mut crate::user_config::SpeakerSettings)) -> Vec<String> {
        let ids = self.transport_ids(id);
        let mut cfg = self.app.user_config.lock().unwrap();
        for id in &ids {
            if crate::airplay::discovery::is_instance_id(id) { continue; }
            let entry = cfg.speaker_settings.entry(id.clone()).or_default();
            edit(entry);
            if entry.is_default() { cfg.speaker_settings.remove(id); }
        }
        cfg.save();
        ids
    }

    fn playing_id(&self) -> Option<String> {
        self.app.session.lock().unwrap().as_ref().map(|s| s.stable_id())
    }

    /// Start looking for a speaker at `address`, on a thread of its own.
    fn find(&self, address: String, name: String) {
        let seq = {
            let mut inner = self.inner.lock().unwrap();
            inner.probe_seq += 1;
            inner.probe = Probe::Checking { address: address.clone() };
            inner.probe_seq
        };
        let inner = self.inner.clone();
        let app = self.app.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-probe".into()).spawn(move || {
            let (result, airplay) = probe(&app, &address, &name);
            let mut i = inner.lock().unwrap();
            if i.probe_seq == seq {
                i.probe = result;
                i.probed_airplay = airplay;
            }
        });
        if spawned.is_err() {
            self.inner.lock().unwrap().probe = Probe::Invalid(w!(self.lang(), SetProbeNoThread));
        }
    }

    fn add(&self, kind: ManualKind, name: &str, host: &str, port: &str, receiver: Option<crate::airplay::AirPlayRenderer>) {
        let r = self.app.add_probed_speaker(kind, name, host, port, receiver);
        let mut inner = self.inner.lock().unwrap();
        inner.probe = match r {
            Ok(id) => Probe::Added(id),
            Err(why) => Probe::Invalid(why),
        };
    }
}

/// A speaker list name without the suffixes the old window added (*(AirPlay)*,
/// *(Sendspin)*, *, password*…).
fn clean_name(name: &str) -> String {
    let mut n = name.trim().to_string();
    loop {
        let Some(open) = n.rfind(" (") else { break };
        if !n.ends_with(')') {
            break;
        }
        let inside = &n[open + 2..n.len() - 1];
        let ours = ["AirPlay", "Sendspin", "UPnP", "stereo pair", "added manually"].iter().any(|w| inside.contains(w));
        if !ours {
            break;
        }
        n.truncate(open);
    }
    if let Some(stripped) = n.strip_suffix(", password") {
        n = stripped.to_string();
    }
    n
}

/// What answers at `address`: an AirPlay receiver, a Sonos, or both.
fn probe(app: &App, address: &str, name: &str) -> (Probe, Option<crate::airplay::AirPlayRenderer>) {
    let host = address.trim();
    let ip = match manual_speakers::resolve_ipv4(host, 7000) {
        Ok(ip) => ip,
        Err(why) => return (Probe::Invalid(why), None),
    };
    let mut ways = Vec::new();
    // A Sonos answers with its description on port 1400.
    if let Ok(xml) = crate::ssdp::http_get(&format!("http://{ip}:1400/xml/device_description.xml"), Duration::from_secs(3)) {
        let room = tag(&xml, "roomName").or_else(|| tag(&xml, "friendlyName"));
        let found = if name.is_empty() { room.unwrap_or_else(|| host.to_string()) } else { name.to_string() };
        ways.push(Found { name: found, kind: SpeakerKind::Sonos, delay_ms: crate::delay::UPNP_OWN_MS, way: Way::Upnp });
    }
    // An AirPlay receiver accepts a connection on port 7000.
    let receiver = manual_speakers::probe_info(SocketAddr::new(IpAddr::V4(ip), 7000), Duration::from_secs(3)).ok().map(|info| {
        let found = if !name.is_empty() { name.to_string() } else {
            info.as_ref().and_then(|i| i.name.clone()).unwrap_or_else(|| host.to_string())
        };
        let entry = manual_speakers::ManualSpeaker { kind: ManualKind::AirPlay, name: found.clone(), host: host.into(), port: 7000 };
        let receiver = manual_speakers::airplay_renderer(&entry, ip, info.as_ref());
        let delay_ms = app.probed_airplay_delay(receiver.clone());
        ways.push(Found { name: found, kind: SpeakerKind::AirPlay, delay_ms, way: Way::AirPlay });
        receiver
    });
    let listed = app.user_config.lock().unwrap().manual_speakers.clone();
    match found_at(host, ways, &listed) {
        found @ Probe::Found { .. } => (found, receiver),
        other => (other, None),
    }
}

/// What the page is told of the `ways` that answered at `address`. A way
/// that is already in the list isn't offered again: what is left is the
/// other way to the same speaker. Where every way that answered is in the
/// list, the page says so, in the words *Add* would get.
pub(crate) fn found_at(address: &str, mut ways: Vec<Found>, listed: &[manual_speakers::ManualSpeaker]) -> Probe {
    let mut refused = None;
    ways.retain(|found| {
        let (kind, host, port) = manual_entry(found.way, address);
        // One that can't be added for another reason is told so by *Add*.
        if manual_speakers::validate(kind, "", &host, port, &[]).is_err() { return true; }
        match manual_speakers::validate(kind, "", &host, port, listed) {
            Ok(_) => true,
            Err(why) => {
                refused = Some(why);
                false
            }
        }
    });
    match (ways.is_empty(), refused) {
        (true, Some(why)) => Probe::Invalid(why),
        (true, None) => Probe::Nothing { address: address.to_string() },
        (false, _) => Probe::Found { address: address.to_string(), ways },
    }
}

/// What *Add* makes of an address that answered by `way`: the kind, and
/// the host and port its entry is kept under.
fn manual_entry(way: Way, address: &str) -> (ManualKind, String, &'static str) {
    match way {
        Way::AirPlay => (ManualKind::AirPlay, address.to_string(), "7000"),
        Way::Upnp => {
            let host = match manual_speakers::resolve_ipv4(address, 1400) {
                Ok(ip) => ip.to_string(),
                Err(_) => address.to_string(),
            };
            (ManualKind::Upnp, format!("http://{host}:1400/xml/device_description.xml"), "")
        }
    }
}

/// The text of the first `<name>` element in `xml`.
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find("</")? + start;
    let t = xml[start..end].trim();
    (!t.is_empty()).then(|| t.to_string())
}

impl App {
    /// Apply the tone of the speaker that plays (its own, or the app-wide
    /// equalizer it had before tone was kept per speaker) to the stream.
    /// Called whenever a session begins or ends.
    pub(crate) fn tone_follows_speaker(&self) {
        let id = self.session.lock().unwrap().as_ref().map(|s| s.stable_id());
        let eq = {
            let uc = self.user_config.lock().unwrap();
            id.and_then(|id| uc.speaker_settings.get(&id).and_then(|s| s.tone.clone())).unwrap_or_else(|| uc.equalizer.clone())
        };
        self.eq_preview(&eq);
    }

}

impl SettingsPort for AppSettings {
    fn accepts_shortcuts(&self, keys: &crate::platform::DelayKeys) -> bool {
        self.app.delay_shortcuts.lock().unwrap().upgrade().is_some_and(|s| s.lock().unwrap().accepts(keys))
    }

    #[cfg(windows)]
    fn windows_key_down(&self) -> bool {
        crate::platform::win::windows_key_down()
    }

    fn speakers(&self) -> SpeakersView {
        let app = &self.app;
        let (hidden, shown): (Vec<_>, Vec<_>) = self.rows().into_iter().partition(|(_, h)| *h);
        let networks = app.speaker_search_enabled().then(|| {
            let st = app.discovery_net_status();
            let adapters = app.network_adapters();
            let networks = self.networks();
            let looking = match &st.scope {
                Resolved::All => Looking::On(
                    adapters
                        .iter()
                        .filter_map(|a| {
                            a.usable_ipv4().map(|ip| NetworkPlace { adapter: a.name.clone(), network: network_name(&networks, a), address: ip.to_string() })
                        })
                        .collect(),
                ),
                Resolved::Active { name, ip } => {
                    let network = adapters.iter().find(|a| a.ipv4.contains(ip)).and_then(|a| network_name(&networks, a));
                    Looking::On(vec![NetworkPlace { adapter: name.clone(), network, address: ip.to_string() }])
                }
                Resolved::Paused { name } => Looking::AdapterOff { adapter: name.clone() },
            };
            Networks {
                adapters: adapters.iter().map(|a| Adapter { key: a.key.clone(), name: a.name.clone() }).collect(),
                chosen: st.selected.as_ref().map(|s| s.key.clone()),
                looking,
                pinned: st.pinned.map(|ip| ip.to_string()),
            }
        });
        SpeakersView {
            networks,
            speakers: shown.into_iter().map(|(r, _)| r).collect(),
            hidden: hidden.into_iter().map(|(r, _)| r).collect(),
            sendspin: app.is_sendspin_available().then(|| app.is_sendspin_enabled()),
        }
    }

    fn speaker(&self, id: &str) -> Option<SpeakerView> {
        let app = &self.app;
        let row = self.rows().into_iter().find(|(r, _)| r.id == id).map(|(r, _)| r).or_else(|| {
            let cfg = app.user_config.lock().unwrap();
            let stored = cfg.speaker_settings.get(id);
            let remembered = cfg.sound_place.as_ref().is_some_and(|p| p.named.iter().chain(&p.place).any(|k| k.as_str() == id));
            if stored.is_none() && !remembered { return None; }
            // Never its id: the name it was last listed under, else the word.
            let name = stored
                .and_then(|s| s.show_as.clone().filter(|n| !n.trim().is_empty()).or_else(|| s.seen_name.clone()))
                .unwrap_or_else(|| w!(self.lang(), KindSpeaker));
            drop(cfg);
            Some(SpeakerRow { id: id.into(), kind: self.kind_of(id), name, presence: Presence::NotFound { last_seen: None },
                added_by_address: false })
        })?;
        let shown_name = row.name.clone();
        let stored = app.speaker_settings(id);
        let twin = self.airplay_twin(id);
        let airplay = app.find_airplay_renderer(id).or(twin.clone());
        let model = app.discovery.as_ref().and_then(|d| d.find_by_id(id)).and_then(|r| r.model_name)
            .or_else(|| airplay.as_ref().and_then(|r| r.model.clone()));
        // Song titles reach AirPlay 1 receivers and Sendspin speakers.
        let titles = matches!(row.kind, SpeakerKind::Sendspin) || airplay.as_ref().map_or(
            matches!(row.kind, SpeakerKind::AirPlay | SpeakerKind::AppleTv),
            |r| r.transport() == Some(crate::airplay::Transport::RaopLegacy),
        );
        let song_titles = titles.then(|| app.song_titles_for(id));
        let tone = self.tone_of(id);
        let connection = match &row.kind {
            SpeakerKind::Sonos | SpeakerKind::SonosPair | SpeakerKind::SonosGroup if twin.is_some() => "Sonos / AirPlay",
            SpeakerKind::Sonos | SpeakerKind::SonosPair | SpeakerKind::SonosGroup => "UPnP, Sonos",
            SpeakerKind::Other { .. } => "UPnP",
            SpeakerKind::Sendspin => "Sendspin",
            SpeakerKind::HomePodPair => "AirPlay 2",
            _ if airplay.as_ref().is_some_and(|r| r.requires_airplay2()) => "AirPlay 2",
            _ => "AirPlay",
        };
        let address = app.find_manual_speaker(id).map(|m| m.host).or_else(||
            app.speaker_view_opts(true).speakers.into_iter().find(|s| s.id == id).map(|s| s.ip));
        let ids = self.transport_ids(id);
        // Nothing is kept under the id of a receiver that announces another
        // speaker's identity (see `change_speaker`): its page offers no
        // setting that would have to be kept.
        let kept = !crate::airplay::discovery::is_instance_id(id);
        let (saved_password, saved_pairing) = {
            let cfg = app.user_config.lock().unwrap();
            let has = |table: &str, id: &str| {
                let path = crate::secret_store::pointer(&[table.into(), id.into()]);
                cfg.locked_secrets.iter().any(|n| n.pointer.as_ref() == Some(&path))
            };
            (ids.iter().any(|id| cfg.airplay_passwords.contains_key(id) || has("airplay_passwords", id)),
             ids.iter().any(|id| cfg.airplay_pairings.contains_key(id) || has("airplay_pairings", id) ||
                 id.strip_prefix("sendspin:").and_then(|i| cfg.sendspin.pinned_client_id(i)).is_some()))
        };
        Some(SpeakerView {
            saved_password,
            password_removal_unsaved: app.unsaved_closures().contains(&crate::app::Closing::Password(id.into())),
            saved_pairing,
            details: Details {
                model: model.clone(),
                address,
                connection: Some(connection.to_string()),
            },
            row,
            volume_limit: kept.then(|| stored.volume_limit.unwrap_or(100).min(100)),
            tone: kept.then(|| (tone.bands_db[0], tone.bands_db[crate::equalizer::EQ_BANDS - 1])),
            song_titles: song_titles.filter(|_| kept),
            show_as: kept.then(|| stored.show_as.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| shown_name.clone())),
            can_hide: kept,
            allowed: self.allowed_on_page(id).into_iter().map(|(_, d)| Allowed { name: d.name, address: d.address.to_string() }).collect(),
            group: self.group_rooms(id),
        })
    }

    fn general(&self) -> GeneralView {
        let app = &self.app;
        let problem = self.inner.lock().unwrap().sign_in_problem.clone();
        let start = match problem {
            Some(why) => Err(why),
            None => Ok(crate::autostart::is_enabled()),
        };
        let cfg = app.user_config.lock().unwrap();
        GeneralView {
            what_plays: Some(if cfg.only_some_apps { WhatPlays::OnlySentApps } else { WhatPlays::Everything }),
            play_calls: Some(cfg.play_calls),
            switch_back_after_quiet: cfg.switch_back_after_quiet,
            notes_by_clock: cfg.notes_by_clock,
            start_at_sign_in: Some(start),
            shortcuts: Some(Shortcuts {
                on: cfg.delay_shortcuts,
                remove: cfg.delay_keys.0[0].clone(),
                add: cfg.delay_keys.0[1].clone(),
                larger: "Shift".into(),
                status: app.delay_shortcuts.lock().unwrap().upgrade()
                    .map_or([crate::platform::KeyStatus::Rejected; 3], |keys| keys.lock().unwrap().status()),
            }),
            language: None,
        }
    }

    fn music_assistant(&self) -> MaView {
        use crate::sendspin::source::SourceState;
        let app = &self.app;
        let state = app.sendspin_source_state();
        let (found_by, failed, streaming) = match &state {
            Some(SourceState::NeedsPairing { server } | SourceState::PairedIdle { server }) => (Some(server.clone()), None, false),
            Some(SourceState::Connected { server, streaming }) => (Some(server.clone()), None, *streaming),
            Some(SourceState::Failed(why)) => (None, Some(why.clone()), false),
            _ => (None, None, false),
        };
        // The last step stays done across restarts: the time it last
        // played is saved. Today's is said without its date.
        let played_at = app.user_config.lock().unwrap().sendspin.source_played_unix;
        let played = if streaming {
            Some(None)
        } else {
            played_at.map(|t| earlier_day(t, now_unix(), self.desktop.utc_offset_secs()))
        };
        // Music Assistant has to reach this PC. While it hasn't, a network
        // the app looks on that Windows treats as public is worth saying.
        let public_network = (found_by.is_none() && failed.is_none())
            .then(|| find_lines(&app.discovery_net_status().scope, &app.network_adapters(), &self.networks(), 0))
            .into_iter()
            .flatten()
            .find_map(|l| match l {
                FindLine::Profile { network, private: false } => Some(network),
                _ => None,
            });
        let appears_as = app.sendspin_source_name();
        let (previous_name, connected_at) = match app.connected_ma_names() {
            Some((name, id, address)) => ((name != appears_as).then_some(name), Some((id, address))),
            None => (None, None),
        };
        MaView {
            offer: app.is_sendspin_available().then(|| app.is_sendspin_source_enabled() || app.user_config.lock().unwrap().sendspin.source_enabled),
            failed,
            previous_name,
            connected_at,
            appears_as,
            found_by,
            paired_connection: matches!(state, Some(SourceState::Connected { .. } | SourceState::PairedIdle { .. })),
            picked: app.is_ma_output_selected(),
            code: app.sendspin_source_code().map(|(code, _, until)| (code, Some(seconds_until(until)))),
            paired_with: app.sendspin_paired_servers(),
            played,
            paused: app.is_sendspin_pairing_paused(),
            token: app.is_sendspin_source_enabled().then(|| app.sendspin_pairing_token()),
            public_network,
        }
    }

    fn music_assistant_elsewhere(&self) -> Option<Elsewhere> {
        let ports = self.app.sendspin_source_ports()?;
        Some(Elsewhere {
            addresses: self.app.music_assistant_addresses().iter().map(|ip| ip.to_string()).collect(),
            port: ports.port,
            wanted: ports.wanted,
            refused: ports.refused,
        })
    }

    fn privacy(&self) -> PrivacyView {
        let app = &self.app;
        let on = app.is_web_ui_enabled();
        let owner = |key: &str| {
            if key.is_empty() { return (String::new(), String::new()); }
            let id = crate::engine::place_driver::speaker_for_pick(app, key).as_str().to_string();
            let name = self.group_rooms(&id).map(|g| g.leader).or_else(|| app.speaker_name(&id)).unwrap_or_else(|| id.clone());
            (id, name)
        };
        let mut permissions: Vec<_> = app.allowances().into_iter().map(|(key, d, scope)| {
            let (speaker, speaker_name) = owner(&key);
            ListeningPermission { speaker, speaker_name, device: Allowed { name: d.name, address: d.address.to_string() }, scope, unsaved: false }
        }).collect();
        let failures = app.unsaved_revocations();
        for ((key, address), name) in failures {
            let (speaker, speaker_name) = owner(&key);
            permissions.push(ListeningPermission { speaker, speaker_name, device: Allowed { name, address: address.to_string() }, scope: ListeningScope::Remembered, unsaved: true });
        }
        let allowed: std::collections::HashSet<_> = permissions.iter().filter(|p| !p.unsaved && p.scope != ListeningScope::AwaitingIdentity)
            .map(|p| (p.speaker.clone(), p.device.address.clone())).collect();
        let refused = app.listening_requests();
        let mut seen = std::collections::HashSet::new();
        let closures = app.unsaved_closures();
        let mode = app.listening_mode();
        let blocked: Vec<_> = app.user_config.lock().unwrap().blocked_devices.iter()
            .map(|d| Allowed { name: d.name.clone(), address: d.address.to_string() }).collect();
        let connection = app.listening_connection();
        let notices = connection.as_ref().map(|(key, n)| {
            let place = crate::engine::place_driver::speaker_for_pick(app, key);
            app.listening_notices(&place, key, *n)
        }).unwrap_or_default();
        let moved = app.link_move();
        PrivacyView {
            speaker_addresses: app.stream_gate.speaker_addresses(),
            permissions,
            notices, blocked: blocked.clone(), mode,
            only_playing_unsaved: mode == ListeningMode::AlwaysBlock && closures.contains(&crate::app::Closing::AnyDevice),
            refused: Some(
                refused.into_iter().filter(|r| !r.playing && !r.stopped && !blocked.iter().any(|d| d.address == r.address.to_string())
                    && (mode == ListeningMode::AlwaysBlock || connection.is_none() || r.speaker.is_none()))
                    .filter_map(|r| {
                        // A device allowed since for the speaker it asked
                        // beside is listed with that speaker's allowed ones.
                        let beside = self.beside(&r);
                        let id = beside.as_ref().map_or("", |id| id.as_str());
                        if allowed.contains(&(id.to_owned(), r.address.to_string())) || !seen.insert((beside.clone(), r.address)) {
                            return None;
                        }
                        let at = self.seen_of(r.at);
                        let address = r.address.to_string();
                        let group_of = beside.map(|id| {
                            let id = id.as_str().to_owned();
                            let name = self.group_rooms(&id).map(|g| g.leader)
                                .or_else(|| app.speaker_name(&id)).unwrap_or_else(|| w!(self.lang(), KindSpeaker));
                            (id, name)
                        });
                        let part_of = r.speaker.as_ref().is_some_and(|key| app.reported_member(key, r.address));
                        Some(Refused { part_of, temporary: !r.identity.known(), name: (r.name != address).then_some(r.name), address, at, group_of })
                    })
                    .collect(),
            ),
            phone: Some(Phone {
                on,
                link: on.then(|| app.web_link()).flatten(),
                problem: self.inner.lock().unwrap().phone_problem.clone(),
                moved: moved.as_ref().filter(|m| m.phone).map(|m| link_moved_line(self.lang(), m)),
                moved_unsaved: moved.as_ref().is_some_and(|m| m.phone && !m.saved),
                off_unsaved: !on && closures.contains(&crate::app::Closing::Phone),
            }),
            api: Some({
                let moved = moved.filter(|m| m.scripts);
                let address = format!("http://{}/api", std::net::SocketAddr::new(app.this_pc_address(), app.stream_port()));
                let usable = app.web_access.api_enabled();
                let cfg = app.user_config.lock().unwrap();
                Api {
                    off_unsaved: !cfg.scripts_enabled && closures.contains(&crate::app::Closing::Scripts),
                    address,
                    on: cfg.scripts_enabled,
                    key: cfg.scripts_key.clone(),
                    usable: cfg.scripts_enabled && usable,
                    moved_unsaved: moved.as_ref().is_some_and(|m| !m.saved),
                    moved: moved.map(|m| if m.saved { w!(self.lang(), SetKeyMoved, old = m.old, new = m.new) } else { w!(self.lang(), SetKeyMoveUnsaved) }),
                }
            }),
        }
    }

    fn about(&self) -> AboutView {
        self.about_as(crate::release_version().is_none())
    }

    fn advanced(&self) -> AdvancedSettings {
        let app = &self.app;
        let uc = app.user_config.lock().unwrap();
        AdvancedSettings {
            at_once: Some(uc.delay_at_once),
            catch_up_frames: Some(app.latency_adjust_step_frames.load(Ordering::Relaxed)),
            drift_ppm: Some(app.rate_fudge_ppm.load(Ordering::Relaxed)),
            silence_pace_ms: Some(app.silence_pace_ms.load(Ordering::Relaxed) as u32),
            realtime: Some(uc.prefer_realtime_airplay),
            mfi: Some(uc.airplay_mfi_encryption),
            uncompressed_alac: Some(uc.airplay_uncompressed_alac),
        }
    }

    fn live_counters(&self) -> Option<Vec<(String, String)>> {
        Some(self.app.diagnostics_snapshot().rows().into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn carried_over(&self) -> Option<CarriedOver> {
        let uc = self.app.user_config.lock().unwrap().clone();
        let earlier = uc.earlier_delays();
        let default = crate::delay::Earlier::default();
        (earlier != default).then(|| {
            let listed = crate::engine::facts::speaker_list(&self.app);
            let speakers = listed.iter().filter(|r| r.id.as_str().starts_with("airplay:"))
                .filter(|r| self.app.delay_carried_over(r.id.as_str(), self.app.delay_status_of(r.id.as_str()).kind))
                .map(|r| r.twin.as_ref().and_then(|id| listed.iter().find(|other| other.id == *id)).unwrap_or(r).name.clone())
                .collect();
            CarriedOver {
                airplay_ms: (earlier.buffer_ms != default.buffer_ms).then_some(earlier.buffer_ms),
                homepod_ms: (earlier.homepod_ms != default.homepod_ms).then_some(earlier.homepod_ms),
                homepod_buffered: earlier.homepod_buffered,
                speakers,
            }
        })
    }

    fn driver_again(&self) -> DriverAgain {
        let mut inner = self.inner.lock().unwrap();
        inner.driver_page_hidden = false;
        if let Some(state) = &inner.driver_again {
            return state.clone();
        }
        if let Some((offered, at)) = inner.driver_offered {
            if at.elapsed() < DRIVER_OFFER_FOR {
                return if offered { DriverAgain::Ready } else { DriverAgain::Off };
            }
        }
        drop(inner);
        let offered = self.desktop.can_reinstall_driver();
        let mut inner = self.inner.lock().unwrap();
        inner.driver_offered = Some((offered, Instant::now()));
        inner.driver_again.clone().unwrap_or(if offered { DriverAgain::Ready } else { DriverAgain::Off })
    }

    fn driver_page_hidden(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.driver_page_hidden = true;
        if matches!(inner.driver_again, Some(DriverAgain::Ended(_))) {
            inner.driver_again = None;
        }
    }

    fn start_delay_check(&self, connection: u64, way: crate::model::situation::WayChoice, shown_ms: u32) -> Option<crate::delay::check::Check> { self.app.start_delay_check(connection, way, shown_ms) }
    fn finish_delay_check(&self, run: &crate::delay::check::Check, heard: crate::airplay::record::Heard) -> bool { self.app.finish_delay_check(run, heard) }
    fn chime_check(&self, speaker: &crate::model::SpeakerId) -> ChimeCheck {
        use crate::http_server::ChimeEvidence;
        let observation = self.app.hub.chime.lock().unwrap().as_ref()
            .filter(|a| &a.speaker == speaker).map(|a| (a.evidence, a.fetched));
        match observation {
            Some((ChimeEvidence::Play { .. }, true)) => ChimeCheck::Requested,
            Some((ChimeEvidence::Play { accepted, .. }, false)) if accepted.elapsed().as_secs() < 5 => ChimeCheck::Waiting,
            Some((ChimeEvidence::Play { ip, .. }, false)) => ChimeCheck::NotFetched(self.public_network_toward(ip)),
            Some((ChimeEvidence::AirPlay { reached: Some(crate::airplay::Reached::Yes), .. }, _)) => ChimeCheck::Reached,
            Some((ChimeEvidence::AirPlay { reached: reached @ Some(crate::airplay::Reached::No { .. }), ip, .. }, _)) => {
                let public = self.public_network_toward(ip);
                if says_not_reached(reached, public.is_some()) { ChimeCheck::NotReached(public) } else { ChimeCheck::Unknown }
            }
            _ => ChimeCheck::Unknown,
        }
    }

    fn chime_muted(&self, speaker: &crate::model::SpeakerId) -> Option<bool> {
        self.app.hub.chime.lock().unwrap().as_ref().filter(|a| &a.speaker == speaker).and_then(|a| a.muted)
    }

    fn playback_check(&self, scene: &crate::model::scene::Scene) -> PlaybackCheck {
        use crate::model::situation::Standing;
        let app = &self.app;
        let place = scene.situation.place_speaker();
        let mut c = PlaybackCheck {
            speaker: place.map(|id| scene.speaker_name(id)),
            playing: None,
            windows: None,
            connected: None,
            taking: None,
            group_leader: None,
            turned_away: Vec::new(),
            public_network: None,
            public_network_near: false,
            not_reached: false,
            airplay: None,
            volume: None,
            untested: false,
            apple_tv: false,
            on_short: false,
            server_away: false,
        };
        let Some(id) = place else {
            return c;
        };
        c.apple_tv = scene.speaker(id).is_some_and(|row| row.kind == SpeakerKind::AppleTv);
        // Each link is checked only while the ones before it hold. Whether
        // something plays, an app on another output and the volume come
        // from the state the panel shows; that the app can't read the
        // sound, and the links about the connection, come from the app.
        //
        // 1. Something plays: sound that goes to the place, or an app that
        // stayed on another output of this PC, which is then named.
        let elsewhere: Vec<_> = scene.situation.standing.iter().filter_map(|s| match s {
            Standing::AppElsewhere { app, output } => {
                let output = scene.outputs.iter().find(|o| o.id == *output).map_or_else(|| output.as_str().to_string(), |o| scene.output_label(o));
                Some((app.clone(), output))
            }
            _ => None,
        }).collect();
        let sent = scene.situation.input_active;
        c.playing = Some(match elsewhere.first() {
            _ if sent => Ok(None),
            Some((app, _)) => Ok(Some(app.clone())),
            _ => Err(None),
        });
        // 2. Windows sends it to the app's output, and the app reads it
        // there. An app that stayed on another output ends the check only
        // while nothing goes to the place: the speaker may be playing the
        // rest, and the links after this one say whether it does.
        let lost = sent && app.sound_input_lost();
        let elsewhere = (!elsewhere.is_empty()).then_some(WindowsSends::AppsElsewhere(elsewhere));
        c.windows = Some(match elsewhere {
            _ if lost => Err(WindowsSends::InputLost),
            Some(found) if sent => Ok(found),
            Some(found) => Err(found),
            None if sent => Ok(WindowsSends::ToUs),
            None => return c,
        });
        if matches!(c.windows, Some(Err(_))) {
            return c;
        }
        let level = scene.volume.place.as_ref().map(|l| (l.value, l.muted));
        // 3. Connected. Music Assistant's server connects to the app:
        // choosing Music Assistant binds a session with or without it.
        c.server_away = id.is_music_assistant()
            && !matches!(app.sendspin_source_state(), Some(crate::sendspin::source::SourceState::Connected { .. }));
        let bound = {
            let session = app.session.lock().unwrap();
            if scene.connection != 0 && session.is_some() && app.session_number() != scene.connection {
                return c;
            }
            !c.server_away && scene.connection != 0 && session.as_ref().is_some_and(|s| !s.is_dead())
        };
        c.connected = Some(if bound { Ok(()) } else { Err(()) });
        if !bound {
            return c;
        }
        let status = app.delay_status();
        let kind = status.as_ref().map(|s| s.kind);
        c.untested = matches!(kind, Some(Kind::HomePodPair { .. }));
        c.on_short = c.untested || status.as_ref().and_then(|s| s.choice) == Some(crate::delay::DelayChoice::Short);
        // A pause pressed on the speaker that left sound going, sent and
        // not heard: the panel's note says the same.
        let paused = scene.situation.standing.iter().any(|s| matches!(s, Standing::PausedAtSpeaker { .. }));
        let taking = match kind {
            _ if paused => Taking::Paused,
            Some(Kind::Upnp) => {
                // The devices privacy turned away during this connection,
                // whether the speaker takes the sound or not: one may play
                // part of it (its sub, a room grouped with it), or all of
                // it. Whether one does, the app can't tell.
                c.turned_away = self.turned_away_now(id);
                if !c.turned_away.is_empty() {
                    c.group_leader = self.group_rooms(id.as_str()).map(|g| g.leader);
                }
                match app.upnp_reception(scene.connection) {
                    Some(crate::app::UpnpReception::Renderer { coordinator: Some(name) }) => Taking::Renderer(name),
                    Some(crate::app::UpnpReception::Renderer { coordinator: None }) => Taking::Yes,
                    Some(crate::app::UpnpReception::Other(name)) => Taking::OtherReader(name),
                    None => return c,
                    Some(crate::app::UpnpReception::NoReader) => {
                        // Nothing fetches the sound. With no device turned
                        // away either, nothing reached this PC for it: a
                        // network Windows treats as public may be why. Windows
                        // Firewall is stricter there, and such networks often
                        // keep their devices apart.
                        if c.turned_away.is_empty() {
                            if let Some((network, near)) = self.public_network_toward_speaker() {
                                c.public_network = Some(network);
                                c.public_network_near = near;
                            }
                        }
                        // The speaker can be reached by AirPlay as well.
                        Taking::NotAsking { two_ways: scene.speaker(id).is_some_and(|row| row.airplay_way().is_some()) }
                    }
                }
            }
            Some(Kind::AirPlay { .. } | Kind::HomePod { .. } | Kind::HomePodPair { .. }) => {
                // An AirPlay speaker keeps time with this PC and has to
                // reach it for that. Whether one that hasn't plays, the
                // app still can't tell: what its session shows of the
                // clock, and what a person said of the way it is sent, go
                // along for the step to say.
                c.airplay = app.airplay_way_now().and_then(|(speaker, way)| {
                    Some(AirPlayCheck { evidence: app.airplay_evidence(&speaker)?, record: app.airplay_way_record(&speaker, way) })
                });
                let reached = app.speaker_reached_this_pc();
                if matches!(reached, Some(crate::airplay::Reached::No { .. })) {
                    let public = self.public_network_toward_speaker();
                    if says_not_reached(reached, public.is_some()) {
                        c.not_reached = true;
                        if let Some((network, near)) = public {
                            c.public_network = Some(network);
                            c.public_network_near = near;
                        }
                    }
                }
                Taking::CantTell
            }
            // Music Assistant's server is connected and hasn't started this
            // PC's sound: the panel's note says the same.
            _ if scene.situation.standing.contains(&Standing::MusicAssistantNotStarted) => Taking::NotAsking { two_ways: false },
            Some(Kind::MusicAssistant) if matches!(app.sendspin_source_state(), Some(crate::sendspin::source::SourceState::Connected { streaming: true, .. })) => Taking::Yes,
            _ => Taking::CantTell,
        };
        let broken = matches!(taking, Taking::NotAsking { .. } | Taking::Paused | Taking::OtherReader(_));
        c.taking = Some(taking);
        if broken {
            return c;
        }
        c.volume = level.map(|(level, muted)| volume_found(level, muted));
        c
    }

    fn discovery_check(&self) -> DiscoveryCheck {
        let app = &self.app;
        let st = app.discovery_net_status();
        let found = self.rows().iter().filter(|(row, hidden)| !*hidden || matches!(row.presence, Presence::PlayingNow | Presence::Ready)).count();
        let mut lines = find_lines(&st.scope, &app.network_adapters(), &self.networks(), found);
        if app.airplay_discovery_error().is_some() {
            lines.push(FindLine::AirPlaySearchFailed);
        }
        if app.sendspin_discovery_error().is_some() {
            lines.push(FindLine::SendspinSearchFailed);
        }
        if let Some(why) = app.search_status.lock().unwrap().error.clone() {
            let adapter = match st.scope {
                Resolved::Active { name, .. } | Resolved::Paused { name } => name,
                Resolved::All => w!(self.lang(), SetAllNetworks).to_lowercase(),
            };
            lines.push(FindLine::Failed { adapter, why });
        }
        DiscoveryCheck { lines }
    }

    fn password_once(&self, id: &str) -> bool {
        self.app.password_dialog(id, "").one_session
    }

    fn wanted_dialog(&self) -> Option<Wanted> {
        let app = &self.app;
        if let Some(mut ask) = app.pairing_code_ask() {
            ask.name = clean_name(&ask.name);
            return Some(Wanted::PairingCode(ask));
        }
        if let Some(p) = app.pending_sendspin_pairing() {
            return Some(Wanted::SendspinCode(SendspinAsk {
                id: p.id,
                name: clean_name(&p.name),
                kind: p.kind,
                seconds_left: p.until.map(seconds_until),
                identity_changed: p.identity_changed,
                lost: p.lost_credential,
                wrong: false,
            }));
        }
        if let Some((code, server, until)) = app.sendspin_source_code() {
            if self.inner.lock().unwrap().ma_code_closed.as_deref() != Some(code.as_str()) {
                return Some(Wanted::MaCode(MaCodeShow { code, server, seconds_left: Some(seconds_until(until)) }));
            }
        }
        None
    }

    fn probe(&self) -> Probe {
        let probe = self.inner.lock().unwrap().probe.clone();
        // The speaker this page added was removed since: nothing is added
        // here any more, and its entry can be sent again.
        if let Probe::Added(id) = &probe {
            if self.app.find_manual_speaker(id).is_none() {
                let mut inner = self.inner.lock().unwrap();
                if inner.probe == probe { inner.probe = Probe::Idle; }
                return inner.probe.clone();
            }
        }
        probe
    }

    fn tone(&self, id: &str) -> Option<ToneView> {
        let name = self.app.speaker_name(id).unwrap_or_else(|| id.into());
        let playing = self.playing_id().as_deref() == Some(id);
        Some(ToneView {
            name,
            eq: self.tone_of(id),
            headroom_db: playing.then(|| self.app.eq_report()).flatten().map(|r| r.auto_attenuation_db).filter(|d| *d < 0.0),
        })
    }

    fn report_for(&self, parts: ReportParts, speaker: Option<&str>) -> String {
        let lang = self.lang();
        let mut out = Vec::new();
        if parts.versions {
            out.push(w!(lang, SetReportVersionLine, version = crate::display_version(), os = std::env::consts::OS));
        }
        let visible = if speaker.is_none() && (parts.speakers || parts.diagnostics) {
            crate::engine::facts::speaker_list(&self.app).into_iter()
                .filter(|room| !room.hidden && !(room.id.as_str().starts_with("airplay:") && room.twin.is_some()))
                .collect()
        } else { Vec::new() };
        let ids = speaker.map(|id| self.transport_ids(id))
            .unwrap_or_else(|| visible.iter().map(|s| s.id.as_str().to_owned()).collect());
        if parts.diagnostics {
            out.push(self.app.report_snapshot(self.app.diagnostics_snapshot(), &ids, parts.speakers, parts.versions));
        }
        if let Some(page) = speaker.filter(|_| parts.speakers).and_then(|id| self.speaker(id)) {
            let name = page.group.as_ref().map_or(page.row.name.as_str(), |g| &g.leader);
            let kind = super::words::kind_short(lang, &page.row.kind);
            let address = page.details.address.as_ref().map(|ip| format!(", {ip}")).unwrap_or_default();
            out.push(format!("{name} — {kind}{address} ({})", page.row.id));
        } else if parts.speakers {
            for room in visible {
                let kind = super::words::kind_short(lang, &room.kind);
                let name = self.group_rooms(room.id.as_str()).map_or(room.name, |g| g.leader);
                out.push(format!("{name} — {kind}, {} ({})", room.address, room.id.as_str()));
            }
        }
        if parts.log && parts.speakers {
            out.push(report_log(lang, crate::log_dir().and_then(|d| newest_log(&d)).as_deref(), parts.versions));
        }
        out.join("\n\n")
    }

    fn save_report(&self, text: &str) -> crossbeam_channel::Receiver<ReportSave> {
        let local = now_unix() as i64 + self.desktop.utc_offset_secs();
        let (year, month, day) = civil_from_days(local.div_euclid(86400));
        let minute = local.rem_euclid(86400) / 60;
        let date = format!("{year:04}-{month:02}-{day:02}");
        let time = format!("{:02}.{:02}", minute / 60, minute % 60);
        let suggested = w!(self.lang(), SetReportFileName, date = &date, time = &time);
        let title = w!(self.lang(), SetSaveReportTitle);
        let desktop = self.desktop.clone();
        let text = text.to_owned();
        // Only the thread that owns the report window can ask for its active HWND.
        #[cfg(windows)]
        let owner = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow() } as isize;
        #[cfg(not(windows))]
        let owner = 0;
        let (send, result) = crossbeam_channel::bounded(1);
        // The native dialog runs its own modal message loop in its STA.
        // A failed spawn drops the sender and is shown as a failed save.
        let _ = std::thread::Builder::new().name("report-save".into()).spawn(move || {
            let saved = match desktop.report_destination(owner, &title, &suggested) {
                Ok(None) => ReportSave::Cancelled,
                // A folder is never replaced by the report, whatever the
                // file system would allow.
                Ok(Some(path)) if !path.is_dir()
                    && crate::settings_file::replace_file(&crate::settings_file::Disk, &path, text.as_bytes()).is_ok() =>
                    ReportSave::Saved(path.display().to_string()),
                _ => ReportSave::Failed,
            };
            let _ = send.send(saved);
        });
        result
    }

    fn open_report_issue(&self) -> Result<(), String> {
        let url = format!("{REPOSITORY}/issues/new");
        self.desktop.open_url(&url).map_err(|_| url)
    }

    fn act(&self, act: Act) {
        let app = &self.app;
        let described = format!("{act:?}");
        match act {
            Act::LookOn(key) => {
                let choice = key
                    .and_then(|k| app.network_adapters().into_iter().find(|a| a.key == k))
                    .map(|a| crate::discovery_net::SavedAdapter { key: a.key, name: a.name });
                app.set_discovery_adapter(choice);
            }
            Act::LookOnlyOn(key) => self.act(Act::LookOn(Some(key))),
            Act::SearchAgain => app.trigger_rescan(),
            Act::ShowSpeaker(id) => self.set_hidden(&id, false),
            Act::HideSpeaker(id) => self.set_hidden(&id, true),
            Act::SendspinSpeakers(on) => app.set_sendspin_enabled(on),
            Act::Tone(id, t) => {
                let mut eq = self.tone_of(&id);
                match t {
                    ToneAct::Band(i, db) => eq.bands_db[i.min(crate::equalizer::EQ_BANDS - 1)] = db,
                    ToneAct::Preamp(db) => eq.preamp_db = db,
                    ToneAct::Bass(b) => {
                        eq.bands_db[0] = b;
                        eq.bands_db[1] = b;
                        eq.bands_db[2] = (b / 2.0 * 2.0).round() / 2.0;
                    }
                    ToneAct::Treble(tr) => {
                        let n = crate::equalizer::EQ_BANDS;
                        eq.bands_db[n - 3] = tr;
                        eq.bands_db[n - 2] = tr;
                        eq.bands_db[n - 1] = tr;
                    }
                    ToneAct::Preset(i) => {
                        if let Some(p) = EQ_PRESETS.get(i) {
                            eq.bands_db = p.bands_db;
                        }
                    }
                    ToneAct::Flat => eq = crate::equalizer::EqSettings::default(),
                }
                let eq = crate::equalizer::EqSettings { enabled: true, ..eq }.sanitized();
                self.change_speaker(&id, |s| s.tone = Some(eq.clone()));
                app.tone_follows_speaker();
            }
            Act::SongTitles(id, on) => {
                self.change_speaker(&id, |s| s.song_titles = Some(on));
            }
            Act::PairAgain(id) => {
                app.forget_airplay_pairing(&id);
                app.select_speaker_async(&id);
            }
            Act::ForgetPassword(ref id) | Act::ForgetPairing(ref id) | Act::ClearSpeakerCredentials(ref id) => {
                let password = !matches!(act, Act::ForgetPairing(_));
                let pairing = !matches!(act, Act::ForgetPassword(_));
                let reset = matches!(act, Act::ClearSpeakerCredentials(_));
                // Both ways of connecting to the same speaker share these choices.
                let ids = self.transport_ids(id);
                let mut cfg = app.user_config.lock().unwrap();
                for key in ids {
                    if password {
                        app.forget_typed_password(&key);
                        cfg.remove_airplay_password(&key);
                    }
                    if reset {
                        if let Some(stored) = cfg.speaker_settings.get_mut(&key) { stored.tone = None; }
                    }
                    if !pairing { continue; }
                    cfg.remove_airplay_pairing(&key);
                    if let Some(instance) = key.strip_prefix("sendspin:") {
                        if let Some(client) = cfg.sendspin.pinned_client_id(instance) { cfg.sendspin.player_pairings.remove(&client); }
                    }
                }
                let saved = cfg.try_save();
                if password { app.note_closing(crate::app::Closing::Password(id.clone()), true, saved); }
                drop(cfg);
                if reset { app.tone_follows_speaker(); }
            }
            Act::VolumeLimit(id, limit) => {
                let ids = self.change_speaker(&id, |s| s.volume_limit = (limit < 100).then_some(limit));
                app.apply_bound_volume_limit(&ids);
            }
            Act::ShowAs(id, name) => {
                let name = name.trim();
                self.change_speaker(&id, |s| s.show_as = (!name.is_empty()).then(|| name.to_owned()));
            }
            Act::WhatPlays(mode) => {
                let mut cfg = app.user_config.lock().unwrap();
                cfg.only_some_apps = mode == WhatPlays::OnlySentApps;
                cfg.save();
            }
            Act::RecordShortcuts(recording) => {
                let cfg = app.user_config.lock().unwrap();
                if let Some(keys) = app.delay_shortcuts.lock().unwrap().upgrade() {
                    keys.lock().unwrap().record(recording, &cfg);
                }
            }
            Act::ShortcutKeys(keys) => {
                let mut cfg = app.user_config.lock().unwrap();
                cfg.delay_keys = keys;
                cfg.save();
            }
            Act::SwitchBackAfterQuiet(on) | Act::NotesByClock(on)
            | Act::PlayCalls(on) | Act::Shortcuts(on) => {
                let mut cfg = app.user_config.lock().unwrap();
                match act {
                    Act::SwitchBackAfterQuiet(_) => cfg.switch_back_after_quiet = on,
                    Act::NotesByClock(_) => cfg.notes_by_clock = on,
                    Act::PlayCalls(_) => cfg.play_calls = on,
                    _ => cfg.delay_shortcuts = on,
                }
                cfg.save();
            }
            Act::Allow { address, speaker, until_close } => match address.parse::<crate::stream_gate::Peer>() {
                Ok(ip) => match self.refusal(ip, &speaker) {
                    Some(r) => {
                        app.allow_refused(&r, until_close);
                    }
                    None => log::warn!("settings: {address} wasn't refused beside {speaker:?}: not allowed"),
                },
                Err(_) => log::warn!("settings: can't allow {address}: not an address"),
            },
            Act::StopAllowing { address, speaker } => {
                let ip = address.parse::<crate::stream_gate::Peer>().ok();
                let failures = app.unsaved_revocations();
                for ((key, address), _) in failures {
                    if Some(address) == ip && (key == speaker || crate::engine::place_driver::speaker_for_pick(app, &key).as_str() == speaker) {
                        app.stop_allowing(&key, address);
                    }
                }
                for (key, d) in self.allowed_on_page(&speaker) {
                    if Some(d.address) == ip {
                        app.stop_allowing(&key, d.address);
                    }
                }
            }
            Act::StartAtSignIn(on) => {
                let r = crate::autostart::set_enabled(on);
                self.inner.lock().unwrap().sign_in_problem = r.err();
            }
            Act::OfferToMa(on) => {
                if let Err(e) = app.set_sendspin_source_enabled(on) {
                    log::warn!("settings: Music Assistant input: {e}");
                }
            }
            Act::Unpair(id) => app.unpair_ma_server(&id),
            Act::AllowPairingAgain => app.allow_sendspin_pairing_again(),
            Act::AppearsAs(name) => app.rename_ma_source(name),
            Act::CloseMaCode => {
                self.inner.lock().unwrap().ma_code_closed = app.sendspin_source_code().map(|(c, ..)| c);
            }
            Act::ListeningMode(mode) => app.set_listening_mode(mode),
            Act::AllowAgain(address) => { if let Ok(peer) = address.parse() { app.allow_again(peer); } }
            Act::Phone(on) => {
                let r = app.set_phone_enabled(on);
                self.inner.lock().unwrap().phone_problem = r.err();
            }
            Act::SaveAgain => {
                let _ = app.save_settings_again();
            }
            Act::Api(on) => {
                if let Err(e) = app.set_scripts_access(on, false) { app.record_error(e); }
            }
            Act::NewKey => {
                if let Err(e) = app.set_scripts_access(true, true) { app.record_error(e); }
            }
            Act::OpenApiHelp => self.open_page(&format!("{REPOSITORY}/blob/main/TECHNICAL.md#http-api")),
            Act::ReinstallDriver => self.reinstall_driver(),
            Act::NewLink => {
                if let Err(e) = app.new_web_link() {
                    self.inner.lock().unwrap().phone_problem = Some(e);
                }
            }
            Act::OpenSettingsFolder | Act::ShowSettingsCopy => {
                let copy = matches!(act, Act::ShowSettingsCopy);
                let path = {
                    let cfg = app.user_config.lock().unwrap();
                    let n = cfg.load_notice();
                    if copy { n.reset_kept_as.clone().or_else(|| n.unusable_kept_as.clone()) }
                    else { cfg.file().and_then(|p| p.parent().map(std::path::Path::to_owned)) }
                };
                if let Some(p) = path {
                    let result = if copy { self.desktop.show_file(&p) } else { self.desktop.open_folder(&p) };
                    match result {
                        Ok(()) if copy => app.dismiss_settings_notice(),
                        Err(e) => app.record_error(e.to_string()),
                        _ => {}
                    }
                }
            }
            Act::OpenLogFolder => {
                if let Some(d) = crate::log_dir() {
                    if let Err(e) = self.desktop.open_folder(&d) { app.record_error(e.to_string()); }
                }
            }
            Act::Reconnect | Act::TryAirPlay => {
                if app.is_speaker_bound() {
                    app.reconnect_speaker();
                } else if let Some(id) = app.saved_speaker_id() {
                    app.select_speaker_async(&id);
                }
            }
            Act::TrySteady => {
                if let Some(s) = app.delay_status() {
                    let _ = app.set_delay_choice(&s.id, crate::delay::DelayChoice::Steady);
                }
            }
            Act::SetVolume(v) => app.set_speaker_volume(v as u32),
            Act::Unmute => app.set_speaker_muted(false),
            // The speaker's answer can take seconds: not on the window's thread.
            Act::UnmuteTested(speaker) => {
                let app = app.clone();
                let started = std::thread::Builder::new().name("stream-to-speaker-unmute".into())
                    .spawn(move || app.unmute_chimed(&speaker));
                if let Err(e) = started {
                    log::warn!("settings: couldn't start unmuting the test speaker: {e}");
                }
            }
            Act::DailyUpdateCheck(on) => app.set_check_for_updates(on),
            Act::CheckNow => app.check_for_updates_now(),
            // An app that doesn't update in place opens the page that has
            // the update, as its button says.
            Act::UpdateNow(version) if app.installs_here() => {
                app.update_now(version);
            }
            Act::WhatsNew | Act::UpdateNow(_) => {
                let url = app.settings_update_release().map(|r| r.url).unwrap_or_else(|| crate::update_check::RELEASES_PAGE.to_string());
                self.open_page(&url);
            }
            Act::Install => app.install_update(),
            Act::CancelInstall => app.cancel_update(),
            Act::SkipVersion(version) => app.skip_update(&version),
            Act::ReleaseNotes => {
                // A release's page; a build that isn't a release has none.
                let url = crate::release_version()
                    .map(|v| format!("{REPOSITORY}/releases/tag/v{v}"))
                    .unwrap_or_else(|| crate::update_check::RELEASES_PAGE.to_string());
                self.open_page(&url);
            }
            Act::Donate => self.open_page(DONATE),
            Act::LicenceAndSource => self.open_page(REPOSITORY),
            Act::Advanced(values) => self.set_advanced(values),
            Act::ResetCarriedOver => {
                let mut uc = app.user_config.lock().unwrap();
                uc.airplay_latency_ms = crate::user_config::AIRPLAY_LATENCY_MS_DEFAULT;
                uc.airplay_homepod_latency_ms = crate::user_config::HOMEPOD_LATENCY_MS_DEFAULT;
                uc.airplay_homepod_buffered = false;
                uc.save();
            }
            Act::SubmitCode { id, code } => {
                if !app.submit_pin(&id, Some(code)) {
                    app.record_error(w!(self.lang(), SetPairingEnded));
                }
            }
            Act::NewCode(id) => {
                if !app.ask_for_new_code(&id) {
                    app.record_error(w!(self.lang(), SetPairingEnded));
                }
            }
            Act::CancelPairing(id) => {
                let _ = app.submit_pin(&id, None);
            }
            Act::SubmitPassword { id, password, after } => {
                let name = self.rows().into_iter().find(|(r, _)| r.id == id).map(|(r, _)| r.name).unwrap_or_else(|| id.clone());
                let dialog = app.password_dialog(&id, &name);
                let r = match after {
                    AfterPassword::Connect => app.submit_password_dialog(&dialog, &password),
                    AfterPassword::Save => app.enter_airplay_password(&dialog, &password),
                    AfterPassword::Chime(speaker) => app.enter_airplay_password(&dialog, &password).map(|()| {
                        app.send_command(crate::model::Surface::Panel, crate::model::Command::FirstRunAction(
                            crate::model::command::FirstRunAction::Chime(speaker)));
                    }),
                };
                if let Err(e) = r {
                    app.record_error(e);
                }
            }
            Act::SubmitSendspin { id, code } => app.submit_sendspin_pairing(&id, Some(code)),
            Act::CancelSendspin(id) => app.submit_sendspin_pairing(&id, None),
            Act::Find { address, name } => self.find(address, name),
            Act::AddFound { way, name } => {
                let (address, receiver) = {
                    let inner = self.inner.lock().unwrap();
                    let Probe::Found { address, .. } = &inner.probe else { return };
                    (address.clone(), inner.probed_airplay.clone())
                };
                let (kind, host, port) = manual_entry(way, &address);
                self.add(kind, &name, &host, port, receiver.filter(|_| way == Way::AirPlay));
            }
            Act::AddByHand { airplay, host, port, description, name } => {
                if airplay {
                    self.add(ManualKind::AirPlay, &name, &host, &port, None);
                } else {
                    self.add(ManualKind::Upnp, &name, &description, "", None);
                }
            }
            Act::ResetProbe => {
                let mut inner = self.inner.lock().unwrap();
                inner.probe_seq += 1;
                inner.probe = Probe::Idle;
            }
            // Controls the real app's views leave out.
            Act::Language(_)
            | Act::CancelPassword(_) => log::debug!("settings: {described} isn't offered by this version"),
        }
    }
}

/// What About says about updates: a download or a Setup under way stands
/// before what the last check found; a download Windows doesn't accept as
/// this project's is a state of its own; any other reason a try stopped is
/// said with the state it left.
pub(crate) fn update_view(
    checked: UpdateState,
    progress: crate::update_install::Progress,
    stop: Option<crate::update_install::Stop>,
) -> (UpdateState, Option<UpdateStopped>) {
    use crate::update_install::{Progress, Stop};
    let stop = if matches!(checked, UpdateState::Checking) && progress == Progress::Idle { None } else { stop };
    let state = match progress {
        Progress::Downloading { version, received, size } => UpdateState::Downloading { version, received, size },
        Progress::Checking { version } => UpdateState::CheckingSignature { version },
        Progress::Starting { version } => UpdateState::Starting { version },
        Progress::Ready { version } => UpdateState::ReadyToInstall { version },
        Progress::SetupOpen { version } => UpdateState::SetupOpen { version },
        Progress::Idle => match &stop {
            Some(Stop::NotSigned(version)) => UpdateState::NotSigned { version: version.clone() },
            _ => checked,
        },
    };
    let stopped = stop.and_then(|s| {
        Some(match s {
            Stop::CantReach(why) => UpdateStopped::CantReach { why },
            Stop::RateLimited => UpdateStopped::RateLimited,
            Stop::CantRead => UpdateStopped::CantRead,
            Stop::CantDownload(version) => UpdateStopped::CantDownload { version },
            Stop::OtherPublisher(version) => UpdateStopped::OtherPublisher { version },
            Stop::NoThread => UpdateStopped::NoThread,
            Stop::SetupStoppedEarly(code) => UpdateStopped::SetupStoppedEarly { code },
            Stop::OtherHost(address) => UpdateStopped::OtherHost { address },
            Stop::BrokeOff => UpdateStopped::BrokeOff,
            Stop::DiskFull { drive, needed } => UpdateStopped::DiskFull { drive, mb: needed.div_ceil(1_000_000) },
            Stop::CantSave(why) => UpdateStopped::CantSave { why },
            Stop::Withdrawn(version) => UpdateStopped::Withdrawn { version },
            Stop::NoSetup(version) => UpdateStopped::NoSetup { version },
            Stop::Replaced(version) => UpdateStopped::Replaced { version },
            Stop::Damaged => UpdateStopped::Damaged,
            Stop::CouldntCheck(why) => UpdateStopped::CouldntCheck { why },
            Stop::WrongVersion(version) => UpdateStopped::WrongVersion { version },
            Stop::SetupDidntStart(why) => UpdateStopped::SetupDidntStart { why },
            Stop::SetupCancelled => UpdateStopped::SetupCancelled,
            Stop::SetupFailed(code) => UpdateStopped::SetupFailed { code },
            Stop::NotSigned(_) | Stop::Cancelled => return None,
        })
    });
    (state, stopped)
}

/// The check's last step. Mute comes first: a muted speaker is silent at
/// any level, and the level is looked at again once it is unmuted.
pub(crate) fn volume_found(level: u8, muted: bool) -> Result<Volume, Volume> {
    if muted {
        Err(Volume::Muted)
    } else if level == 0 {
        Err(Volume::Zero)
    } else {
        Ok(Volume::Level(level.min(100)))
    }
}

impl AppSettings {
    fn open_page(&self, url: &str) {
        if let Err(e) = self.desktop.open_url(url) { log::warn!("settings: couldn't open the browser: {e}"); }
    }

    fn set_hidden(&self, id: &str, hidden: bool) {
        self.change_speaker(id, |s| s.hidden = hidden);
    }

    fn set_advanced(&self, values: AdvancedSettings) {
        let app = &self.app;
        if let Some(f) = values.catch_up_frames { app.set_latency_adjust_step_frames(f); }
        if let Some(p) = values.drift_ppm { app.set_rate_fudge_ppm(p); }
        if let Some(ms) = values.silence_pace_ms { app.set_silence_pace_ms(ms.into()); }

        let mut uc = app.user_config.lock().unwrap();
        if let Some(on) = values.at_once {
            app.delay.catch_up().set_at_once(on);
            uc.delay_at_once = on;
        }
        if let Some(on) = values.realtime { uc.prefer_realtime_airplay = on; }
        if let Some(on) = values.mfi { uc.airplay_mfi_encryption = on; }
        if let Some(on) = values.uncompressed_alac { uc.airplay_uncompressed_alac = on; }
        if [values.at_once, values.realtime, values.mfi, values.uncompressed_alac].iter().any(Option::is_some) {
            uc.save();
        }
    }

    /// Installs the sound driver again on a thread of its own: Windows asks
    /// for approval first, and the page follows what happens. While the
    /// device restarts, the engine sees the app's output go and come back
    /// and keeps the speaker as the place, connecting to it again once sound
    /// reaches the output; the script gives that output back the default
    /// roles Windows moved elsewhere meanwhile (Invoke-DriverInstall).
    fn reinstall_driver(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            if matches!(inner.driver_again, Some(DriverAgain::Asking | DriverAgain::Running)) {
                return;
            }
            inner.driver_page_hidden = false;
            inner.driver_again = Some(DriverAgain::Asking);
        }
        let inner = self.inner.clone();
        let desktop = self.desktop.clone();
        let started = std::thread::Builder::new().name("stream-to-speaker-reinstall".into()).spawn(move || {
            let end = desktop.reinstall_driver(&mut || inner.lock().unwrap().driver_again = Some(DriverAgain::Running));
            let mut inner = inner.lock().unwrap();
            inner.driver_again = (!inner.driver_page_hidden).then_some(DriverAgain::Ended(end));
        });
        if let Err(e) = started {
            log::warn!("settings: couldn't start installing the driver again: {e}");
            let failed = crate::platform::Reinstall::Failed(crate::platform::ReinstallFailure::Other(None));
            let mut inner = self.inner.lock().unwrap();
            inner.driver_again = (!inner.driver_page_hidden).then_some(DriverAgain::Ended(failed));
        }
    }
}

/// What Windows says of the network an adapter is on. Windows writes the
/// adapter's id with or without braces, in either case.
fn network_on<'a>(networks: &'a [NetworkSeen], adapter: &NetAdapter) -> Option<&'a NetworkSeen> {
    let plain = |id: &str| id.trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase();
    let key = plain(&adapter.key);
    networks.iter().find(|n| n.adapter.as_deref().is_some_and(|id| plain(id) == key))
}

/// The name of the network an adapter is on, for the lines that say where
/// the app looks. A VPN goes by its adapter's name alone, and so does a
/// network Windows named after its adapter.
fn network_name(networks: &[NetworkSeen], adapter: &NetAdapter) -> Option<String> {
    let network = network_on(networks, adapter).filter(|n| n.kind != ConnKind::Other)?;
    network.name.clone().filter(|name| !name.eq_ignore_ascii_case(&adapter.name))
}

/// What Windows treats an adapter's network as, where it says, with the
/// name the pages give that network. A VPN's isn't a finding about the
/// network the speakers are on.
fn profile_of(networks: &[NetworkSeen], adapter: &NetAdapter) -> Option<(String, bool)> {
    let network = network_on(networks, adapter).filter(|n| n.kind != ConnKind::Other)?;
    Some((network.name.clone().unwrap_or_else(|| adapter.name.clone()), network.private?))
}

/// Whether Windows Firewall keeps a device at `speaker` out on a public
/// network: Setup's rule for public networks lets in the addresses of this
/// PC's own subnets (`lan`), and nothing beyond them.
pub(super) fn beyond_own_subnets(lan: &crate::discovery_net::LanTargets, speaker: IpAddr) -> bool {
    matches!(lan.refusal(speaker), Some(crate::discovery_net::Refusal::Elsewhere(_)))
}

/// The network checks on *Speaker missing?*: each
/// network, a VPN beside them, and what Windows treats each network as.
pub(super) fn find_lines(scope: &Resolved, adapters: &[NetAdapter], networks: &[NetworkSeen], found: usize) -> Vec<FindLine> {
    let mut lines = Vec::new();
    let place = |a: &NetAdapter, ip: Ipv4Addr| NetworkPlace { adapter: a.name.clone(), network: network_name(networks, a), address: subnet(&ip.to_string()) };
    let profile = |a: &NetAdapter| profile_of(networks, a).map(|(network, private)| FindLine::Profile { network, private });
    match scope {
        Resolved::Paused { name } => lines.push(FindLine::AdapterOff { adapter: name.clone() }),
        Resolved::Active { name, ip } => {
            let adapter = adapters.iter().find(|a| a.ipv4.contains(ip));
            let network = adapter.and_then(|a| network_name(networks, a));
            lines.push(FindLine::LookingOn { place: NetworkPlace { adapter: name.clone(), network, address: subnet(&ip.to_string()) }, found });
            lines.extend(adapter.and_then(profile));
        }
        Resolved::All => {
            let usable: Vec<_> = adapters.iter().filter_map(|a| a.usable_ipv4().map(|ip| (a, ip))).collect();
            // A VPN's adapter: its type or Windows' description of it says
            // so (a tunnel carries whatever name it was given), or its name
            // says "VPN". No VPN program is known by name.
            let vpn = |a: &NetAdapter| {
                network_on(networks, a).is_some_and(|network| network.vpn) || a.name.to_lowercase().contains("vpn")
            };
            let home: Vec<_> = usable.iter().filter(|(a, _)| !vpn(a)).collect();
            for (i, (a, ip)) in home.iter().enumerate() {
                lines.push(FindLine::LookingOn { place: place(a, *ip), found: if i == 0 { found } else { 0 } });
            }
            if let (Some((v, vip)), Some((h, _))) = (usable.iter().find(|(a, _)| vpn(a)), home.first()) {
                lines.push(FindLine::Vpn {
                    vpn: NetworkPlace { adapter: v.name.clone(), network: None, address: subnet(&vip.to_string()) },
                    only: Adapter { key: h.key.clone(), name: h.name.clone() },
                });
            }
            lines.extend(home.iter().filter_map(|(a, _)| profile(a)));
        }
    }
    lines
}

/// `192.168.1.23` → `192.168.1.x`: the network, not this PC.
fn subnet(ip: &str) -> String {
    match ip.rsplit_once('.') {
        Some((net, _)) => format!("{net}.x"),
        None => ip.to_string(),
    }
}

/// What the phone section says of a link made new because this app
/// listens on another port now (see `App::stream_server_started`).
fn link_moved_line(lang: Lang, m: &crate::app::LinkMove) -> String {
    use crate::http_server::PortRefused;
    if !m.saved { return w!(lang, SetLinkMoveUnsaved); }
    match &m.refused {
        Some(PortRefused::InUse(Some(holder))) => {
            w!(lang, SetLinkMovedInUse, old = m.old, new = m.new, holder = holder)
        }
        Some(PortRefused::InUse(None)) => w!(lang, SetLinkMovedInUseUnknown, old = m.old, new = m.new),
        Some(PortRefused::Kept) => w!(lang, SetLinkMovedKept, old = m.old, new = m.new),
        None => w!(lang, SetLinkMoved, old = m.old, new = m.new),
    }
}

/// The excerpt included in both the on-screen preview and the saved report.
pub(super) fn report_log(lang: Lang, path: Option<&std::path::Path>, versions: bool) -> String {
    let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) else {
        return w!(lang, SetReportLogUnread);
    };
    let first = text.lines().count().saturating_sub(400);
    let mut private_record = false;
    text.lines().enumerate().filter_map(|(index, line)| {
        // The logger prefixes each record, including records whose artist,
        // title or server name contains newlines. Its continuation lines
        // belong to the same record, even across the 400-line boundary.
        let message = line.strip_prefix('[').and_then(|s| s.split_once("] ")).map(|(_, msg)| msg);
        if let Some(message) = message {
            private_record = private_log_message(message);
        }
        let message = message.unwrap_or(line);
        (index >= first && !private_record && !private_log_message(message)
            && (versions || !message.starts_with("Stream To Speaker v"))).then_some(line)
    }).collect::<Vec<_>>().join("\n")
}

fn private_log_message(message: &str) -> bool {
    message.starts_with("Sendspin source: pairing code for ") || message.starts_with("now-playing → speaker:")
}

/// The newest file in the log folder.
fn newest_log(dir: &std::path::Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}
