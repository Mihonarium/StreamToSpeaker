//! What the Settings window reads and does, as plain values.
//!
//! [`SettingsPort`] is the window's only way to the rest of the app: each
//! page reads one view (a plain value, no words) and every control sends
//! one [`Act`]. The window composes every sentence itself from the string
//! table. A value the app can't supply yet is `None`, and the page then
//! leaves that control out, so a control that is shown always works.
//!
//! [`super::scripted::ScriptedSettings`] answers in memory, for pictures
//! and tests; [`super::real`] answers from the running app.

pub use crate::equalizer::{EqSettings, EQ_BANDS};
pub use crate::model::facts::SpeakerKind;
pub use crate::user_config::ListeningScope;
use crate::model::text::{Lang, LocalTime};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ChimeCheck {
    #[default]
    Unknown,
    Waiting,
    Requested,
    Reached,
    NotFetched(Option<(String, bool)>),
    NotReached(Option<(String, bool)>),
}

/// Everything the Settings window and its dialogs read and do.
pub trait SettingsPort: Send + Sync {
    /// The language the window speaks.
    fn lang(&self) -> Lang {
        Lang::English
    }
    fn speakers(&self) -> SpeakersView;
    /// One speaker's page; `None` once it is gone (forgotten or removed).
    fn speaker(&self, id: &str) -> Option<SpeakerView>;
    fn general(&self) -> GeneralView;
    /// Try the recorded keys while the normal shortcuts are released.
    fn accepts_shortcuts(&self, keys: &crate::platform::DelayKeys) -> bool;
    /// The Windows key held while recording a shortcut.
    fn windows_key_down(&self) -> bool { false }
    fn music_assistant(&self) -> MaView;
    /// What a Music Assistant on another network needs to reach this PC;
    /// `None` while this PC isn't offered to Music Assistant. Asked only
    /// while someone reads it: it lists this PC's network adapters.
    fn music_assistant_elsewhere(&self) -> Option<Elsewhere> {
        None
    }
    fn privacy(&self) -> PrivacyView;
    fn about(&self) -> AboutView;
    fn advanced(&self) -> AdvancedSettings;
    fn carried_over(&self) -> Option<CarriedOver>;
    fn live_counters(&self) -> Option<Vec<(String, String)>>;
    fn start_delay_check(&self, connection: u64, way: crate::model::situation::WayChoice, shown_ms: u32) -> Option<crate::delay::check::Check>;
    fn finish_delay_check(&self, run: &crate::delay::check::Check, heard: crate::airplay::record::Heard) -> bool;
    fn chime_check(&self, speaker: &crate::model::SpeakerId) -> ChimeCheck;
    /// Whether `speaker` said it was muted when the welcome's test chime
    /// played on it. `None` where it wasn't asked or didn't say.
    fn chime_muted(&self, speaker: &crate::model::SpeakerId) -> Option<bool>;
    fn playback_check(&self, scene: &crate::model::scene::Scene) -> PlaybackCheck;
    /// Installing the sound driver again, offered at the end of *Can't hear
    /// it?*; [`DriverAgain::Off`] where this copy can't.
    fn driver_again(&self) -> DriverAgain {
        DriverAgain::Off
    }
    /// A completed run belongs to this visit to the page.
    fn driver_page_hidden(&self) {}
    fn discovery_check(&self) -> DiscoveryCheck;
    /// A dialog the app needs now (a speaker asks for its code or password
    /// while connecting; Music Assistant is pairing).
    fn wanted_dialog(&self) -> Option<Wanted>;
    /// Whether a password typed for this speaker now is used for one
    /// connection and not saved (a device that answers with another
    /// speaker's identity).
    fn password_once(&self, _id: &str) -> bool {
        false
    }
    /// What the add-by-address dialog's last *Find* found so far.
    fn probe(&self) -> Probe;
    /// A speaker's tone, for the tone dialog.
    fn tone(&self, id: &str) -> Option<ToneView>;
    /// The report's text with these parts, exactly as it would be copied.
    fn report(&self, parts: ReportParts) -> String { self.report_for(parts, None) }
    fn report_for(&self, parts: ReportParts, speaker: Option<&str>) -> String;
    fn save_report(&self, text: &str) -> crossbeam_channel::Receiver<ReportSave>;
    fn open_report_issue(&self) -> Result<(), String>;
    /// Do something. Returns at once; what changed shows in the next read.
    fn act(&self, act: Act);
}

// -------------------------------------------------------------------------
// Speakers
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SpeakersView {
    /// `None` when the app doesn't look for speakers (`--no-discovery`).
    pub networks: Option<Networks>,
    pub speakers: Vec<SpeakerRow>,
    pub hidden: Vec<SpeakerRow>,
    /// The *Sendspin speakers* switch; `None` where Sendspin is off for
    /// this run.
    pub sendspin: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Networks {
    /// The adapters to choose from (*All networks* comes first by itself).
    pub adapters: Vec<Adapter>,
    /// The chosen adapter's key; `None` = all networks.
    pub chosen: Option<String>,
    pub looking: Looking,
    /// Looking is pinned to one address by a command-line option; the
    /// choice is then not offered.
    pub pinned: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub key: String,
    /// *Wi-Fi*, *Ethernet 2*.
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Looking {
    /// Looking on these networks.
    On(Vec<NetworkPlace>),
    /// The chosen adapter is off or unplugged.
    AdapterOff { adapter: String },
    /// No network to look on.
    Nowhere,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkPlace {
    /// The adapter: *Wi-Fi*.
    pub adapter: String,
    /// The network's own name, when known: *HomeNet*.
    pub network: Option<String>,
    /// This PC's address there.
    pub address: String,
}

/// One speaker in Settings → Speakers.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerRow {
    pub id: String,
    pub name: String,
    pub kind: SpeakerKind,
    pub presence: Presence,
    pub added_by_address: bool,
}

/// Where a speaker is, as its page header says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Presence {
    /// The current place, sound flowing.
    PlayingNow,
    /// The current place, nothing playing.
    Ready,
    /// Being connected to.
    Connecting,
    /// Found, not the current place.
    Available,
    /// The speaker was found but advertises no supported connection.
    CantPlay,
    /// Not found right now; when it was last seen, if known.
    NotFound { last_seen: Option<Seen> },
}

/// A moment, as rows say it: *today 21:10*, *yesterday 22:10*, *3 October*.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    Today(LocalTime),
    Yesterday(LocalTime),
    On(Date),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Date {
    pub day: u8,
    /// 1–12.
    pub month: u8,
}

// -------------------------------------------------------------------------
// A speaker's page
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerView {
    pub saved_password: bool,
    pub password_removal_unsaved: bool,
    pub saved_pairing: bool,
    pub row: SpeakerRow,
    /// The volume limit (0–100; 100 = none); `None` where the app can't
    /// limit this speaker.
    pub volume_limit: Option<u8>,
    /// Bass and treble in dB; `None` where tone isn't kept per speaker.
    pub tone: Option<(f32, f32)>,
    /// *Show song titles on Kitchen*; `None` where it can't show them.
    pub song_titles: Option<bool>,
    /// *Show as*: the name in this app; `None` where it can't be renamed.
    pub show_as: Option<String>,
    /// *Hide from the list*; false where the app keeps nothing for this
    /// speaker and so couldn't keep it hidden.
    pub can_hide: bool,
    /// Devices allowed for this speaker: each gets this PC's sound
    /// whenever the speaker plays. In the order they were allowed.
    pub allowed: Vec<Allowed>,
    pub details: Details,
    /// A Sonos group's rooms; `None` for any other speaker.
    pub group: Option<GroupRooms>,
}

/// The rooms of a Sonos group, for its page.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupRooms {
    pub group_volume: bool,
    /// The room that leads it: the page's settings are this room's.
    pub leader: String,
    /// The rooms that play along with it.
    pub others: Vec<String>,
}

/// A device allowed for a speaker.
#[derive(Clone, Debug, PartialEq)]
pub struct Allowed {
    /// Its name, when the search knew one.
    pub name: Option<String>,
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Details {
    /// *Sonos One*.
    pub model: Option<String>,
    pub address: Option<String>,
    /// *UPnP, Sonos*, *AirPlay (RAOP)*, *AirPlay 2, buffered*.
    pub connection: Option<String>,
}

// -------------------------------------------------------------------------
// General
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct GeneralView {
    pub what_plays: Option<WhatPlays>,
    /// Whether the default communication device follows the speaker.
    pub play_calls: Option<bool>,
    /// *Start when I sign in to Windows*, or why it can't be read
    /// or set.
    pub start_at_sign_in: Option<Result<bool, String>>,
    pub switch_back_after_quiet: bool,
    pub notes_by_clock: bool,
    pub shortcuts: Option<Shortcuts>,
    /// The language chosen; `None` follows Windows. `None` as a whole
    /// where there is only one language.
    pub language: Option<Option<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhatPlays {
    Everything,
    OnlySentApps,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shortcuts {
    pub on: bool,
    /// The keys, as Windows names them: `["Ctrl", "Win", ","]`.
    pub remove: Vec<String>,
    pub add: Vec<String>,
    /// The modifier for 100 ms: `Shift`.
    pub larger: String,
    /// Registration results for remove, add and the larger steps.
    pub status: [crate::platform::KeyStatus; 3],
}

// -------------------------------------------------------------------------
// Music Assistant
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct MaView {
    /// *Let Music Assistant play this PC’s sound*; `None` where Sendspin is off
    /// for this run.
    pub offer: Option<bool>,
    /// Why the offer couldn't start.
    pub failed: Option<String>,
    /// The name this PC appears as in Music Assistant.
    pub appears_as: String,
    /// Name already given to the connected server, if a rename is pending.
    pub previous_name: Option<String>,
    /// Step 1: the server that found this PC.
    pub found_by: Option<String>,
    pub paired_connection: bool,
    /// Connected server identity and address, to distinguish servers with the same name.
    pub connected_at: Option<(String, std::net::IpAddr)>,
    pub picked: bool,
    /// Step 2: the code to type there, and the seconds it has left.
    pub code: Option<(String, Option<u32>)>,
    /// Step 2 done: paired with these servers.
    pub paired_with: Vec<(String, String)>,
    /// Step 3 done: it has played this PC's sound (on that day, if known).
    pub played: Option<Option<Date>>,
    /// Too many wrong codes: pairing with a code is paused.
    pub paused: bool,
    /// The token for another Sendspin server.
    pub token: Option<String>,
    /// Music Assistant isn't connected, and Windows treats this network,
    /// which the app looks on, as public. Windows Firewall, which the app
    /// doesn't read, lets in only this PC's own part of it there: from
    /// another part, Music Assistant can't reach this PC.
    pub public_network: Option<String>,
}

/// What a Music Assistant on another network needs to reach this PC: an
/// address to be given, and the port it then connects to.
#[derive(Clone, Debug, PartialEq)]
pub struct Elsewhere {
    /// This PC's addresses, the likeliest first.
    pub addresses: Vec<String>,
    /// The port the input listens on.
    pub port: u16,
    /// The port Music Assistant connects to at an address it is given.
    pub wanted: u16,
    /// Why the input doesn't listen on `wanted`, when it doesn't.
    pub refused: Option<crate::sendspin::source::PortRefusal>,
}

// -------------------------------------------------------------------------
// Privacy & remote
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct PrivacyView {
    pub speaker_addresses: Vec<std::net::IpAddr>,
    pub blocked: Vec<Allowed>,
    pub notices: Vec<crate::model::facts::ListeningNotice>,
    pub permissions: Vec<ListeningPermission>,
    pub mode: crate::user_config::ListeningMode,
    /// It was turned on (any device's access closed), and that couldn't be
    /// saved: after a restart any device could get the sound again.
    pub only_playing_unsaved: bool,
    /// Devices in the order they first asked.
    pub refused: Option<Vec<Refused>>,
    pub phone: Option<Phone>,
    pub api: Option<Api>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListeningPermission {
    pub speaker: String,
    pub speaker_name: String,
    pub device: Allowed,
    pub scope: ListeningScope,
    pub unsaved: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Refused {
    pub part_of: bool,
    /// Allowing it lasts for this run because its identity cannot be verified.
    pub temporary: bool,
    /// The device's name, when it said one.
    pub name: Option<String>,
    pub address: String,
    /// When it asked.
    pub at: Seen,
    /// The id and name of the speaker it asked beside, if one was playing.
    pub group_of: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Phone {
    pub on: bool,
    /// The link, while on.
    pub link: Option<String>,
    /// Why it couldn't start.
    pub problem: Option<String>,
    /// The link is new because this app listens on another port now: why.
    pub moved: Option<String>,
    /// That new link couldn't be saved: the old one could work again
    /// after a restart.
    pub moved_unsaved: bool,
    /// It was turned off, and that couldn't be saved: the link would work
    /// again after a restart.
    pub off_unsaved: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Api {
    pub off_unsaved: bool,
    /// Where scripts reach the app: this PC's address and the port the app
    /// listens on now.
    pub address: String,
    pub on: bool,
    pub key: Option<String>,
    /// Scripts can use the app now: on, with a key it can read. Off while
    /// on when the key saved for scripts can't be read (sealed under
    /// another Windows account, say).
    pub usable: bool,
    /// The key is new because this app listens on another port now: why.
    pub moved: Option<String>,
    /// That new key couldn't be saved: the old one could work again after
    /// a restart.
    pub moved_unsaved: bool,
}

// -------------------------------------------------------------------------
// About
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct AboutView {
    pub version: String,
    pub updates: Updates,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Updates {
    pub speaker: Option<String>,
    /// *Check for updates once a day*; `None` on a development build.
    pub daily: Option<bool>,
    pub state: UpdateState,
    /// *Update now* downloads and checks the installer here; otherwise the
    /// release page opens.
    pub installs_here: bool,
    /// Why the last *Update now* or *Install* didn't get further, said
    /// with the state it left (until the next try or check).
    pub stopped: Option<UpdateStopped>,
}

/// Why *Update now* or *Install* didn't get further.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStopped {
    CantReach { why: String },
    RateLimited,
    CantRead,
    CantDownload { version: String },
    OtherPublisher { version: String },
    NoThread,
    /// GitHub sent the download from a host this app doesn't download from.
    OtherHost { address: String },
    /// The download broke off before it was complete; nothing of it is kept.
    BrokeOff,
    /// Too little free space on the drive the download goes to.
    DiskFull { drive: String, mb: u64 },
    /// The download couldn't be saved.
    CantSave { why: String },
    /// That version is no longer the newest release.
    Withdrawn { version: String },
    /// The release lists no Setup the app can download.
    NoSetup { version: String },
    /// The release lists another Setup now than the one the app had
    /// downloaded; that one wasn't run and was deleted.
    Replaced { version: String },
    /// What arrived isn't the file the release lists; it was deleted.
    Damaged,
    /// Windows couldn't finish checking the signature; the file wasn't run.
    CouldntCheck { why: String },
    /// The signed file isn't Setup for that version.
    WrongVersion { version: String },
    /// Setup couldn't be started.
    SetupDidntStart { why: String },
    /// Setup ended before changing anything: Windows' approval wasn't
    /// given, or Setup was cancelled.
    SetupCancelled,
    /// Setup ended with this exit code, and the app wasn't updated.
    SetupStoppedEarly { code: u32 },
    SetupFailed { code: Option<u32> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateState {
    DevBuild,
    NeverChecked,
    Skipped { version: String },
    Checking,
    UpToDate {
        at: Seen,
    },
    Available {
        version: String,
        at: Option<Seen>,
    },
    Failed {
        why: String,
    },
    Downloading { version: Option<String>, received: u64, size: Option<u64> },
    CheckingSignature { version: String },
    ReadyToInstall { version: String },
    Starting { version: String },
    NotSigned { version: String },
    /// *Install* started Setup and it hasn't ended: Windows asks for
    /// approval, or Setup shows its pages. Setup closes the app to install.
    SetupOpen {
        version: String,
    },
}

// -------------------------------------------------------------------------
// Advanced settings
// -------------------------------------------------------------------------

/// Available values on read. In an edit, only supplied values are applied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdvancedSettings {
    /// Sonos and other UPnP speakers apply a change at once, with a short
    /// skip, instead of gradually.
    pub at_once: Option<bool>,
    /// Frames added or dropped per packet while a change applies (until
    /// the app quits).
    pub catch_up_frames: Option<u32>,
    /// Clock drift, ppm (until the app quits).
    pub drift_ppm: Option<i32>,
    /// Silence pacing, ms per 10 ms of silence (until the app quits).
    pub silence_pace_ms: Option<u32>,
    /// The AirPlay 2 stream: `false` = Automatic, `true` = Realtime.
    pub realtime: Option<bool>,
    pub mfi: Option<bool>,
    pub uncompressed_alac: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CarriedOver {
    /// The app-wide AirPlay buffer, when not 2000 ms.
    pub airplay_ms: Option<u32>,
    /// The app-wide HomePod delay, when not 200 ms.
    pub homepod_ms: Option<u32>,
    /// Single HomePods on the buffered stream.
    pub homepod_buffered: bool,
    /// The speakers whose sound changes when they go back to the defaults.
    pub speakers: Vec<String>,
}

impl AdvancedSettings {
    pub fn changed_count(&self) -> usize {
        [
            self.at_once == Some(true),
            self.realtime == Some(true),
            self.mfi == Some(true),
            self.uncompressed_alac == Some(true),
            self.catch_up_frames.is_some_and(|v| v != CATCH_UP_DEFAULT),
            self.drift_ppm.is_some_and(|v| v != 0),
            self.silence_pace_ms.is_some_and(|v| v != SILENCE_PACE_DEFAULT),
        ].into_iter().filter(|changed| *changed).count()
    }

    /// Defaults for just the settings offered here.
    pub fn defaults(&self) -> Self {
        Self {
            at_once: self.at_once.map(|_| false),
            realtime: self.realtime.map(|_| false),
            mfi: self.mfi.map(|_| false),
            uncompressed_alac: self.uncompressed_alac.map(|_| false),
            catch_up_frames: self.catch_up_frames.map(|_| CATCH_UP_DEFAULT),
            drift_ppm: self.drift_ppm.map(|_| 0),
            silence_pace_ms: self.silence_pace_ms.map(|_| SILENCE_PACE_DEFAULT),
        }
    }
}

pub const CATCH_UP_DEFAULT: u32 = 4;
pub const SILENCE_PACE_DEFAULT: u32 = 10;

// -------------------------------------------------------------------------
// Help: the two checks
// -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackCheck {
    /// The speaker (or Music Assistant) the sound should play on; `None`
    /// while the sound is on this PC.
    pub speaker: Option<String>,
    pub playing: Link<Option<String>>,
    pub windows: Link<WindowsSends>,
    pub connected: Link<()>,
    pub taking: Option<Taking>,
    /// The room whose allowances apply when a device asked beside a Sonos group.
    pub group_leader: Option<String>,
    /// While a speaker that fetches the sound itself (Sonos and other UPnP
    /// speakers) is connected, whether it takes the sound or not: the
    /// devices that asked for the sound today during this connection and
    /// that privacy turned away, newest first. One may play part of the
    /// speaker's sound (its sub, a room grouped with it), or all of it;
    /// the app can't tell, so the check says what happened and the person
    /// decides. Each says whether it was allowed for the speaker since.
    pub turned_away: Vec<TurnedAway>,
    /// While the speaker isn't asking for the sound and no device was
    /// turned away, or while an AirPlay speaker hasn't reached this PC:
    /// the network this PC reaches the speaker over, where Windows treats
    /// it as public.
    pub public_network: Option<String>,
    /// With `public_network`: the speaker is on this PC's own part of that
    /// network, which Setup's firewall rule lets in. What keeps it out is
    /// then more likely the network: many public networks keep their devices
    /// from reaching each other. Otherwise the speaker is on another part,
    /// which Windows Firewall, which the app doesn't read, keeps out there.
    pub public_network_near: bool,
    /// While the app can't tell whether an AirPlay speaker plays: the
    /// speaker hasn't reached this PC since it was connected, which it
    /// has to do to keep time with it. Said of a speaker known to stay
    /// silent until it does, and where `public_network` names what may
    /// be why.
    pub not_reached: bool,
    /// While an AirPlay speaker is connected: what its session shows and
    /// what its record holds for the way it is sent (see [`AirPlayCheck`]).
    pub airplay: Option<AirPlayCheck>,
    pub volume: Link<Volume>,
    /// Routes nobody has tried on real hardware.
    pub untested: bool,
    /// An Apple TV that is connected and may not pass sound to HomePods.
    pub apple_tv: bool,
    /// Single HomePod or AirPlay speaker on Short delay: *Try Steady
    /// instead* helps.
    pub on_short: bool,
    /// Music Assistant is the speaker and its server isn't connected.
    pub server_away: bool,
}

/// One link of the playback check: `None` while not known (an earlier
/// link is broken).
pub type Link<T> = Option<Result<T, T>>;

/// What the playback check knows of the AirPlay speaker it is connected
/// to, beyond reaching this PC. None of it says that the speaker plays:
/// only a person can say that.
#[derive(Clone, Debug, PartialEq)]
pub struct AirPlayCheck {
    /// What the session shows of the speaker's clock and of its way of
    /// sending (see `airplay::evidence`).
    pub evidence: crate::airplay::evidence::SessionEvidence,
    /// The speaker's record for that way: what a person said they hear on
    /// it, what the app saw fail, each with the firmware it was noted on
    /// (see `airplay::record`); `None` when nothing is recorded.
    pub record: Option<crate::airplay::record::WayRecord>,
}

/// Installing the app's sound driver again on purpose, also where Windows
/// says it has this one and it works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverAgain {
    /// Not offered: a file it takes is missing beside this copy (or this
    /// isn't Windows).
    Off,
    /// Offered.
    Ready,
    /// Windows is asking for administrator approval.
    Asking,
    /// Approved, and under way.
    Running,
    /// Finished, as it says.
    Ended(crate::platform::Reinstall),
}

#[derive(Clone, Debug, PartialEq)]
pub enum WindowsSends {
    ToUs,
    /// Named apps heard on other outputs, with the Windows name of each output.
    AppsElsewhere(Vec<(String, String)>),
    /// The app can't read the sound Windows sends it and is trying again.
    InputLost,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Taking {
    Yes,
    /// The renderer itself requested the stream (a group's coordinator).
    Renderer(String),
    /// A separate reader is confirmed. Reception at the speaker is unknown.
    OtherReader(String),
    /// Accepted the connection but doesn't ask for the sound.
    NotAsking {
        two_ways: bool,
    },
    /// AirPlay speakers and HomePods don't report it.
    CantTell,
    /// Paused with the speaker's own buttons or app while sound is sent.
    Paused,
}

/// A device that asked for the sound and that privacy turned away.
/// `device` is the name the search has for it, where it has one.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnedAway {
    pub device: Option<String>,
    pub address: String,
    /// When it asked.
    pub at: Seen,
    /// Allowed for the speaker since: it may fetch the sound now.
    pub allowed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Volume {
    Level(u8),
    Muted,
    Zero,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveryCheck {
    pub lines: Vec<FindLine>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FindLine {
    /// Looking on this network; found this many speakers there.
    LookingOn { place: NetworkPlace, found: usize },
    /// Also connected to a VPN; offer to look only on `only`.
    Vpn { vpn: NetworkPlace, only: Adapter },
    /// Windows treats the network as private (fine) or public, where its
    /// firewall lets in only this PC's own part of it.
    Profile { network: String, private: bool },
    /// AirPlay discovery couldn't start; the app keeps trying.
    AirPlaySearchFailed,
    /// Sendspin discovery couldn't start; the app keeps trying.
    SendspinSearchFailed,
    /// The chosen adapter is off.
    AdapterOff { adapter: String },
    /// Searching failed on a network, with the plain cause.
    Failed { adapter: String, why: String },
}

// -------------------------------------------------------------------------
// Dialogs
// -------------------------------------------------------------------------

/// A dialog the app needs open.
#[derive(Clone, Debug, PartialEq)]
pub enum Wanted {
    /// A TV shows a 4-digit code.
    PairingCode(CodeAsk),
    /// An AirPlay speaker asks for its password.
    Password(PasswordAsk),
    /// A Sendspin speaker shows or says a code.
    SendspinCode(SendspinAsk),
    /// Music Assistant is pairing: show its code.
    MaCode(MaCodeShow),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodeAsk {
    pub id: String,
    pub name: String,
    pub stage: CodeStage,
    pub seconds_left: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeStage {
    /// Asking the TV to show a code.
    Starting,
    /// The TV shows a code: type it.
    Showing,
    /// The code went in; pairing runs.
    Checking,
    /// The last code didn't work; the TV shows a new one.
    Wrong,
    /// The time ran out.
    TimedOut,
    /// Asking the TV to show a code didn’t work.
    NoAnswer,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PasswordAsk {
    pub id: String,
    pub name: String,
    /// The last password didn't work.
    pub wrong: bool,
    /// What is typed is used once and not saved (a device answering with
    /// another speaker's identity).
    pub once: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SendspinAsk {
    pub id: String,
    pub name: String,
    /// Where to find the credential the speaker accepts.
    pub kind: crate::sendspin_app::PairPromptKind,
    pub seconds_left: Option<u32>,
    pub identity_changed: bool,
    /// It was paired but forgot it.
    pub lost: bool,
    pub wrong: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MaCodeShow {
    pub code: String,
    pub server: String,
    pub seconds_left: Option<u32>,
}

/// What *Find* found at an address.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Probe {
    #[default]
    Idle,
    Checking {
        address: String,
    },
    Found {
        address: String,
        ways: Vec<Found>,
    },
    Nothing {
        address: String,
    },
    /// The address or what was typed can't be used (today's validation
    /// words, already a sentence).
    Invalid(String),
    /// Added, with the new speaker's id: the page offers to try it.
    Added(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub kind: SpeakerKind,
    pub delay_ms: u32,
    /// The way of connecting, for the choice (*Sonos*, *AirPlay*).
    pub way: Way,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Upnp,
    AirPlay,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToneView {
    pub name: String,
    pub eq: EqSettings,
    /// The automatic headroom in dB (negative), when it applies.
    pub headroom_db: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportSave {
    Saved(String),
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportParts {
    pub diagnostics: bool,
    pub speakers: bool,
    pub versions: bool,
    pub log: bool,
}

impl Default for ReportParts {
    fn default() -> Self {
        ReportParts { diagnostics: true, speakers: true, versions: true, log: false }
    }
}

// -------------------------------------------------------------------------
// What the window does
// -------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AfterPassword {
    #[default]
    Save,
    Connect,
    Chime(crate::model::SpeakerId),
}

/// Every change and act the window and its dialogs ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    // Speakers
    LookOn(Option<String>),
    SearchAgain,
    ShowSpeaker(String),
    HideSpeaker(String),
    SendspinSpeakers(bool),
    // A speaker's page
    VolumeLimit(String, u8),
    Tone(String, ToneAct),
    SongTitles(String, bool),
    PairAgain(String),
    ClearSpeakerCredentials(String),
    ForgetPassword(String),
    ForgetPairing(String),
    ShowAs(String, String),
    // General
    WhatPlays(WhatPlays),
    PlayCalls(bool),
    StartAtSignIn(bool),
    SwitchBackAfterQuiet(bool),
    NotesByClock(bool),
    Shortcuts(bool),
    RecordShortcuts(bool),
    ShortcutKeys(crate::platform::DelayKeys),
    Language(Option<String>),
    // Music Assistant
    OfferToMa(bool),
    Unpair(String),
    AllowPairingAgain,
    AppearsAs(String),
    CloseMaCode,
    // Privacy & remote
    ListeningMode(crate::user_config::ListeningMode),
    AllowAgain(String),
    /// Let a refused device get the sound whenever `speaker` (the id of
    /// the page that lists it) plays, or until this app closes where its
    /// line said so (`until_close`); from Settings’ list of devices refused
    /// beside no speaker (`speaker` empty), for the rest of this run. When
    /// the line would say otherwise now, it is offered again instead.
    Allow {
        address: String,
        speaker: String,
        until_close: bool,
    },
    /// Refuse a device allowed for `speaker` again.
    StopAllowing {
        address: String,
        speaker: String,
    },
    Phone(bool),
    /// Save the settings again, for a change that couldn't be saved.
    SaveAgain,
    NewLink,
    Api(bool),
    NewKey,
    // Help
    OpenLogFolder,
    OpenSettingsFolder,
    ShowSettingsCopy,
    /// Install the sound driver again, with administrator approval.
    ReinstallDriver,
    Reconnect,
    TryAirPlay,
    TrySteady,
    Unmute,
    /// Unmute the speaker the welcome's test chime played on, which isn't
    /// where the sound plays.
    UnmuteTested(crate::model::SpeakerId),
    SetVolume(u8),
    LookOnlyOn(String),
    OpenApiHelp,
    // About
    DailyUpdateCheck(bool),
    CheckNow,
    UpdateNow(Option<String>),
    Install,
    CancelInstall,
    WhatsNew,
    SkipVersion(String),
    /// The release notes of the version that runs.
    ReleaseNotes,
    Donate,
    LicenceAndSource,
    // Advanced settings
    Advanced(AdvancedSettings),
    ResetCarriedOver,
    // Dialogs
    SubmitCode {
        id: String,
        code: String,
    },
    NewCode(String),
    CancelPairing(String),
    /// What to do with a password entered for this AirPlay identity.
    SubmitPassword {
        id: String,
        password: String,
        after: AfterPassword,
    },
    CancelPassword(String),
    SubmitSendspin {
        id: String,
        code: String,
    },
    CancelSendspin(String),
    Find {
        address: String,
        name: String,
    },
    AddFound {
        way: Way,
        name: String,
    },
    AddByHand {
        airplay: bool,
        host: String,
        port: String,
        description: String,
        name: String,
    },
    ResetProbe,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToneAct {
    Bass(f32),
    Treble(f32),
    Band(usize, f32),
    Preamp(f32),
    Preset(usize),
    Flat,
}
