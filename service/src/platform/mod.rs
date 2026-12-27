//! What Windows does for the engine, behind small traits: which output
//! Windows plays through and switching it, the outputs' names and levels,
//! which apps are playing where, the players its media keys reach, playing
//! sound on one of the PC's own outputs, this PC's network connections,
//! whether a screen reader runs, this app's own device, being told of
//! sleep, wake and sign-out, and handing the sound back if the app dies.
//!
//! Nothing here calls Windows. The Windows implementation lives beside the
//! code it calls; [`Platform::passive`] stands in where there is none (it
//! knows nothing and switches nothing, so the person keeps choosing the
//! output in Windows), and [`fake::FakePlatform`] plays Windows in tests.

use std::sync::Arc;

pub use crate::model::facts::OutputKind;
pub use crate::model::PcOutputId;

mod ending;
pub(crate) use ending::OutputEnding;
#[cfg(any(windows, test))]
mod writes;
pub mod fake;
#[cfg(any(windows, test))]
mod install_hashes;
#[cfg(any(windows, test))]
#[path = "win/repair_policy.rs"]
mod repair_policy;
mod hotkeys;
pub use hotkeys::{DelayKeys, DelayPress, Hotkeys, KeyRegistration, KeySink, KeyStatus};
#[cfg(windows)]
pub(crate) mod win;
#[cfg(windows)]
pub use win::{reinstall_driver_elevated, repair_output};

/// The program listening on TCP `port` on this PC, as Windows names it
/// (`vncserver.exe (process 3120)`), when that can be known.
pub fn tcp_port_holder(port: u16) -> Option<String> {
    #[cfg(windows)]
    return win::tcp_port_holder(port);
    #[cfg(not(windows))]
    {
        let _ = port;
        None
    }
}

/// A listening TCP socket on `addr`. On Windows it is the port's only one
/// (`SO_EXCLUSIVEADDRUSE`): no other program can bind the same port beside
/// it, on any address, and the bind fails when one already has; see
/// [`share_port_after`] for the one exception. Elsewhere, as
/// `TcpListener::bind` makes it.
pub fn bind_tcp_listener(addr: std::net::SocketAddr) -> std::io::Result<std::net::TcpListener> {
    #[cfg(windows)]
    return win::bind_exclusive(addr);
    #[cfg(not(windows))]
    std::net::TcpListener::bind(addr)
}

/// Whether a port that can't be had for one socket alone (`error`) is
/// taken shared instead: only when no program listens on it and what holds
/// it are connections that are closing. Windows keeps a closed connection
/// a few minutes, and an exclusive port can't be bound again before its
/// connections are gone: the app started again at once would otherwise
/// lose its port to its own last run. No other program is let in beside it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn share_port_after(error: std::io::ErrorKind, listened: bool, closing: bool) -> bool {
    error == std::io::ErrorKind::AddrInUse && !listened && closing
}

// Exercise the platform-independent parts of the Windows implementation on test hosts.
#[cfg(all(test, not(windows)))]
#[path = "win/players.rs"]
mod players;
#[cfg(all(test, not(windows)))]
#[path = "win/network.rs"]
mod network;
#[cfg(all(test, not(windows)))]
#[path = "win/pass.rs"]
mod pass;
#[cfg(all(test, not(windows)))]
#[path = "win/endpoint_refresh.rs"]
mod endpoint_refresh;

/// One of Windows' sound outputs, with Windows' own names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    pub id: PcOutputId,
    /// Windows' full name, e.g. "Speakers (Realtek Audio)".
    pub friendly: String,
    /// The endpoint's own name, e.g. "Speakers", "Headphones".
    pub name: String,
    /// The device it belongs to, e.g. "Realtek Audio".
    pub device: String,
    pub kind: OutputKind,
}

impl OutputInfo {
    /// The model's view of it.
    pub fn to_model(&self) -> crate::model::facts::PcOutput {
        crate::model::facts::PcOutput {
            id: self.id.clone(),
            friendly: self.friendly.clone(),
            name: self.name.clone(),
            device: self.device.clone(),
            kind: self.kind,
        }
    }
}

/// The roles Windows keeps a default output for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Console,
    Multimedia,
    Communications,
}

/// The roles choosing a speaker moves: calls stay on this PC unless the
/// person chose otherwise.
pub const PLAYBACK_ROLES: &[Role] = &[Role::Console, Role::Multimedia];
/// The same with calls.
pub const ALL_ROLES: &[Role] = &[Role::Console, Role::Multimedia, Role::Communications];

/// Windows' outputs: which one plays, switching it, names and levels.
pub trait Outputs: Send + Sync {
    /// The default Windows reports for one role.
    fn default_for(&self, role: Role) -> Option<PcOutputId>;
    /// Windows' default output (the console role), or `None` when this
    /// platform can't tell.
    fn default_output(&self) -> Option<PcOutputId> { self.default_for(Role::Console) }
    /// The output used by apps that follow Windows' default for calls.
    fn calls_output(&self) -> Option<PcOutputId> { self.default_for(Role::Communications) }
    /// This app's own output (its driver's endpoint), while Windows has it.
    fn our_output(&self) -> Option<PcOutputId>;
    /// Windows' names for an output; `None` once it is gone.
    fn describe(&self, id: &PcOutputId) -> Option<OutputInfo>;
    /// Read the endpoint's friendly name when opening it for capture.
    fn current_friendly(&self, id: &PcOutputId) -> Option<String> {
        self.describe(id).map(|o| o.friendly)
    }
    /// Every output that is switched on, this app's own among them.
    fn list(&self) -> Vec<OutputInfo>;
    /// Make `id` Windows' default output for `roles`. The caller reads the
    /// default back to know whether Windows took it.
    fn set_default(&self, id: &PcOutputId, roles: &[Role]) -> Result<(), String>;
    /// An output's level (0–100) and whether it is muted.
    fn volume(&self, id: &PcOutputId) -> Option<(u8, bool)>;
    /// Write an output's level, its mute, or both. What isn't given isn't
    /// written: Windows keeps the value it has now, which may be newer than
    /// the one `volume` last read.
    fn set_volume(&self, id: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Result<(), String>;
}

/// The key an app is known by in this seam, made from its program's file
/// name: lower case, without a folder and without ".exe" (`spotify` for
/// `C:\…\Spotify.exe`). An app's sound ([`AppAudio::key`]) and its player
/// ([`Player::app`]) carry the same key, which is how the two are matched.
pub fn app_key(program: &str) -> String {
    let file = program.rsplit(['\\', '/']).next().unwrap_or(program).trim();
    let lower = file.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// An app's sound on one output.
#[derive(Clone, Debug, PartialEq)]
pub struct AppAudio {
    /// The app's name as Windows shows it ("Spotify").
    pub app: String,
    /// The app's key ([`app_key`]); empty for Windows' system sounds and
    /// where the program can't be read.
    pub key: String,
    pub output: PcOutputId,
    /// The loudest peak since the last look, 0.0–1.0.
    pub peak: f32,
    /// Windows' own system sounds (a notification's ding).
    pub system_sounds: bool,
}

/// Which apps make sound on which output.
pub trait AudioSessions: Send + Sync {
    /// Every app's audio session on every active output, with its loudest
    /// peak since the last call.
    fn sessions(&self) -> Vec<AppAudio>;
    /// The level on an output now, 0.0–1.0 (the panel's meter).
    fn peak(&self, output: &PcOutputId) -> f32;
}

/// What a player does, as Windows' media sessions tell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlayerStatus {
    Playing,
    Paused,
    Stopped,
    /// Opening, changing track, closed, or not said.
    Other,
}

/// A player Windows' media keys reach (a media session).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Player {
    /// Names this session among those in the list, for as long as it
    /// lasts.
    pub id: String,
    /// Its app's key ([`app_key`]), the same as [`AppAudio::key`] of that
    /// app's sound. `None` where Windows names the session in a way that
    /// can't be matched to a program: such a player is never matched to any
    /// sound.
    pub app: Option<String>,
    /// Windows' name for the app (*Spotify*), where it gives one.
    pub name: Option<String>,
    pub status: PlayerStatus,
    /// What it plays, where it says.
    pub title: Option<crate::now_playing::NowPlaying>,
}

/// The players Windows' media keys reach.
pub trait Players: Send + Sync {
    /// Every media session now.
    fn list(&self) -> Vec<Player>;
    /// Pause it, as pause pressed in the player would.
    fn pause(&self, id: &str) -> Result<(), String>;
    /// Start it, as play pressed in the player would.
    fn play(&self, id: &str) -> Result<(), String>;
}

/// Sound played on one of the PC's own outputs while Windows sends
/// everything to this app's device.
pub trait PassThrough: Send + Sync {
    /// Play what [`write`](PassThrough::write) gives on `output` from now
    /// on, in place of any output opened before.
    fn open(&self, output: &PcOutputId) -> Result<(), String>;
    /// Interleaved 16-bit frames at `rate` with `channels`. Returns at
    /// once: what the output can't take in time is dropped. Nothing
    /// happens while no output is open.
    fn write(&self, frames: &[i16], rate: u32, channels: u16);
    /// Stop playing and let the output go.
    fn close(&self);
}

/// What a network connection is.
pub use crate::model::situation::ConnKind;

/// One of this PC's network connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetConnection {
    /// Windows' id for the network's profile: the same network has the
    /// same id each time this PC joins it.
    pub id: String,
    /// Its name, where Windows gives one.
    pub name: Option<String>,
    pub kind: ConnKind,
    /// Windows' id of the adapter the connection is on, where it is known.
    pub adapter: Option<String>,
    /// Whether Windows treats the network as private (`true`) or public
    /// (`false`); `None` where it can't be told or is neither (a domain's
    /// network).
    pub private: Option<bool>,
    /// Its adapter is a VPN's tunnel, as far as its type and description
    /// say (see `win::network`).
    pub vpn: bool,
}

/// This PC's network connections.
pub trait Network: Send + Sync {
    /// The connections that are up now; empty when this PC has none.
    fn connections(&self) -> Vec<NetConnection>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PopupSettings {
    pub minimum_seconds: u32,
    pub quiet_desktop: bool,
}

/// What the app needs to know about the person's desktop.
pub trait Desk: Send + Sync {
    fn popup_settings(&self) -> PopupSettings { PopupSettings::default() }
    /// A screen reader runs.
    fn screen_reader(&self) -> bool;
}

pub(crate) const REPAIR_TIMEOUT_MS: u32 = 120_000;

/// The elevated process has exited or Windows declined to start it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepairExit {
    Success,
    Cancelled,
    FilesChanged,
    NoRecord,
    #[default]
    Failed,
}

/// How installing the sound driver again on purpose ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reinstall {
    /// The driver went onto the device again; `restart`: Windows must restart
    /// before it runs.
    Done { restart: bool },
    /// Windows asked for administrator approval, and it wasn't given.
    NotApproved,
    Failed(ReinstallFailure),
}

/// Why installing the driver again didn't work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReinstallFailure {
    /// A file it needs is missing from the app's folder, so nothing was run.
    Files,
    FilesChanged,
    NoRecord,
    /// Windows didn't accept the driver package; the device keeps its driver.
    NotAccepted,
    /// A test build, whose driver runs only in Windows' test-signing mode.
    TestSigning,
    /// Windows couldn't set the device up.
    Device,
    /// Windows didn't start the driver.
    NotStarted,
    /// The driver runs, but Windows shows no sound output for it.
    NoOutput,
    /// The sound output is turned off in Windows.
    OutputOff,
    /// Another repair holds the lock for this sound device.
    Busy,
    /// A run log is available when the helper got far enough to create it.
    Other(Option<std::path::PathBuf>),
}

pub(crate) const REINSTALL_BUSY: u32 = 27;

impl Reinstall {
    /// From the exit code of the approved helper, which passes on that of
    /// scripts\Install-Driver.ps1.
    pub fn from_exit_code(code: u32, log: Option<std::path::PathBuf>) -> Self {
        use ReinstallFailure::*;
        match code {
            0 => Reinstall::Done { restart: false },
            3010 => Reinstall::Done { restart: true },
            20 => Reinstall::Failed(NotAccepted),
            21 => Reinstall::Failed(Device),
            22 => Reinstall::Failed(NotStarted),
            23 => Reinstall::Failed(NoOutput),
            24 => Reinstall::Failed(OutputOff),
            25 => Reinstall::Failed(TestSigning),
            REINSTALL_BUSY => Reinstall::Failed(Busy),
            28 => Reinstall::Failed(FilesChanged),
            29 => Reinstall::Failed(NoRecord),
            _ => Reinstall::Failed(Other(log)),
        }
    }
}

/// How long installing the driver again may take once approved: the
/// script waits up to 45 s for the device and its output, and Windows' own
/// tools can take a minute each.
#[cfg(windows)]
pub(crate) const REINSTALL_TIMEOUT_MS: u32 = 300_000;

/// Whether this copy can install its sound driver again: the files that
/// takes are beside it.
pub fn can_reinstall_driver() -> bool {
    #[cfg(windows)]
    {
        win::can_reinstall_driver()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Installs the sound driver again with administrator approval; calls
/// `approved` once Windows has started the approved helper, then waits for
/// it.
pub fn reinstall_driver(approved: &mut dyn FnMut()) -> Reinstall {
    #[cfg(windows)]
    {
        win::reinstall_driver(approved)
    }
    #[cfg(not(windows))]
    {
        let _ = approved;
        Reinstall::Failed(ReinstallFailure::Other(None))
    }
}

/// This app's own output in Windows.
pub trait OurDevice: Send + Sync {
    fn can_repair(&self) -> bool { false }
    fn turned_off(&self) -> bool;
    fn turn_on(&self) -> Result<(), String>;
    /// Call approved once Windows starts the elevated process, then wait for its exit.
    fn repair(&self, approved: &mut dyn FnMut()) -> RepairExit;
    /// Name it, e.g. "Kitchen (Stream To Speaker)". Returns at once.
    fn rename(&self, name: &str) -> Result<(), String>;
    /// Wait up to `max` for the last rename to be done (at quit).
    fn settle(&self, _max: std::time::Duration) {}
}

/// The physical outputs Windows used before the app took each playback role.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlaybackBack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console: Option<PcOutputId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multimedia: Option<PcOutputId>,
}

impl PlaybackBack {
    pub(crate) fn is_empty(&self) -> bool { self.console.is_none() && self.multimedia.is_none() }

    pub(crate) fn available(mut self, active: impl Fn(&PcOutputId) -> bool) -> Self {
        self.console = self.console.filter(&active);
        self.multimedia = self.multimedia.filter(active);
        self
    }

    pub(crate) fn output(&self, role: Role) -> Option<&PcOutputId> {
        match role {
            Role::Console => self.console.as_ref(),
            Role::Multimedia => self.multimedia.as_ref(),
            Role::Communications => None,
        }
    }
}

/// The defaults the app can return and the name to leave on its device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandbackPlan {
    pub our_output: Option<PcOutputId>,
    pub playback: Option<PcOutputId>,
    pub original: PlaybackBack,
    pub calls: Option<PcOutputId>,
    pub name: String,
}

impl HandbackPlan {
    /// A crash can happen before the driver has read the person's saved place.
    #[cfg(any(windows, test))]
    fn before_driver(outputs: &dyn Outputs) -> Self {
        let default: Vec<_> = outputs.default_output().into_iter().collect();
        Self::for_outputs(outputs, &default, PlaybackBack::default(), outputs.calls_output(), crate::model::view::device_name_not_running(crate::model::text::Lang::English))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn for_outputs(outputs: &dyn Outputs, used_last: &[PcOutputId], original: PlaybackBack, saved_calls: Option<PcOutputId>, name: String) -> Self {
        let ours = outputs.our_output();
        let active: Vec<_> = outputs.list().into_iter().filter(|o| Some(&o.id) != ours.as_ref())
            .map(|o| crate::engine::place::OutputWorld { id: o.id, kind: o.kind, name: o.name }).collect();
        let pc = crate::engine::place::outputs::pc_own_output(used_last, &active);
        let calls = saved_calls.filter(|id| active.iter().any(|o| o.id == *id)).or_else(|| pc.clone());
        let original = original.available(|id| active.iter().any(|o| o.id == *id));
        Self { our_output: ours, calls, playback: pc, original, name }
    }

    /// Give back each role that is on the app's output (ordinary playback,
    /// media, calls): to the output it had before the app took it, else to
    /// the PC's own. Each is read back afterwards: the roles Windows still
    /// has on the app's output.
    fn return_roles(&self, lookup: impl FnOnce() -> Option<PcOutputId>,
        mut current: impl FnMut(Role) -> Option<PcOutputId>, mut set: impl FnMut(&PcOutputId, Role) -> Result<(), String>) -> Vec<Role> {
        let Some(ours) = self.our_output.clone().or_else(lookup) else { return Vec::new() };
        let mut kept = Vec::new();
        for &role in ALL_ROLES {
            if current(role).as_ref() != Some(&ours) { continue; }
            let target = if role == Role::Communications { self.calls.as_ref() } else { self.original.output(role).or(self.playback.as_ref()) };
            if let Some(target) = target {
                let _ = set(target, role);
                if current(role).as_ref() == Some(&ours) {
                    if let Some(pc) = &self.playback { let _ = set(pc, role); }
                }
            }
            if current(role).as_ref() == Some(&ours) { kept.push(role); }
        }
        kept
    }
}

/// What the watcher does with Windows' roles when it gives the sound back
/// after the app has ended, and what it then says of the sound: each role
/// that is on the app's output goes back (`give_back`, which returns the
/// roles Windows kept there), `settle` lets Windows be read again, and the
/// sound is "on" one of the PC's outputs only when none of the three roles
/// is on the app's output any more. `None`, having changed nothing more,
/// once `alone` says a copy of the app runs again.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn hand_back_for_watcher(
    outputs: &dyn Outputs,
    used_last: &[PcOutputId],
    original: PlaybackBack,
    saved_calls: Option<PcOutputId>,
    name: &str,
    alone: &dyn Fn() -> bool,
    give_back: &mut dyn FnMut(&HandbackPlan) -> Vec<Role>,
    settle: &mut dyn FnMut(),
) -> Option<crate::watcher::SoundAfter> {
    use crate::watcher::SoundAfter;
    let ours = outputs.our_output();
    let on_ours = |ours: &Option<PcOutputId>| -> Vec<Role> {
        match ours {
            Some(ours) => ALL_ROLES.iter().copied().filter(|r| outputs.default_for(*r).as_ref() == Some(ours)).collect(),
            None => Vec::new(),
        }
    };
    let held = on_ours(&ours);
    if !alone() {
        return None;
    }
    if !held.is_empty() {
        let plan = HandbackPlan::for_outputs(outputs, used_last, original, saved_calls, name.to_string());
        let kept = give_back(&plan);
        if !kept.is_empty() {
            log::warn!("watcher: Windows kept {kept:?} on the app's output");
        }
    }
    if !alone() {
        return None;
    }
    settle();
    let list = outputs.list();
    if list.is_empty() {
        // Not even the app's output: nothing plays anywhere.
        return Some(SoundAfter::NoOutput);
    }
    let ours = outputs.our_output().or(ours);
    // Sound is back when every role is: one that is still on the app's
    // output (calls, or media) goes nowhere while the app doesn't run.
    if !on_ours(&ours).is_empty() {
        return Some(SoundAfter::MayBeOnApp);
    }
    Some(match outputs.default_output() {
        Some(id) => match list.iter().find(|o| o.id == id) {
            Some(o) => {
                let models: Vec<_> = list.iter().map(OutputInfo::to_model).collect();
                SoundAfter::On { output: o.to_model().label_among(&models), moved: !held.is_empty() }
            }
            None => SoundAfter::MayBeOnApp,
        },
        None => SoundAfter::MayBeOnApp,
    })
}

/// What happens to the sound if the app ends without quitting.
pub trait Handback: Send + Sync {
    /// If the app dies, give Windows' output back to `output` (when this
    /// app's output is the default) and name this app's output `name`.
    /// Called again whenever either changes.
    fn prepare(&self, plan: &HandbackPlan);
    /// Return each role that still belongs to the app to its prepared output.
    fn hand_back_now(&self);
}

/// Something Windows tells the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemEvent {
    /// Windows' default output changed (the person picked another, or
    /// Windows did when headphones arrived).
    DefaultOutputChanged,
    /// An output came or went.
    OutputsChanged,
    /// The PC is about to sleep.
    Suspending,
    /// The PC woke.
    Resumed,
    /// The person is signing out or Windows is shutting down.
    SessionEnding,
    /// A media session came, went, or changed what it does
    /// ([`Players::list`] has them as they are now).
    PlayersChanged,
    /// This PC's network connections changed ([`Network::connections`]).
    NetworkChanged,
}

/// Called on Windows' thread; must return at once.
pub type EventSink = Arc<dyn Fn(SystemEvent) + Send + Sync>;

/// Where Windows' notices arrive.
pub trait SystemEvents: Send + Sync {
    fn subscribe(&self, sink: EventSink);
}

/// Everything the engine asks of Windows.
#[derive(Clone)]
pub struct Platform {
    pub(crate) ending: Arc<OutputEnding>,
    pub outputs: Arc<dyn Outputs>,
    pub hotkeys: Arc<dyn Hotkeys>,
    pub sessions: Arc<dyn AudioSessions>,
    pub device: Arc<dyn OurDevice>,
    pub handback: Arc<dyn Handback>,
    pub events: Arc<dyn SystemEvents>,
    pub players: Arc<dyn Players>,
    pub pass: Arc<dyn PassThrough>,
    pub network: Arc<dyn Network>,
    pub desk: Arc<dyn Desk>,
}

/// The app makes its output Windows' default when a speaker is ready, and
/// gives it back. `false` leaves the choice to the person: the panel then
/// says Windows didn't switch and links to Sound settings (the fallback
/// where switching misbehaves).
pub const SWITCH_WINDOWS_OUTPUT: bool = true;

impl Platform {
    /// The PC this runs on: Windows' own outputs, sessions and notices on
    /// Windows (passive where they can't be reached), passive elsewhere.
    pub fn this_pc() -> Self {
        #[cfg(windows)]
        let p = win::platform();
        #[cfg(not(windows))]
        let p = Platform::passive();
        if SWITCH_WINDOWS_OUTPUT {
            p
        } else {
            p.without_switching()
        }
    }

    /// Knows nothing and does nothing: Windows' outputs are left to the
    /// person, as before the app could switch them.
    pub fn passive() -> Self {
        let p = Arc::new(Passive);
        Platform {
            ending: Arc::default(),
            outputs: p.clone(),
            hotkeys: p.clone(),
            sessions: p.clone(),
            device: p.clone(),
            handback: p.clone(),
            events: p.clone(),
            players: p.clone(),
            pass: p.clone(),
            network: p.clone(),
            desk: p,
        }
    }

    /// The same platform, except that it never changes Windows' default
    /// output: every switch is refused, so the engine says so and the
    /// person picks the output in Windows.
    pub fn without_switching(self) -> Self {
        Platform { outputs: Arc::new(NoSwitch(self.outputs)), ..self }
    }

    /// Whether this platform can say which output Windows plays through.
    pub fn knows_outputs(&self) -> bool {
        self.outputs.default_output().is_some()
    }
}

/// Outputs that never switch (see [`Platform::without_switching`]).
struct NoSwitch(Arc<dyn Outputs>);

impl Outputs for NoSwitch {
    fn default_for(&self, role: Role) -> Option<PcOutputId> { self.0.default_for(role) }
    fn our_output(&self) -> Option<PcOutputId> {
        self.0.our_output()
    }
    fn describe(&self, id: &PcOutputId) -> Option<OutputInfo> {
        self.0.describe(id)
    }
    fn list(&self) -> Vec<OutputInfo> {
        self.0.list()
    }
    fn set_default(&self, _: &PcOutputId, _: &[Role]) -> Result<(), String> {
        Err("Windows' output is left to the person on this PC".into())
    }
    fn volume(&self, id: &PcOutputId) -> Option<(u8, bool)> {
        self.0.volume(id)
    }
    fn set_volume(&self, id: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Result<(), String> {
        self.0.set_volume(id, level, muted)
    }
}

struct Passive;

impl Outputs for Passive {
    fn default_for(&self, _: Role) -> Option<PcOutputId> { None }
    fn our_output(&self) -> Option<PcOutputId> {
        None
    }
    fn describe(&self, _: &PcOutputId) -> Option<OutputInfo> {
        None
    }
    fn list(&self) -> Vec<OutputInfo> {
        Vec::new()
    }
    fn set_default(&self, _: &PcOutputId, _: &[Role]) -> Result<(), String> {
        Err("this platform can't switch Windows' output".into())
    }
    fn volume(&self, _: &PcOutputId) -> Option<(u8, bool)> {
        None
    }
    fn set_volume(&self, _: &PcOutputId, _: Option<u8>, _: Option<bool>) -> Result<(), String> {
        Err("this platform can't set an output's level".into())
    }
}

impl AudioSessions for Passive {
    fn sessions(&self) -> Vec<AppAudio> {
        Vec::new()
    }
    fn peak(&self, _: &PcOutputId) -> f32 {
        0.0
    }
}

impl OurDevice for Passive {
    fn turned_off(&self) -> bool { false }
    fn turn_on(&self) -> Result<(), String> { Err("No Windows audio worker".into()) }
    fn repair(&self, _: &mut dyn FnMut()) -> RepairExit { RepairExit::Failed }
    fn rename(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

impl Handback for Passive {
    fn prepare(&self, _: &HandbackPlan) {}
    fn hand_back_now(&self) {}
}

impl SystemEvents for Passive {
    fn subscribe(&self, _: EventSink) {}
}

impl Players for Passive {
    fn list(&self) -> Vec<Player> {
        Vec::new()
    }
    fn pause(&self, _: &str) -> Result<(), String> {
        Err("this platform can't reach players".into())
    }
    fn play(&self, _: &str) -> Result<(), String> {
        Err("this platform can't reach players".into())
    }
}

impl PassThrough for Passive {
    fn open(&self, _: &PcOutputId) -> Result<(), String> {
        Err("this platform can't play on the PC's own outputs".into())
    }
    fn write(&self, _: &[i16], _: u32, _: u16) {}
    fn close(&self) {}
}

/// A platform that can't tell says this PC has one connection, wired and
/// without a name: an empty list would read as "this PC is offline", and
/// every speaker that stops answering would be put down to that.
impl Network for Passive {
    fn connections(&self) -> Vec<NetConnection> {
        vec![NetConnection { id: "unknown".into(), name: None, kind: ConnKind::Wired, adapter: None, private: None, vpn: false }]
    }
}

impl Desk for Passive {
    fn screen_reader(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reinstall_exit_codes_keep_the_reason_and_the_unknown_runs_log() {
        use ReinstallFailure::*;
        let log = std::path::PathBuf::from("a folder/logs/reinstall-driver-123.log");
        for (code, expected) in [
            (0, Reinstall::Done { restart: false }), (3010, Reinstall::Done { restart: true }),
            (20, Reinstall::Failed(NotAccepted)), (21, Reinstall::Failed(Device)),
            (22, Reinstall::Failed(NotStarted)), (23, Reinstall::Failed(NoOutput)),
            (24, Reinstall::Failed(OutputOff)), (25, Reinstall::Failed(TestSigning)),
            (27, Reinstall::Failed(Busy)), (1, Reinstall::Failed(Other(Some(log.clone())))),
        ] {
            assert_eq!(Reinstall::from_exit_code(code, Some(log.clone())), expected);
        }
    }

    #[test]
    fn an_apps_key_is_its_programs_name_in_lower_case_without_exe() {
        assert_eq!(app_key(r"C:\Users\someone\AppData\Roaming\Spotify\Spotify.exe"), "spotify");
        assert_eq!(app_key("Spotify.exe"), "spotify");
        assert_eq!(app_key("chrome.EXE"), "chrome");
        assert_eq!(app_key("/usr/bin/vlc"), "vlc");
        assert_eq!(app_key("Apple Music.exe"), "apple music", "a space in the name stays");
        assert_eq!(app_key("foobar2000"), "foobar2000");
        assert_eq!(app_key(""), "");
    }

    #[test]
    fn a_port_is_shared_only_with_connections_that_are_closing() {
        use std::io::ErrorKind::{AddrInUse, PermissionDenied};
        // Only closing connections hold it (the app's own last run): shared.
        assert!(share_port_after(AddrInUse, false, true));
        // A program listens there, or nothing is seen holding it, or
        // Windows keeps it: never shared.
        assert!(!share_port_after(AddrInUse, true, true));
        assert!(!share_port_after(AddrInUse, false, false));
        assert!(!share_port_after(PermissionDenied, false, true));
    }
}

pub(crate) mod neighbour;
