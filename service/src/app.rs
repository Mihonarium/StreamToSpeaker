//! Central application state and actions.
//!
//! `App` owns everything shared across the audio thread, the optional HTTP
//! server, the egui window, and the system tray. Each consumer holds an
//! `Arc<App>` and calls methods. Atomic-backed knobs are exposed directly
//! for read paths that are on the audio hot path.

use anyhow::{anyhow, Result};
use log::{debug, info, warn};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::update_check::{self, ReleaseInfo};

use crate::airplay::ap2_rtsp::Ap2Rtsp;
use crate::airplay::ap2_session::DEFAULT_AIRPLAY_PORT;
use crate::airplay::hap_pairing::{PairingCredentials, StoredPairing};
use crate::airplay::{
    AirPlay2Session, AirPlay2SessionConfig, AirPlayDiscoveryState, AirPlayRenderer, AirPlaySession,
    AirPlaySessionConfig, Ap2StartError, Transport,
};
use crate::discovery_net::{self, MdnsController, NetAdapter, Resolved, SavedAdapter};
use crate::diagnostics::{Fault, Snapshot, WindowsAudio};
use crate::equalizer::{EqControl, EqReport, EqSettings};
use crate::gena::GenaManager;
use crate::http_server::{Declined, SpeakerInfo, StreamHub};
use crate::manual_speakers::{self, ManualKind, ManualSpeaker};
use crate::silence::DEFAULT_QUIESCENT_AFTER_PACKETS;
use crate::ssdp::{DiscoveryState, Renderer, SearchScope};
use crate::stream_profile::{self, Sinks, StreamProfile};
use crate::stream_gate::{canonical_ip, is_local_address, Grant, Peer, Refusal, StreamGate};
use crate::user_config::{ListeningMode, SpeakerSettings, UserConfig};
#[cfg(test)]
use crate::user_config::AutoConnect;
use crate::volume_sync::{sonos_to_millibels, PendingCommands, SpeakerCommand, VolumeSync};
use crate::web_access::{self, WebAccess, WebSecret};
use crate::{upnp, PRODUCT_NAME, WIRE_SAMPLE_RATE};

/// What keeps the speaker list in step with the Sonos app between
/// searches: a subscription to group changes for each Sonos system the
/// last search read, what each system last said, and the searches its
/// changes start.
#[derive(Default)]
pub(crate) struct TopologyWatch {
    systems: Vec<WatchedSystem>,
    /// A search for a group change waits (never more than one).
    search_pending: bool,
    /// When the last search for a group change started.
    last_search: Option<Instant>,
}

/// A Sonos system the speaker list follows.
struct WatchedSystem {
    /// The topology event URL of the unit the search read it from.
    url: String,
    /// The subscription there (`None` while it is being made).
    sub: Option<Arc<GenaManager>>,
    /// Every unit the search found in this system.
    units: std::collections::BTreeSet<String>,
    /// A digest of the groups its events last gave (`None` before its
    /// first).
    said: Option<u64>,
}

/// The least time between two searches that group changes start.
const GROUP_SEARCH_GAP: Duration = Duration::from_secs(10);

impl TopologyWatch {
    /// The system an admitted event belongs to: for the playing room's own
    /// subscription (`playing`: that room's id), the system the room is in;
    /// else the system whose subscription `sid` is. `Err` when it is
    /// neither, or when its groups name a unit of another system: no system
    /// speaks for another. `Ok(None)`: the playing room's, in no system the
    /// search read.
    fn system_for(&self, sid: &str, playing: Option<&str>, groups: &[crate::sonos::ZoneGroup]) -> Result<Option<usize>, ()> {
        let i = match playing {
            Some(uuid) => self.systems.iter().position(|s| s.units.contains(uuid)),
            None => {
                let ours = |s: &WatchedSystem| s.sub.as_ref().and_then(|g| g.sid()).as_deref() == Some(sid);
                Some(self.systems.iter().position(ours).ok_or(())?)
            }
        };
        let units = crate::sonos::units_of(groups);
        let foreign = self.systems.iter().enumerate().any(|(j, s)| Some(j) != i && !s.units.is_disjoint(&units));
        if foreign {
            return Err(());
        }
        Ok(i)
    }

    /// Note what system `i` said; true when its groups changed since it
    /// last said them. Its first word is no change: the list was read from
    /// it.
    fn heard(&mut self, i: usize, groups: &[crate::sonos::ZoneGroup]) -> bool {
        use std::hash::{Hash, Hasher};
        let mut sorted: Vec<_> = groups
            .iter()
            .map(|g| {
                let mut members: Vec<_> =
                    g.members.iter().map(|m| (&m.uuid, &m.zone_name, m.invisible, m.stereo_pair)).collect();
                members.sort();
                (&g.coordinator_uuid, members)
            })
            .collect();
        sorted.sort();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        sorted.hash(&mut hasher);
        let digest = Some(hasher.finish());
        let system = &mut self.systems[i];
        let changed = system.said.is_some() && system.said != digest;
        system.said = digest;
        changed
    }

    /// A group change wants a search: the wait before it starts, for a new
    /// one; `None` while one already waits. Searches start at least
    /// [`GROUP_SEARCH_GAP`] apart.
    fn want_search(&mut self, now: Instant) -> Option<Duration> {
        if self.search_pending {
            return None;
        }
        self.search_pending = true;
        Some(self.last_search.map_or(Duration::ZERO, |at| GROUP_SEARCH_GAP.saturating_sub(now.saturating_duration_since(at))))
    }

    /// The waiting search starts.
    fn search_starts(&mut self, now: Instant) {
        self.search_pending = false;
        self.last_search = Some(now);
    }
}

/// One running renderer session: the speaker we've handed our stream URL
/// to and its GENA subscription on RenderingControl.
pub struct RendererSession {
    /// Its latest topology identifies another room as coordinator.
    member: Arc<AtomicBool>,
    pub samples: Arc<crate::volume_sync::ReceiverAudio>,
    pub renderer: Renderer,
    pub gena: Arc<GenaManager>,
    /// The stream URI this speaker was given (it carries this PC's
    /// address on the speaker's network).
    #[allow(dead_code)]
    pub stream_uri: String,
    /// The stream gate's grant for this speaker's addresses (what privacy
    /// mode admits). Lives exactly as long as the session: dropping the
    /// session revokes them.
    pub stream_grant: Option<Grant>,
    /// The subscription to the speaker's transport events (what it plays,
    /// whether it re-buffers), when it offers them.
    pub transport: Option<Arc<GenaManager>>,
    /// A Sonos room's subscription to its system's topology (which rooms
    /// play together).
    pub topology: Option<Arc<GenaManager>>,
    /// Id the session reports instead of the renderer's own (a speaker
    /// added by address keeps its manual id, so the list highlights the
    /// row the user clicked and a relaunch reconnects through it).
    pub id_override: Option<String>,
    /// How the stream at `stream_uri` is served (see `stream_profile`).
    pub profile: StreamProfile,
    /// When the renderer was given `stream_uri`.
    pub stream_given_at: Instant,
    /// When it accepted Play.
    pub played_at: Instant,
}

/// Active session — either UPnP (pull-style, speaker fetches our HTTP
/// stream) or AirPlay (push-style, we send RTP/UDP to the speaker).
/// At most one of these is live at a time; switching tears down the
/// old and brings up the new.
pub enum ActiveSession {
    Upnp(RendererSession),
    AirPlay(AirPlaySession),
    AirPlay2(AirPlay2Session),
    /// Sendspin player (we push timestamped audio, like AirPlay).
    Sendspin(crate::sendspin::server::PlayerSession),
    /// Music Assistant as the output: its Sendspin input gets our audio.
    MusicAssistant(crate::sendspin_app::MaOutputSession),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpnpReception {
    /// A standalone speaker keeps its chosen name. For a group only the
    /// coordinator’s own request confirms receipt there.
    Renderer { coordinator: Option<String> },
    Other(String),
    NoReader,
}

impl ActiveSession {
    pub fn stable_id(&self) -> String {
        match self {
            ActiveSession::Upnp(s) => s
                .id_override
                .clone()
                .unwrap_or_else(|| s.renderer.stable_id()),
            ActiveSession::AirPlay(s) => s.renderer.stable_id(),
            ActiveSession::AirPlay2(s) => s.renderer.stable_id(),
            ActiveSession::Sendspin(s) => s.renderer.stable_id(),
            ActiveSession::MusicAssistant(_) => crate::sendspin_app::MA_OUTPUT_ID.to_string(),
        }
    }

    pub(crate) fn delay_route(&self) -> crate::delay::check::Route {
        use crate::delay::check::Route;
        match self {
            Self::Upnp(s) => Route::Upnp(s.profile),
            Self::Sendspin(_) => Route::Sendspin,
            Self::MusicAssistant(s) => Route::MusicAssistant(s.ip()),
            Self::AirPlay(s) => Route::AirPlay(s.evidence_probe().read().way),
            Self::AirPlay2(s) => Route::AirPlay(s.evidence_probe().read().way),
        }
    }

    /// Does this session drive the speaker selected as `id` (resolved to
    /// `target` for UPnP ids)?
    pub fn is_device(&self, id: &str, target: Option<&Renderer>) -> bool {
        if self.stable_id() == id {
            return true;
        }
        match (self, target) {
            (ActiveSession::Upnp(s), Some(t)) => s.renderer.same_device_as(t),
            _ => false,
        }
    }

    /// Is this a session to a receiver that announces another speaker's
    /// identity (see `RaopDetails::newcomer`)? Asked of the record, so
    /// pairs count their members.
    pub fn is_newcomer(&self) -> bool {
        match self {
            ActiveSession::AirPlay(s) => s.renderer.is_newcomer(),
            ActiveSession::AirPlay2(s) => s.renderer.is_newcomer(),
            _ => false,
        }
    }

    pub fn friendly_name(&self) -> String {
        match self {
            // A Sonos by its room, or every room of its group ("Living
            // Room + Kitchen"); any other renderer by its friendlyName.
            ActiveSession::Upnp(s) => s.renderer.display_name(),
            ActiveSession::AirPlay(s) => s.renderer.friendly_name.clone(),
            ActiveSession::AirPlay2(s) => s.renderer.friendly_name.clone(),
            ActiveSession::Sendspin(s) => s.renderer.friendly_name.clone(),
            ActiveSession::MusicAssistant(s) => s.name.clone(),
        }
    }

    pub fn ip(&self) -> IpAddr {
        match self {
            ActiveSession::Upnp(s) => s.renderer.ip,
            ActiveSession::AirPlay(s) => s.renderer.ip,
            ActiveSession::AirPlay2(s) => s.renderer.ip,
            ActiveSession::Sendspin(s) => s.renderer.ip,
            ActiveSession::MusicAssistant(s) => s.ip(),
        }
    }

    /// Make the speaker silent, for a speaker that still plays this PC's
    /// stream, before this PC plays the sound itself: UPnP `Stop`;
    /// AirPlay 1 `FLUSH`, then `TEARDOWN`; AirPlay 2 its stop as ever
    /// (`FLUSHBUFFERED` for a buffered stream, then `TEARDOWN`). Whether
    /// the speaker took it (an AirPlay 2 receiver's stop has no answer to
    /// read and counts as taken; so do Sendspin's and Music Assistant's).
    pub fn silence(self) -> bool {
        match self {
            ActiveSession::Upnp(s) => {
                unsubscribe_all(&s);
                if s.member.load(Ordering::Acquire) { return true; }
                match upnp::stop(&s.renderer.av_transport_control_url) {
                    Ok(()) => true,
                    Err(e) => {
                        debug!("UPnP Stop on {} failed: {}", s.renderer.friendly_name, e);
                        false
                    }
                }
            }
            ActiveSession::AirPlay(s) => s.silence(),
            other => {
                other.stop();
                true
            }
        }
    }

    /// Tear down — drops GENA subscription / RTSP connection /
    /// background threads. Failures aren't fatal, but the AirPlay 1
    /// TEARDOWN matters: a receiver that isn't told keeps the session for
    /// a while and refuses the next connect.
    pub fn stop(self) {
        match self {
            ActiveSession::Upnp(s) => stop_session(&s),
            ActiveSession::AirPlay(s) => s.stop(),
            ActiveSession::AirPlay2(s) => s.stop(),
            ActiveSession::Sendspin(s) => s.stop(),
            ActiveSession::MusicAssistant(s) => s.stop(),
        }
    }

    /// Whether [`Self::volume_control`] has one: false for Music
    /// Assistant, which keeps its own volume per speaker.
    pub fn has_volume_control(&self) -> bool {
        !matches!(self, ActiveSession::MusicAssistant(_))
    }

    /// The speaker's volume and mute control, detached from the session
    /// (see [`VolumeControl`]). UPnP goes via SetVolume SOAP
    /// (SetGroupVolume when streaming to a Sonos group, so the whole
    /// group scales like its Sonos-app slider); AirPlay via SET_PARAMETER
    /// over the existing RTSP socket. `None` for Music Assistant, which
    /// keeps its own volume per speaker.
    pub fn volume_control(&self) -> Option<VolumeControl> {
        match self {
            ActiveSession::Upnp(s) => Some(VolumeControl::upnp(&s.renderer, &s.samples)),
            ActiveSession::AirPlay(s) => Some(VolumeControl::AirPlay(s.volume_control())),
            ActiveSession::AirPlay2(s) => Some(VolumeControl::AirPlay2(s.volume_control())),
            ActiveSession::Sendspin(s) => Some(VolumeControl::Sendspin(s.volume_control())),
            ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// The speaker's level as its session starts, when known without
    /// asking it. AirPlay starts at the level the app sets. Sendspin uses
    /// the player's level when reported, or the app's level for a player
    /// with fixed volume. A UPnP speaker has to be asked separately.
    pub fn level_on_connect(&self) -> Option<u32> {
        match self {
            ActiveSession::AirPlay(s) => s.start_volume_known.then(|| s.volume_pct()),
            ActiveSession::AirPlay2(s) => s.start_volume_known.then(|| s.volume_pct()),
            ActiveSession::Sendspin(s) => s.volume(),
            ActiveSession::Upnp(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// A detached metadata sender for the bound speaker, if this session
    /// type supports track metadata (RAOP only today). Cloning it is
    /// cheap and lets the caller send without holding the session lock.
    pub fn metadata_handle(&self) -> Option<crate::airplay::session::MetadataHandle> {
        match self {
            ActiveSession::AirPlay(s) => s.metadata_handle(),
            ActiveSession::AirPlay2(_) | ActiveSession::Upnp(_) | ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// The speaker ended the session itself in a way that rules out an
    /// automatic reconnect (Sendspin goodbye such as "another_server").
    pub fn ended_by_speaker(&self) -> Option<String> {
        match self {
            ActiveSession::Sendspin(s) => s.ended_by_speaker(),
            ActiveSession::AirPlay(s) if s.ended_while_reachable() => Some(ENDED_WHILE_REACHABLE.into()),
            ActiveSession::AirPlay2(s)
                if s.fault().is_some_and(|f| f.code == crate::airplay::ap2_health::ENDED_BY_RECEIVER) =>
            {
                Some(ENDED_WHILE_REACHABLE.into())
            }
            _ => None,
        }
    }

    /// Short protocol label for diagnostics.
    pub fn transport_label(&self) -> &'static str {
        match self {
            ActiveSession::Upnp(_) => "UPnP",
            ActiveSession::AirPlay(_) => "AirPlay (RAOP)",
            ActiveSession::AirPlay2(_) => "AirPlay 2",
            ActiveSession::Sendspin(_) => "Sendspin",
            ActiveSession::MusicAssistant(_) => "Music Assistant (Sendspin)",
        }
    }

    /// True if the session has died mid-stream (dropped receiver). Only
    /// the push paths can tell: nothing watches whether a UPnP speaker
    /// still fetches the stream, so a UPnP session is never reported dead
    /// here, even when its speaker has stopped.
    pub fn is_dead(&self) -> bool {
        match self {
            ActiveSession::Upnp(_) => false,
            ActiveSession::AirPlay(s) => s.is_dead(),
            ActiveSession::AirPlay2(s) => s.is_dead(),
            ActiveSession::Sendspin(s) => s.is_dead(),
            ActiveSession::MusicAssistant(_) => false,
        }
    }

    /// What an AirPlay session knows of its speaker reaching this PC;
    /// `None` for the other kinds of session.
    pub fn reached(&self) -> Option<crate::airplay::Reached> {
        match self {
            ActiveSession::AirPlay(s) => Some(s.reached()),
            ActiveSession::AirPlay2(s) => Some(s.reached()),
            ActiveSession::Upnp(_) | ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// What an AirPlay session shows of its speaker's clock and of the
    /// buffered stream (see `airplay::evidence`); `None` for the other
    /// kinds of session.
    pub fn evidence_probe(&self) -> Option<crate::airplay::evidence::EvidenceProbe> {
        match self {
            ActiveSession::AirPlay(s) => Some(s.evidence_probe()),
            ActiveSession::AirPlay2(s) => Some(s.evidence_probe()),
            ActiveSession::Upnp(_) | ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// What an AirPlay session's speaker announced about its software.
    fn airplay_firmware(&self) -> Option<String> {
        match self {
            ActiveSession::AirPlay(s) => s.renderer.firmware.clone(),
            ActiveSession::AirPlay2(s) => s.renderer.firmware.clone(),
            ActiveSession::Upnp(_) | ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// The final fault reported by AirPlay 2. If authentication failed,
    /// the engine treats the receiver as asking for its code. For other
    /// faults it retries while sound is playing.
    pub fn final_fault(&self) -> Option<crate::airplay::ap2_health::Ap2Fault> {
        match self {
            ActiveSession::AirPlay2(s) => s
                .fault()
                .filter(|f| !f.retryable && f.code != crate::airplay::ap2_health::ENDED_BY_RECEIVER),
            ActiveSession::Upnp(_)
            | ActiveSession::AirPlay(_)
            | ActiveSession::Sendspin(_)
            | ActiveSession::MusicAssistant(_) => None,
        }
    }

    /// `(resend requests, packets re-sent)` for the AirPlay push paths;
    /// `None` for UPnP, where the speaker pulls over TCP and nothing is
    /// retransmitted at our level.
    pub fn resend_stats(&self) -> Option<(u64, u64)> {
        match self {
            ActiveSession::Upnp(_) => None,
            ActiveSession::AirPlay(s) => Some(s.resend_stats()),
            ActiveSession::AirPlay2(s) => Some(s.resend_stats()),
            ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => None,
        }
    }
}

pub type SharedSession = Arc<Mutex<Option<ActiveSession>>>;

/// Sets level (millibels) and mute on our endpoint, moving the Windows
/// volume slider.
pub type WindowsVolumePush = Box<dyn Fn(i32, bool) -> Result<()> + Send + Sync>;

/// How the app moves Windows' slider for its own output: through Windows'
/// endpoint volume when the engine runs on the real PC, else the driver's
/// push.
#[derive(Default)]
pub struct WindowsSlider {
    driver: OnceLock<WindowsVolumePush>,
    endpoint: OnceLock<Box<dyn Fn(u32, bool) -> bool + Send + Sync>>,
}

/// What a volume or mute change needs to reach the bound speaker, cloned
/// out of the session so the network round trip runs without the session
/// lock — the window takes that lock several times on every repaint.
#[derive(Clone)]
pub enum VolumeControl {
    /// RenderingControl on the speaker itself.
    Upnp(Option<String>, Arc<crate::volume_sync::ReceiverAudio>),
    /// GroupRenderingControl on a Sonos group's coordinator.
    UpnpGroup(String, Arc<crate::volume_sync::ReceiverAudio>),
    AirPlay(crate::airplay::session::VolumeHandle),
    AirPlay2(crate::airplay::ap2_session::VolumeHandle),
    Sendspin(crate::sendspin::server::VolumeHandle),
}

impl VolumeControl {
    fn upnp(r: &Renderer, samples: &Arc<crate::volume_sync::ReceiverAudio>) -> Self {
        match r.group_volume_control_url() {
            Some(url) => Self::UpnpGroup(url.to_owned(), samples.clone()),
            None => Self::Upnp(r.rendering_control_control_url.clone(), samples.clone()),
        }
    }

    fn samples(&self) -> &crate::volume_sync::ReceiverAudio {
        match self {
            Self::Upnp(_, samples) | Self::UpnpGroup(_, samples) => samples,
            Self::AirPlay(h) => &h.samples,
            Self::AirPlay2(h) => &h.samples,
            Self::Sendspin(h) => h.samples(),
        }
    }

    pub fn set_volume_pct(&self, pct: u32) -> Result<()> {
        match self {
            VolumeControl::Upnp(url, samples) => {
                let result = url.as_deref().map_or(Ok(()), |url| upnp::set_volume(url, pct));
                samples.write_result(pct, url.is_some() && result.is_ok());
                result
            }
            VolumeControl::UpnpGroup(url, samples) => {
                let result = upnp::set_group_volume(url, pct);
                samples.write_result(pct, result.is_ok());
                result
            }
            VolumeControl::AirPlay(h) => h.set_volume_pct(pct),
            VolumeControl::AirPlay2(h) => h.set_volume_pct(pct),
            VolumeControl::Sendspin(h) => h.set_volume_pct(pct),
        }
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.samples().mute(muted);
        match self {
            VolumeControl::Upnp(None, _) => Ok(()),
            VolumeControl::Upnp(Some(url), samples) | VolumeControl::UpnpGroup(url, samples) => {
                let result = if matches!(self, VolumeControl::UpnpGroup(..)) {
                    upnp::set_group_mute(url, muted)
                } else {
                    upnp::set_mute(url, muted)
                };
                if muted && result.is_ok() { samples.mute_accepted(); }
                result
            }
            VolumeControl::AirPlay(h) => h.set_mute(muted),
            VolumeControl::AirPlay2(h) => h.set_mute(muted),
            VolumeControl::Sendspin(h) => h.set_mute(muted),
        }
    }
}

/// Sends volume and mute changes to the bound speaker from a thread of its
/// own. Each send runs on a [`VolumeControl`] cloned under a brief session
/// lock, so a slow or unreachable speaker (a SOAP call can wait seconds)
/// holds up neither the window, which takes the session lock on every
/// repaint, nor the driver events queued behind a volume change. Changes
/// that arrive during a send wait in [`PendingCommands`], where a slider
/// drag collapses into its newest level. Each change is for the session
/// bound when it was queued; one left over when another speaker has been
/// bound since is dropped, never sent to the new speaker.
///
/// When a run of level changes is over, the thread also settles where the
/// speaker ended up (see [`VolumeSync::speaker_settle`]) and moves the
/// Windows slider there if that is not where we left it. Apart from the
/// level read as a session starts, only UPnP speakers' level reports
/// (GENA events) reach [`VolumeSync`]; for AirPlay and Sendspin the settle
/// finds nothing to do.
pub struct SpeakerControl {
    shared: Arc<SpeakerControlShared>,
}

struct SpeakerControlShared {
    pending: Mutex<PendingCommands>,
    wake: Condvar,
    closed: AtomicBool,
    /// Number of the bound session; changed whenever one is bound, under
    /// the session lock.
    session: AtomicU64,
}

impl SpeakerControl {
    fn new(session: SharedSession, vsync: Arc<VolumeSync>, windows: Arc<WindowsSlider>) -> Self {
        let shared = Arc::new(SpeakerControlShared {
            pending: Mutex::new(PendingCommands::default()),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
            session: AtomicU64::new(0),
        });
        let worker = shared.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("stream-to-speaker-volume".to_string())
            .spawn(move || run_speaker_control(&worker, &session, &vsync, &windows))
        {
            warn!("speaker volume thread failed to start: {}", e);
        }
        Self { shared }
    }

    /// Queue a change for the bound speaker; returns at once.
    pub fn send(&self, cmd: SpeakerCommand) {
        let session = self.shared.session.load(Ordering::Acquire);
        self.shared.pending.lock().unwrap().push(session, cmd);
        self.shared.wake.notify_one();
    }

    /// A new session is being bound (call under the session lock). Returns
    /// its number.
    fn session_bound(&self) -> u64 {
        self.shared.session.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Number of the session bound last.
    fn session_number(&self) -> u64 {
        self.shared.session.load(Ordering::Acquire)
    }
}

impl Drop for SpeakerControl {
    fn drop(&mut self) {
        let _pending = self.shared.pending.lock().unwrap();
        self.shared.closed.store(true, Ordering::Release);
        self.shared.wake.notify_all();
    }
}

/// Set the Windows slider to `level`: through Windows' endpoint volume when
/// the engine set that up, else through the driver if it is there.
fn push_windows_level(windows: &WindowsSlider, level: u32, muted: bool) {
    if windows.endpoint.get().is_some_and(|set| set(level.min(100), muted)) {
        return;
    }
    push_windows_level_by_driver(windows, level, muted);
}

/// Set the Windows slider to `level` through the driver, if it is there.
fn push_windows_level_by_driver(windows: &WindowsSlider, level: u32, muted: bool) {
    if let Some(push) = windows.driver.get() {
        if let Err(e) = push(sonos_to_millibels(level), muted) {
            warn!("failed to push volume to Windows: {:#}", e);
        }
    }
}

fn run_speaker_control(
    shared: &SpeakerControlShared,
    session: &SharedSession,
    vsync: &VolumeSync,
    windows: &WindowsSlider,
) {
    // A level went to the speaker since the last settle.
    let mut settle_due = false;
    loop {
        let next = {
            let mut pending = shared.pending.lock().unwrap();
            loop {
                if shared.closed.load(Ordering::Acquire) {
                    return;
                }
                if let Some(next) = pending.pop() {
                    break Some(next);
                }
                if !settle_due {
                    pending = shared.wake.wait(pending).unwrap();
                    continue;
                }
                match vsync.speaker_run_ends_in() {
                    Some(left) => pending = shared.wake.wait_timeout(pending, left).unwrap().0,
                    None => break None,
                }
            }
        };
        let Some((number, cmd)) = next else {
            settle_due = false;
            if let Some(level) = vsync.speaker_settle() {
                info!("speaker -> windows: volume {} (where the speaker settled)", level);
                push_windows_level(windows, level, vsync.is_muted());
            }
            continue;
        };
        let control = {
            let guard = session.lock().unwrap();
            if shared.session.load(Ordering::Acquire) != number {
                debug!("dropping {:?} queued for a speaker no longer bound", cmd);
                None
            } else {
                let control = guard.as_ref().and_then(|s| s.volume_control());
                // Under the session lock, so a speaker bound meanwhile
                // starts from a clean run.
                if let (Some(_), SpeakerCommand::Volume(level)) = (&control, cmd) {
                    vsync.speaker_send_start(level);
                }
                control
            }
        };
        let Some(control) = control else { continue };
        let result = match cmd {
            SpeakerCommand::Volume(level) => {
                // AirPlay uses its volume for mute. Keep the level for the next unmute.
                let result = match &control {
                    VolumeControl::AirPlay(h) if vsync.is_muted() => Ok(h.remember_volume_pct(level)),
                    VolumeControl::AirPlay2(h) if vsync.is_muted() => Ok(h.remember_volume_pct(level)),
                    _ => control.set_volume_pct(level),
                };
                vsync.speaker_send_done();
                settle_due = true;
                result
            }
            SpeakerCommand::Mute(muted) => {
                let result = control.set_mute(muted);
                // A speaker that took the mute itself and refuses the unmute
                // is still muted. The app says so again, in the window and
                // on Windows' slider, as on the speaker's own report.
                let still_muted = !muted && control.samples().unmute_answered(result.is_ok()) && {
                    let _bound = session.lock().unwrap();
                    let bound = shared.session.load(Ordering::Acquire) == number;
                    if bound { vsync.note_muted(true); }
                    bound
                };
                if still_muted {
                    if let Some(level) = vsync.current_level() {
                        push_windows_level(windows, level, true);
                    }
                }
                result
            }
        };
        if let Err(e) = result {
            match cmd {
                SpeakerCommand::Volume(level) => warn!("set speaker volume to {} failed: {:#}", level, e),
                SpeakerCommand::Mute(muted) => warn!("set speaker mute to {} failed: {:#}", muted, e),
            }
        }
    }
}

/// How long quitting waits for the speaker to answer its Stop or TEARDOWN.
const QUIT_TEARDOWN_WAIT: Duration = Duration::from_secs(2);
/// How long an AirPlay speaker has to reach this PC before the app says it
/// hasn't. Speakers ask for the time every few seconds; the AirPlay 2
/// clock's own log says so of a silent one after 5 s.
const REACH_WAIT: Duration = Duration::from_secs(6);

/// Whether a speaker that refused the buffered stream itself (it answered
/// the stream's SETUP with a refusal, or refused every anchor while its
/// clock and this PC's reached each other) gets the realtime stream at the
/// same delay on the connects after it, as its record says, for
/// [`BUFFERED_REFUSAL_KEPT_FOR`] or until it announces another firmware. A
/// refused SETUP already went on with realtime within the session; a
/// refused anchor ends the session, and the reconnect after it is the
/// realtime one. A failure that tells nothing about the speaker (no answer,
/// a reply that can't be read, this PC's PTP ports or a firewall in the
/// way) isn't kept: the reconnect offers the buffered stream again and,
/// failing the same way, says what to fix. Going back (false): every
/// connect offers the buffered stream again (a refused anchor is then
/// tried again on the reconnect, and reported for good after the second).
const REMEMBER_BUFFERED_REFUSAL: bool = true;

/// How long after the app last saw a speaker refuse the buffered stream it
/// keeps that speaker on the realtime stream ([`REMEMBER_BUFFERED_REFUSAL`]).
/// Then the buffered stream is offered again: a speaker whose firmware
/// changed without its announcement saying so, or that refused for a while
/// only, gets it back; one that still refuses costs one refused SETUP, or
/// one session's anchor wait and a reconnect, per this time. Longer: fewer
/// such tries; shorter: a refusal that passed is forgotten sooner.
const BUFFERED_REFUSAL_KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

/// Whether an Apple TV or a HomePod that also offers AirPlay 2 is tried
/// over AirPlay 2 first once a person said that AirPlay 1 stays silent on
/// it (on the firmware it announces now), unless they said the same of
/// AirPlay 2: the record's part of how Apple devices are routed, which
/// [`crate::airplay::discovery::APPLE_DEVICES_AIRPLAY2_FIRST`] already
/// covers while it is set. Other speakers keep the order they have
/// whatever a person said (a Sonos is kept on AirPlay 1 on purpose, see
/// `airplay_attempts`). AirPlay 1 stays the fallback after an error. Going
/// back (false): what a person said doesn't change the order.
const AIRPLAY2_FIRST_AFTER_SILENT_AIRPLAY1: bool = true;

/// The AirPlay session bound last, as the app keeps it to read its evidence
/// while it runs and after it has ended, and to note in its speaker's
/// record what it showed.
struct BoundEvidence {
    /// The speaker's id.
    id: String,
    /// The session number it was bound under.
    number: u64,
    /// What the speaker announced about its software.
    firmware: Option<String>,
    /// Its facts may go into the speaker's record: not a newcomer.
    own: bool,
    probe: crate::airplay::evidence::EvidenceProbe,
    /// What of it has gone into the record already.
    noted: Noted,
}

/// What a session's evidence put into its speaker's record, once each.
#[derive(Clone, Copy, Debug, Default)]
struct Noted {
    buffered_refused: bool,
    failed: bool,
    came_up: bool,
}

/// How a connect to an AirPlay speaker goes, from what it announces, the
/// app-wide settings and its record (see [`App::airplay_route`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AirPlayRoute {
    pub family: crate::delay::Family,
    /// AirPlay 2 is tried before AirPlay 1.
    pub airplay2_first: bool,
    /// `prefer_realtime_airplay`: the realtime stream on every delay.
    pub prefer_realtime: bool,
    /// The speaker refused the buffered stream lately, on the firmware it
    /// announces now: realtime at the same delay (see
    /// [`REMEMBER_BUFFERED_REFUSAL`]).
    pub buffered_refused: bool,
    /// What a HomePod, or a stereo pair, reported it needs between a
    /// packet's arrival and its playing when it last played in this run,
    /// ms: its floor follows it (see [`crate::delay::homepod_floor_ms`]).
    pub homepod_need_ms: Option<u32>,
}

/// What [`App::take_stream_off_number`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TakenOff {
    /// The UPnP speaker was told Stop; its session is kept.
    Stopped,
    /// The receiver (this id) was let go.
    LetGo(String),
}

/// Access the person closed (see [`App::unsaved_closures`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Closing {
    /// The person chose Always block it.
    AnyDevice,
    /// *Control from your phone* turned off.
    Phone,
    Scripts,
    Password(String),
}

/// What [`App::play_held_stream`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeldStream {
    /// The speaker held this binding's stream and was told Play.
    Played,
    /// The speaker holds another source now, named by `who` when it is
    /// another PC running this app: it is left as it is.
    OtherSource { who: Option<String> },
    /// The speaker couldn't be asked, didn't play, or this binding is gone.
    NotPlayed,
}

/// Whether two addresses are on the same server (scheme, host and port):
/// a speaker that rewrote this PC's stream address still plays from it.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin() && a.origin().is_tuple(),
        _ => false,
    }
}

/// What [`ActiveSession::ended_by_speaker`] says of an AirPlay receiver
/// that ended this PC's session while it still answers.
pub(crate) const ENDED_WHILE_REACHABLE: &str = "ended_while_reachable";

pub(crate) const CODE_WINDOW_CLOSED: &str = "The code window closed before the speaker was paired.";

/// The apps whose song titles go to a speaker, by their
/// program or app name, lower case: music players. Browsers, video
/// players and every other app are left out, whatever they play.
pub const MUSIC_APPS: &[&str] = &[
    "spotify",
    "applemusic",
    "appleinc.applemusic",
    "itunes",
    "appleinc.itunes",
    "tidal",
    "deezer",
    "amazon music",
    "amazonmusic",
    "qobuz",
    "musicbee",
    "foobar2000",
    "aimp",
    "winamp",
    "plexamp",
    "microsoft.zunemusic",
];

/// Whether `app` (a program or app name, as Windows gives it) is one of
/// [`MUSIC_APPS`].
pub fn is_music_app(app: &str) -> bool {
    music_app(app).is_some()
}

/// The music app `app` belongs to. A Store app's ID (`AppleInc.AppleMusicWin_…`)
/// and its program's name (`AppleMusic.exe`) give the same answer, so that
/// a media session and the sound of its own program are one app.
fn music_app(app: &str) -> Option<&'static str> {
    let key = crate::platform::app_key(app);
    let package = key.split_once('!').and_then(|(family, _)| family.rsplit_once('_')).map(|(name, _)| name);
    let name = match package.unwrap_or(&key) {
        "spotifyab.spotifymusic" => "spotify",
        "appleinc.applemusicwin" | "appleinc.applemusic" | "apple music" => "applemusic",
        "appleinc.itunes" => "itunes",
        "amazon music" => "amazonmusic",
        other => other,
    };
    MUSIC_APPS.iter().copied().find(|&music| music == name)
}

/// One player, as song titles see it.
pub use crate::now_playing::Session as TitleSource;

/// The song title to show on the speaker: the title of a music app that
/// plays, while no other app's real sound plays on the app's output.
/// None otherwise: a paused or stopped player, a browser, a video player,
/// an app Windows doesn't name. Whether titles go at all (the switch, a
/// speaker that plays this PC's sound) is the caller's.
pub fn title_to_send(sources: &[TitleSource], sounding_apps: &[String]) -> Option<crate::now_playing::NowPlaying> {
    sources.iter().filter(|s| s.playing).find_map(|s| {
        let source = music_app(s.app.as_deref()?)?;
        if sounding_apps.is_empty() || sounding_apps.iter().any(|app| music_app(app) != Some(source)) {
            return None;
        }
        s.title.clone().filter(|t| !t.is_empty())
    })
}

/// Windows' current media session as a source of song titles.
pub fn title_sources() -> Vec<TitleSource> {
    crate::now_playing::current_session()
        .into_iter()
        .collect()
}

/// An AirPlay speaker's level from this PC is kept this long: within it,
/// it starts at that level again.
pub const LEVEL_KEPT_FOR: Duration = Duration::from_secs(3 * 60 * 60);
/// After [`LEVEL_KEPT_FOR`], a speaker starts at no more than this.
pub const LEVEL_LATER_AT_MOST: u8 = 30;

/// The level a speaker whose level can't be read (AirPlay) starts at:
/// the level last set from this PC (`level`, at `level_at`) if that was
/// within [`LEVEL_KEPT_FOR`] of `now`, later the lower of it and
/// [`LEVEL_LATER_AT_MOST`]; the first time
/// [`crate::engine::place::numbers::LEVEL_FIRST`]. Never above `limit`, the
/// speaker's *Maximum volume from this PC*. All times in seconds since
/// 1970.
pub fn start_level(level: Option<u8>, level_at: Option<u64>, now: u64, limit: Option<u8>) -> u8 {
    let lately = level_at.is_some_and(|at| now.saturating_sub(at) <= LEVEL_KEPT_FOR.as_secs());
    let level = match level {
        Some(l) if lately => l,
        Some(l) => l.min(LEVEL_LATER_AT_MOST),
        None => crate::engine::place::numbers::LEVEL_FIRST,
    };
    level.min(100).min(limit.unwrap_or(100))
}

/// Seconds since 1970.
fn unix_seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// What a connect a newer choice superseded ends with (never shown).
pub(crate) const SUPERSEDED: &str = "superseded by a newer choice";

/// How long an error stays in the GUI's banner (the usual toast time).
const ERROR_BANNER_TTL: Duration = Duration::from_secs(8);
/// Start of the notice shown when a speaker is picked mid-connect.
const STILL_CONNECTING_PREFIX: &str = "Still connecting to ";
/// How long the donation line waits after the app first played on a
/// speaker, in days.
const DONATION_FIRST_WAIT_DAYS: u64 = 14;

/// Transport-agnostic display info for the bound speaker (UPnP, AirPlay 1
/// or AirPlay 2), used by the GUI status banner and the tray label.
pub struct SelectedSpeaker {
    pub friendly_name: String,
    pub ip: IpAddr,
}

/// The phone's link and the scripts key were made for one port, and the
/// stream server listens on another now, so they were made again: what
/// Settings tells the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkMove {
    /// The port the old link and key named.
    pub old: u16,
    /// The port the server listens on now.
    pub new: u16,
    /// Why the server isn't on `old`, when it wanted it.
    pub refused: Option<crate::http_server::PortRefused>,
    /// The phone's link is new.
    pub phone: bool,
    /// The scripts key is new.
    pub scripts: bool,
    /// Whether the new port and credentials reached the settings file at startup.
    pub saved: bool,
}

/// Stable summary of the runtime config that the GUI / tray can render.
#[derive(Clone, Debug)]
pub struct AppConfig {
    /// `--advertise-ip`: given to every speaker and named in the web UI's
    /// link. Without it each speaker gets the address this PC uses to reach
    /// it (see [`App::local_ip_toward`]), and the link the address worked
    /// out when it is shown (see [`App::this_pc_address`]).
    pub advertise_ip: Option<IpAddr>,
    pub bind: SocketAddr,
    pub initial_buffer_ms: u32,
    pub silence_packets_threshold: u32,
    pub no_silence_injection: bool,
    pub no_discovery: bool,
    pub web_enabled: bool,
    /// This run has the app's window (and tray): `--headless` has neither.
    /// What the app says to do in its window, it says only where there is
    /// one.
    pub has_window: bool,
    /// Local IPv4 interface the SSDP scanner binds to (same iface the
    /// periodic discovery loop uses). Stored so the GUI's Rescan button
    /// can fire a one-shot scan on the same network.
    pub ssdp_iface: Option<Ipv4Addr>,
}

/// Snapshot of the speaker list + currently-active id. Cheap to compute
/// on demand; the GUI calls this on every repaint.
#[derive(Clone, Debug)]
pub struct SpeakerView {
    pub speakers: Vec<SpeakerInfo>,
    pub active_id: Option<String>,
}

/// Result of one update check, for the Help menu's status line.
#[derive(Clone, Debug)]
pub enum UpdateOutcome {
    UpToDate,
    Available(ReleaseInfo),
    /// No release tag baked into this exe → nothing to compare against.
    DevBuild,
    Failed(String),
}

/// The window's AirPlay password dialog, as it opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordDialog {
    /// The entry it was opened for.
    pub id: String,
    /// Its name, for the title.
    pub name: String,
    /// What is typed is used for one connection and never stored (the
    /// entry announced another speaker's identity when the dialog opened).
    pub one_session: bool,
}

enum TypedPassword {
    Once(String),
    Saved,
}

/// In-memory update-check state (the persistent part lives in `UserConfig`).
#[derive(Clone, Debug, Default)]
pub struct UpdateState {
    /// A check is in flight (Help menu shows "Checking…").
    pub checking: bool,
    /// A manual check explicitly reopened this skipped release in Settings.
    pub manual_offer: Option<String>,
    /// Outcome + unix time of the most recent check this run.
    pub last: Option<(UpdateOutcome, u64)>,
}

/// The app's side of updating in place.
struct UpdateHost(Arc<App>);

impl crate::update_install::Host for UpdateHost {
    fn current(&self) -> Option<semver::Version> {
        update_check::current_version()
    }

    /// The answer counts as a check: About and the banner show it.
    fn release_seen(&self, rel: &ReleaseInfo) {
        let Some(current) = update_check::current_version() else { return };
        let outcome = self.0.remember_release(rel, &current);
        self.0.update.lock().unwrap().last = Some((outcome, now_unix()));
    }

    fn closing_for_update(&self, on: bool) {
        self.0.set_closed_for_update(on);
    }

    fn in_front(&self) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::GetCurrentProcessId;
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
            let mut pid = 0;
            // SAFETY: the foreground window is borrowed, and pid is writable.
            unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid); pid == GetCurrentProcessId() }
        }
        #[cfg(not(windows))]
        { false }
    }

    fn quitting(&self) -> bool {
        self.0.is_shutting_down()
    }
}

pub(crate) struct SearchStatus {
    pub started: Instant,
    pub error: Option<String>,
    /// Windows joined a different network on a discovery adapter. Its IP
    /// address can stay the same, so the adapter monitor also checks this.
    network_changed: bool,
}

impl SearchStatus {
    fn restart(&mut self) -> Instant {
        self.started = Instant::now();
        self.error = None;
        self.started
    }
}

pub struct App {
    /// Resolved-at-startup configuration. Immutable after `new`.
    pub config: AppConfig,
    /// The port the stream server listens on: `config.bind`'s, or the one
    /// it took when that wasn't asked for and another program had it (see
    /// `http_server::start_http_server`).
    stream_port: std::sync::atomic::AtomicU16,
    /// Set when this start made a new phone link or scripts key because the
    /// port changed (see [`App::stream_server_started`]).
    link_move: Mutex<Option<LinkMove>>,

    // ---- Discovery + active session ----
    pub discovery: Option<Arc<DiscoveryState>>,
    pub airplay_discovery: Option<Arc<AirPlayDiscoveryState>>,
    /// What the password dialog supplied for the next connect to each
    /// receiver, with its number among the passwords typed in this run.
    typed_airplay_passwords: Mutex<std::collections::HashMap<String, (u64, TypedPassword)>>,
    /// How many passwords were typed in this run: the end of a connect
    /// forgets only what was typed before it began.
    typed_passwords: std::sync::atomic::AtomicU64,
    /// AirPlay receivers (by id) that asked for a password in this run,
    /// whether or not they announce one: picking them opens the password
    /// dialog, as for one that does.
    airplay_asked_password: Mutex<std::collections::HashSet<String>>,
    pub session: SharedSession,
    /// Remembered speaker id so Disable→Enable can rebind to the same one.
    pub last_speaker_id: Mutex<Option<String>>,

    // ---- Audio data plumbing ----
    pub hub: Arc<StreamHub>,
    pub vsync: Arc<VolumeSync>,
    speaker_control: SpeakerControl,
    /// Sets the Windows slider: (millibels, muted). Registered at startup
    /// when the driver is there.
    windows_volume: Arc<WindowsSlider>,

    // ---- Runtime atomics (audio hot path reads these every packet) ----
    /// What the driver last said about Windows' stream on our device:
    /// running, or stopped. Set by the driver-event consumer only; true at
    /// launch and while its events can't be read (unknown). For the status
    /// shown: the audio loop doesn't depend on it.
    pub stream_active: Arc<AtomicBool>,
    /// Why the audio thread can't read this PC's sound (the sound device
    /// was disabled, removed or updated), while it tries to open it again.
    sound_input_lost: Mutex<Option<String>>,
    /// User toggle. False ⇒ no session, audio goes into the void, and no
    /// device but this PC may pull `/stream.raw` (the stream gate holds
    /// this same flag).
    pub streaming_enabled: Arc<AtomicBool>,
    /// Phone and scripts access switches and their respective credentials.
    /// `--web` enables phone control for this run.
    pub web_access: Arc<WebAccess>,
    /// Each speaker's delay: what was removed or added, how it applies
    /// (see `delay`).
    pub delay: crate::delay::DelayEngine,
    pub rate_fudge_ppm: Arc<AtomicI32>,
    pub silence_pace_ms: Arc<AtomicU64>,
    pub latency_adjust_step_frames: Arc<AtomicU32>,
    /// Equalizer hand-off to the audio loop (designs built off-thread).
    pub eq: Arc<EqControl>,

    // ---- Stats (best-effort, advisory) ----
    pub packets_published_total: Arc<AtomicU64>,
    /// Of `packets_published_total`, the silence generated while Windows
    /// had no stream running.
    pub idle_silence_packets: Arc<AtomicU64>,
    /// When the audio loop last got a packet from Windows, and the last
    /// one that carried sound, in ms since `started_at` plus one
    /// (0 = never).
    source_packet_at_ms: AtomicU64,
    source_sound_at_ms: AtomicU64,
    pub started_at: Instant,
    /// Id of the bound session and when it came up (session uptime).
    session_started: Mutex<Option<(String, Instant)>>,
    /// The AirPlay session bound last and what of its evidence went into
    /// its speaker's record.
    airplay_evidence: Mutex<Option<BoundEvidence>>,
    /// Automatic reconnects since the user last picked a speaker.
    reconnects: AtomicU32,
    /// The last dropped / failed connection, with the counters as they
    /// were just before it. Kept until the next fault, across reconnects.
    last_fault: Mutex<Option<Fault>>,

    // ---- Lifecycle ----
    pub shutdown: Arc<AtomicBool>,
    /// Quit without waiting for the speaker (a second Ctrl+C).
    quit_now: AtomicBool,
    quit_hook_finished: AtomicBool,
    /// Run once when quitting begins (see [`App::on_quit`]).
    on_quit: OnceLock<Box<dyn Fn(crate::model::Surface) + Send + Sync>>,
    /// Update-check state; see `update_check` and [`App::spawn_update_checker`].
    pub update: Mutex<UpdateState>,
    /// *Update now* and *Install*: see `update_install`.
    pub update_install: crate::update_install::Pipeline,

    // ---- Rescan feedback ----
    /// True while a manual SSDP rescan thread is in flight. Cleared
    /// by the rescan thread on exit. Read by the GUI to show a
    /// spinner / "Scanning…" caption.
    pub rescan_in_flight: Arc<AtomicBool>,
    /// A request for every protocol can arrive during a Sonos topology scan.
    rescan_browsers: AtomicBool,
    /// Start of the current search and any failure of its requested rescan.
    pub(crate) search_status: Mutex<SearchStatus>,
    /// Unix-seconds timestamp of the last completed rescan; 0 if
    /// none has run yet. GUI uses this to flash a "Found N speakers"
    /// caption for a few seconds after completion.
    pub last_rescan_finished_unix: Arc<AtomicI64>,
    /// Speaker count at the moment the last rescan completed.
    pub last_rescan_count: Arc<AtomicUsize>,

    /// Persisted user preferences (last picked speaker, onboarding
    /// dismissal). Loaded from disk in `App::new` and saved back via
    /// `App::save_user_config` whenever it changes. Behind a Mutex
    /// because saves happen lazily from any thread (GUI click,
    /// auto-reconnect bg thread, ...).
    pub user_config: Arc<crate::user_config::SettingsCell>,
    pub(crate) delay_shortcuts: Mutex<std::sync::Weak<Mutex<crate::engine::place_driver::DelayShortcuts>>>,
    /// Whether settings saves reach `config.json` (shared with the settings).
    settings_health: crate::user_config::SaveHealth,
    /// What loading the settings found that the window says once, until
    /// dismissed.
    settings_notice: Mutex<Option<crate::user_config::LoadNotice>>,
    /// When a failed save was last tried again (see
    /// [`App::retry_settings_save_if_due`]).
    settings_retry_at: Mutex<Option<Instant>>,
    /// A retry's thread is running: no second one meanwhile.
    settings_retrying: Arc<AtomicBool>,

    /// Most recent user-facing error message and when it was recorded.
    /// Surfaced by the GUI as a transient inline banner for ~8 s, so a
    /// failed action is seen, not only written to the log file.
    last_error: Mutex<Option<(std::borrow::Cow<'static, str>, Instant)>>,

    /// Friendly name of the speaker a background connect is currently
    /// running for (None when idle). Session bring-up does seconds of
    /// blocking network I/O — pairing, SETUPs, fallbacks — so the GUI
    /// runs it on a worker thread and shows "Connecting…" off this.
    pub connecting: Mutex<Option<String>>,
    /// What an in-flight UPnP connect is doing, for the banner's second
    /// line (see [`ConnectStep::text`]); None for the usual line.
    connect_detail: Mutex<Option<String>>,

    /// Counts people's picks, including ones that fail. The engine checks
    /// this count as it handles a pending `--player` request, before
    /// starting its switch. That request does not itself advance the count.
    user_picks: AtomicU64,
    /// AirPlay speaker and monotonic deadline of the listener’s current Real time trial.
    pub(crate) realtime_recovery: Mutex<Option<(String, u64)>>,

    /// Where a `--player` wait stands (see [`App::connect_when_listed`]).
    player_wish: Mutex<Option<PlayerWish>>,

    /// The HTTP reader policy and the live speaker grants, including setup.
    pub stream_gate: Arc<StreamGate>,

    /// The one in-flight HomeKit PIN pairing ceremony, if any. Single
    /// source of truth for the whole ceremony lifecycle: reserving the
    /// slot IS the "only one ceremony at a time" lock, the `AwaitingPin`
    /// stage is what the GUI's modal mirrors, and any stage blocks
    /// re-selecting the same device (a second transient pair-setup would
    /// reset the accessory's single HAP pairing session mid-ceremony).
    /// Cleared by the ceremony's RAII guard on every exit path.
    pin_ceremony: Mutex<Option<PinCeremonyState>>,

    /// Sendspin players + the Music Assistant source (`sendspin_app`).
    pub(crate) sendspin: crate::sendspin_app::SendspinAppState,
    /// Receiver records built for manually added AirPlay speakers at their
    /// last connect (the probe result), keyed by id — so the PIN ceremony
    /// and other lookups by id find them without re-probing.
    manual_resolved: Mutex<std::collections::HashMap<String, AirPlayRenderer>>,

    /// Discovery's adapter state as last applied (see `discovery_net`):
    /// every adapter, one adapter, or paused because it is down.
    discovery_scope: Mutex<Resolved>,
    /// The machine's adapters as of the last network check, for the
    /// adapter selector (refreshed every couple of seconds off-thread).
    adapters_cache: Mutex<Vec<NetAdapter>>,
    /// The AirPlay mDNS browser, rebuilt when the chosen adapter changes
    /// (Sendspin's is in `sendspin`).
    mdns: Mutex<Option<MdnsController>>,
    /// Serialises scope changes (the monitor thread vs. a settings edit).
    scope_apply: Mutex<()>,
    /// Why AirPlay discovery couldn't start, if it couldn't.
    discovery_error: Mutex<Option<String>>,
    /// Where today's entry points (the window, the tray, the web API, the
    /// terminal prompt) send their commands once the engine runs.
    pub(crate) command_sink: OnceLock<CommandSink>,
    pub(crate) engine_port: OnceLock<std::sync::Weak<crate::model::PortCore>>,
    engine_connects: Mutex<EngineConnects>,
    engine_connect_ended: Condvar,
    /// The session whose speaker is being asked for its level as the
    /// session starts (0: none): until the answer is in, the speaker has
    /// no volume control to show.
    level_read: AtomicU64,
    /// The session the chime plays on and its next frame.
    test_sound: Mutex<Option<(u64, usize)>>,
    delay_check: Mutex<crate::delay::check::SessionCheck>,
    pub(crate) capture_tap: std::sync::OnceLock<crate::engine::place_driver::tap::Tap>,
    /// Reported devices, in the order they first asked.
    listeners: Mutex<Vec<ListeningRequest>>,
    hidden_listeners: Mutex<std::collections::HashSet<Peer>>,
    /// Devices let in by the person for this run.
    allowed: Mutex<Vec<(Peer, Grant)>>,
    push_grant: Mutex<Option<Grant>>,
    neighbour: fn(Peer) -> Option<String>,
    unsaved_revocations: Mutex<std::collections::BTreeMap<(String, Peer), Option<String>>>,
    /// Access closed in this run that the settings file still holds open,
    /// because saving failed: the next start would open it again.
    unsaved_closures: Mutex<std::collections::BTreeSet<Closing>>,
    /// A UPnP speaker's latest transport event, with the subscription it
    /// came on (none for one noted outside a NOTIFY), until the engine
    /// reads it.
    transport_change: Mutex<Option<(Option<String>, crate::gena::TransportChange)>>,
    /// The bound Sonos room's latest topology event, until the engine
    /// reads it.
    topology: Mutex<Option<Vec<crate::sonos::ZoneGroup>>>,
    /// What keeps the speaker list in step with the Sonos app between
    /// searches.
    topology_watch: Mutex<TopologyWatch>,
    /// What speakers said of themselves, until the engine reads it.
    pub signals: crate::engine::signals::SignalLog,
    /// The programs with real sound on the app's output at the latest sample.
    pub(crate) sounding_apps: Mutex<Vec<String>>,
    /// The speaker this PC played on last and when that ended: its
    /// announcement may still say it receives for a moment.
    last_ended: Mutex<Option<(String, Instant)>>,
    device_uses: Arc<DeviceUses>,
}

/// Takes a command for the engine (see [`App::set_command_sink`]); the
/// ticket brings its outcome.
pub type CommandSink = Box<dyn Fn(crate::model::Surface, crate::model::Command) -> crate::model::Ticket + Send + Sync>;

/// The most request notes remembered: any device on the network can ask.
const REFUSALS_KEPT: usize = 50;

/// Undo restores an explicit choice or the installation default, as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreviousChoice(Option<ListeningMode>);

/// A fetch that the app reported, attributed to the speaker connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningRequest {
    /// The speaker the app was connected to when the device asked.
    pub speaker: Option<String>,
    /// The number of that connection's session.
    pub session: u64,
    pub address: Peer,
    pub hidden: bool,
    pub playing: bool,
    previous_choice: Option<PreviousChoice>,
    pub stopped: bool,
    pub identity: crate::user_config::DeviceIdentity,
    /// Its name when discovery knows it, else its address.
    pub name: String,
    pub at: std::time::SystemTime,
}


/// The test sound: two notes, 0.3 s each, at -12 dBFS, faded in and out.
const TEST_SOUND_NOTES: [f32; 2] = [880.0, 1318.5];
const TEST_SOUND_NOTE_FRAMES: usize = WIRE_SAMPLE_RATE as usize * 3 / 10;
/// The chime's length in frames.
const CHIME_FRAMES: usize = TEST_SOUND_NOTE_FRAMES * TEST_SOUND_NOTES.len();

/// Where the stream server serves the test chime as a file of its own.
pub const CHIME_PATH: &str = "/chime.wav";

/// The chime's sample at frame `pos` (of [`CHIME_FRAMES`]).
fn chime_at(pos: usize) -> i16 {
    let note = pos / TEST_SOUND_NOTE_FRAMES;
    let at = pos % TEST_SOUND_NOTE_FRAMES;
    let fade = (TEST_SOUND_NOTE_FRAMES / 20) as f32;
    let envelope = (at as f32 / fade).min((TEST_SOUND_NOTE_FRAMES - at) as f32 / fade).min(1.0);
    let t = at as f32 / WIRE_SAMPLE_RATE as f32;
    ((std::f32::consts::TAU * TEST_SOUND_NOTES[note] * t).sin() * envelope * 0.25 * i16::MAX as f32) as i16
}

/// The chime, `channels` interleaved, with a fifth of a second of silence
/// before it (some speakers clip the very start of what they are given).
pub fn chime_pcm(channels: u16) -> Vec<i16> {
    let lead = WIRE_SAMPLE_RATE as usize / 5;
    let ch = channels.max(1) as usize;
    let mut out = vec![0i16; lead * ch];
    for pos in 0..CHIME_FRAMES {
        out.extend(std::iter::repeat(chime_at(pos)).take(ch));
    }
    out
}

/// DIDL-Lite for the chime's file.
fn chime_didl(uri: &str) -> String {
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"chime\" parentID=\"0\" restricted=\"1\"><dc:title>{PRODUCT_NAME}</dc:title>\
         <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
         <res protocolInfo=\"http-get:*:audio/wav:*\">{}</res></item></DIDL-Lite>",
        upnp_xml_escape(uri)
    )
}

/// `s` with XML's special characters escaped.
fn upnp_xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The engine's connects by speaker id: the number of the latest, and how
/// it ended once it has (`Err` with the words to show).
#[derive(Default)]
pub(crate) struct EngineConnects {
    by_id: std::collections::HashMap<String, (u64, Option<Result<(), String>>)>,
}

/// The place an id names: a speaker's, or the API's name for This PC.
pub(crate) fn place_of(id: &str) -> crate::model::Place {
    if id == crate::sendspin_app::MA_OUTPUT_ID {
        crate::model::Place::MusicAssistant
    } else if id == crate::model::phone::THIS_PC_ID {
        crate::model::Place::ThisPc
    } else {
        crate::model::Place::Speaker(crate::model::SpeakerId::new(id))
    }
}

/// Discovery-network state for the settings UI.
#[derive(Clone, Debug)]
pub struct DiscoveryNetStatus {
    pub scope: Resolved,
    /// The saved choice (`None` = every adapter).
    pub selected: Option<SavedAdapter>,
    /// Set when `--advertise-ip` / `--bind` pins SSDP to one address; the
    /// adapter choice is then ignored.
    pub pinned: Option<Ipv4Addr>,
    /// AirPlay or Sendspin discovery failed to start (one line each).
    pub error: Option<String>,
}

/// Take a session under the session lock and remember which speaker the connect let go.
fn take_for_connect(slot: &mut Option<ActiveSession>, number: u64, job: Option<&crate::engine::cancel::Binding>) -> Option<ActiveSession> {
    let session = slot.take()?;
    if let Some(job) = job {
        let taken = (session.stable_id(), number);
        let mut released = job.released.lock().unwrap();
        if !released.contains(&taken) { released.push(taken); }
    }
    Some(session)
}

/// A PIN pairing ceremony in flight (see [`App::begin_pin_pairing`]).
struct PinCeremonyState {
    /// Stable id of the receiver being paired.
    id: String,
    /// Friendly name, for the modal + toasts.
    name: String,
    stage: PinStage,
    job: Option<Arc<crate::engine::cancel::Binding>>,
    /// The person cancelled the dialog.
    cancelled: Arc<AtomicBool>,
    /// What the last code, or the last ask for a new one, came to.
    code_try: Option<CodeTry>,
}

impl PinCeremonyState {
    fn ended(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.job.as_ref().is_some_and(|j| j.cancelled.load(Ordering::Acquire))
    }
}

/// What became of the last code typed for a pairing, or of the last ask
/// for a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeTry {
    /// The code didn't work; the app asked the device to show a new one,
    /// and `shown`: it accepted.
    Wrong { shown: bool },
    /// The person asked for a new code; `shown`: the device accepted.
    NewCode { shown: bool },
}

/// What the person gave a pairing waiting for its code.
enum PinAnswer {
    Code(String),
    /// Ask the device for a new code.
    NewCode,
    Cancel,
}

enum PinStage {
    /// Connecting + /pair-pin-start — the receiver isn't showing a PIN yet.
    Starting,
    /// The ceremony waits here even if the code expired or the TV failed to show it.
    AwaitingPin { answers: crossbeam_channel::Sender<PinAnswer>, expires: Instant },
    /// PIN received — pair-setup M1–M6 is running.
    Pairing,
}

/// Result of one AirPlay bring-up attempt (one entry from
/// `airplay_attempts`). `NeedsPin` is distinguished from a generic failure
/// so `start_airplay_from` can surface the PIN requirement only after every
/// path — including the fallback legacy RAOP that most Apple TVs also
/// expose — has failed.
#[derive(Debug)]
enum AttemptError {
    /// Only the one-time PIN ceremony can get this receiver going.
    NeedsPin(PinReason),
    /// Any other failure — the message is already user-facing.
    Other(String),
}

/// Why a receiver needs the PIN ceremony — what the user is told. In none
/// of these cases is the stored pairing deleted: a successful ceremony
/// replaces it, and the user can forget it.
#[derive(Debug, Clone, PartialEq)]
enum PinReason {
    /// It asks for PIN pairing (an AP2 470) and has no stored pairing.
    Required,
    /// Its stored pairing in the config can't be parsed; nothing was sent.
    Damaged(String),
    /// Something answered at `addr` but didn't prove it is the paired
    /// device: another device there, an impostor, or the device reset.
    NotProven { addr: IpAddr, detail: String },
    /// It proved it is the paired device, then refused this PC's pairing
    /// (e.g. removed on the device or in the Home app, or a reset).
    Refused,
}

/// How much of a receiver's answer a message in the window shows. The
/// answer can run to a MiB (an error body is dumped whole); `pair_member`
/// logs it in full.
const RECEIVER_DETAIL_CHARS: usize = 200;

/// `s` cut to at most `max` characters, with "…" when cut.
fn clip_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

/// Map a failed AirPlay 2 bring-up to the attempt's outcome. Kept free of
/// side effects: whatever the receiver answered, the stored pairing stays.
fn ap2_attempt_error(e: Ap2StartError, addr: IpAddr) -> AttemptError {
    match e {
        // 470 with no stored keys: typed, so the select surfaces the
        // PIN requirement only after the RAOP fallback has also failed.
        Ap2StartError::NeedsPin => AttemptError::NeedsPin(PinReason::Required),
        Ap2StartError::PairingNotProven(e) => AttemptError::NeedsPin(PinReason::NotProven {
            addr,
            detail: clip_chars(&format!("{:#}", e), RECEIVER_DETAIL_CHARS),
        }),
        Ap2StartError::PairingRefused(_) => AttemptError::NeedsPin(PinReason::Refused),
        Ap2StartError::Other(e) => AttemptError::Other(format!("{:#}", e)),
    }
}

/// What to tell the user when `name` needs the PIN ceremony, by `reason`.
/// `interactive`: the ceremony is starting now (a click in the window);
/// otherwise the message says where to start it.
fn pin_pairing_message(name: &str, reason: &PinReason, interactive: bool) -> String {
    let why = match reason {
        PinReason::Required => {
            return if interactive {
                format!("{} needs one-time pairing — enter the PIN shown on its screen.", name)
            } else {
                format!(
                    "{} needs one-time PIN pairing — open the {} window and click it in the speaker \
                     list to pair.",
                    name, PRODUCT_NAME
                )
            };
        }
        PinReason::Damaged(detail) => {
            format!("The stored pairing with {} is damaged and can't be used ({}).", name, detail)
        }
        PinReason::NotProven { addr, detail } => format!(
            "Couldn't verify {name}: the device at {addr} answered but didn't prove it is the {name} \
             paired with this PC ({detail}). Another device may have its address, or {name} was \
             reset. The stored pairing is kept."
        ),
        PinReason::Refused => format!(
            "{name} no longer accepts this PC's pairing — it may have been removed on {name} or in \
             the Home app, or {name} was reset."
        ),
    };
    let next = match (reason, interactive) {
        (PinReason::NotProven { .. }, true) => {
            format!("If {} shows a PIN, enter it to pair again; if not, cancel.", name)
        }
        (PinReason::NotProven { .. }, false) => format!(
            "If {} was reset, open the {} window and click it in the speaker list to pair again.",
            name, PRODUCT_NAME
        ),
        (_, true) => "To pair again, enter the PIN shown on its screen.".to_string(),
        (_, false) => format!(
            "To pair again, open the {} window and click it in the speaker list.",
            PRODUCT_NAME
        ),
    };
    format!("{} {}", why, next)
}

/// The sentence to add where PIN pairing with `name` couldn't start, failed
/// or may show no PIN while this PC has a stored pairing with it
/// (`has_pairing`); empty without one. A device that stopped asking for
/// verification may refuse PIN pairing too, and a device with a stored
/// pairing is never tried without it, so forgetting the pairing is then
/// the only way to connect.
fn forget_pairing_hint(name: &str, has_pairing: bool) -> String {
    if !has_pairing {
        return String::new();
    }
    format!(
        " If {name} no longer asks for device verification, forget its pairing to connect without a \
         PIN: ⚙ next to it in the speaker list → Forget pairing."
    )
}

/// Failure of a whole [`App::start_airplay_from`] select: either "this device
/// needs a one-time PIN ceremony" (typed, so the caller decides per its
/// interactivity whether to launch one) or a plain message. Flows through
/// the return path — no side-channel state — so every caller, including
/// the synchronous web-API / tray / launch paths, sees the truth.
enum SelectFailure {
    NeedsPin {
        id: String,
        name: String,
        reason: PinReason,
        /// The other attempted paths' failures, pre-joined (may be empty).
        details: String,
    },
    Msg(String),
}

fn check_job() -> Result<(), String> {
    if crate::engine::cancel::cancelled() { Err(SUPERSEDED.into()) } else { Ok(()) }
}

fn chime_airplay<T>(
    in_window: bool,
    mut connect: impl FnMut() -> Result<T, SelectFailure>,
    pair: impl FnOnce(String, String) -> Result<(), String>,
) -> Result<T, String> {
    check_job()?;
    let mut result = connect();
    if in_window {
        if let Err(SelectFailure::NeedsPin { id, name, .. }) = result {
            check_job()?;
            pair(id, name)?;
            check_job()?;
            result = connect();
        }
    }
    result.map_err(|e| match e {
        SelectFailure::Msg(m) => m,
        SelectFailure::NeedsPin { name, .. } => format!("{name} needs its code"),
    })
}

/// Addresses checked on the connecting worker before it takes the session
/// lock. Revocations are checked again when the session actually binds.
struct SessionListeners {
    ways: Vec<String>,
    peers: Vec<IpAddr>,
    allowed: Vec<Peer>,
}

#[derive(Default)]
struct DeviceUses {
    devices: Mutex<Vec<Arc<SessionDevice>>>,
    ended: Condvar,
}

impl DeviceUses {
    fn register(self: &Arc<Self>, devices: &mut Vec<Arc<SessionDevice>>, device: SessionDevice) -> DeviceUse {
        let device = Arc::new(device);
        devices.push(device.clone());
        DeviceUse { uses: self.clone(), device }
    }
}

struct SessionDevice {
    id: String,
    speaker: Option<crate::model::SpeakerId>,
    renderer: Option<Renderer>,
}

/// Held from before a connect starts playback until it binds or finishes stopping,
/// and from taking a bound session until its teardown ends.
struct DeviceUse {
    uses: Arc<DeviceUses>,
    device: Arc<SessionDevice>,
}

impl Drop for DeviceUse {
    fn drop(&mut self) {
        self.uses.devices.lock().unwrap().retain(|d| !Arc::ptr_eq(d, &self.device));
        self.uses.ended.notify_all();
    }
}

pub(crate) struct ReleasingSession {
    session: ActiveSession,
    device: DeviceUse,
}

impl ReleasingSession {
    pub(crate) fn stop(self) {
        self.session.stop();
    }
}

/// Clears this ceremony's prompt when it ends, including when its thread fails to start.
struct CeremonyGuard(Arc<App>, Arc<AtomicBool>);

impl Drop for CeremonyGuard {
    fn drop(&mut self) {
        self.0.pin_ceremony.lock().unwrap().take_if(|s| Arc::ptr_eq(&s.cancelled, &self.1));
    }
}

impl App {
    /// The song title to show on a speaker now (see [`title_to_send`]):
    /// from Windows' current media session, when it is a music app's and
    /// plays, and no other app's sound plays too.
    pub fn title_now(&self) -> Option<crate::now_playing::NowPlaying> {
        title_to_send(&title_sources(), &self.sounding_apps.lock().unwrap())
    }

    /// Metadata workers can outlive a switch or start before their speaker
    /// is bound. Check its identity after reading Windows' media session.
    pub(crate) fn title_now_for(&self, id: &str) -> Option<crate::now_playing::NowPlaying> {
        let track = self.title_now()?;
        let bound = self.session.try_lock().ok()?;
        bound.as_ref().filter(|s| s.stable_id() == id).map(|_| track)
    }

    /// The app with the settings saved in `config.json`.
    pub fn new(
        config: AppConfig,
        discovery: Option<Arc<DiscoveryState>>,
        airplay_discovery: Option<Arc<AirPlayDiscoveryState>>,
    ) -> Arc<Self> {
        Self::with_settings(config, UserConfig::load(), discovery, airplay_discovery)
    }

    /// An app for tests: no discovery, and default settings that save
    /// nowhere (never the developer's own `config.json`).
    #[cfg(test)]
    pub(crate) fn for_tests() -> Arc<Self> {
        Self::with_settings(Self::test_config(), UserConfig::in_memory(), None, None)
    }

    /// The configuration [`App::for_tests`] runs with.
    #[cfg(test)]
    pub(crate) fn test_config() -> AppConfig {
        AppConfig {
            advertise_ip: Some("192.168.1.10".parse().unwrap()),
            bind: "0.0.0.0:8080".parse().unwrap(),
            initial_buffer_ms: 0,
            silence_packets_threshold: 0,
            no_silence_injection: false,
            no_discovery: true,
            web_enabled: false,
            has_window: false,
            ssdp_iface: None,
        }
    }

    /// The app with `user_config` as its settings.
    pub(crate) fn with_settings(
        config: AppConfig,
        user_config: UserConfig,
        discovery: Option<Arc<DiscoveryState>>,
        airplay_discovery: Option<Arc<AirPlayDiscoveryState>>,
    ) -> Arc<Self> {
        Self::with_neighbour(config, user_config, discovery, airplay_discovery, crate::platform::neighbour::hardware_address)
    }

    fn with_neighbour(config: AppConfig, user_config: UserConfig, discovery: Option<Arc<DiscoveryState>>,
        airplay_discovery: Option<Arc<AirPlayDiscoveryState>>, neighbour: fn(Peer) -> Option<String>) -> Arc<Self> {
        let web_initial = config.web_enabled || user_config.phone_enabled;
        let access = WebAccess::new();
        if user_config.scripts_enabled {
            access.set_scripts_key(user_config.scripts_key.as_deref().and_then(WebSecret::parse));
        }
        // Settings from earlier versions, once: the extra delay they gave
        // every Sendspin speaker becomes each paired speaker's own (see
        // `delay::upgrade`), and the Music Assistant input, which ran only
        // while Sendspin was on as well, stays on only if Sendspin was.
        let mut user_config = user_config;
        // Pairs seen before: one whose other HomePod is away is still a pair.
        if let Some(airplay) = airplay_discovery.as_ref() {
            airplay.remember_pairs(&user_config.homepod_pairs);
        }
        let delays_moved = user_config.upgrade_delays();
        let input_turned_off = user_config.sendspin.upgrade_source_switch();
        if delays_moved || input_turned_off {
            user_config.save();
        }
        // Seed last_speaker_id from the settings so that, even before any user
        // action, code that asks "what was the last speaker?" gets the
        // persisted answer.
        let last_speaker_id = Mutex::new(user_config.last_speaker_id.clone());
        let ma_level = user_config.ma_level.unwrap_or(100).min(100);
        let eq = EqControl::new(WIRE_SAMPLE_RATE);
        if user_config.equalizer.enabled {
            eq.request(user_config.equalizer.clone());
        }
        let session: SharedSession = Arc::new(Mutex::new(None));
        let vsync = Arc::new(VolumeSync::new());
        let windows_volume = Arc::new(WindowsSlider::default());
        let speaker_control = SpeakerControl::new(session.clone(), vsync.clone(), Arc::clone(&windows_volume));
        // One flag for "streaming enabled", read by the stream gate as it is.
        let streaming_enabled = Arc::new(AtomicBool::new(true));
        // Check this PC's addresses as they are when someone asks for sound.
        let stream_gate =
            StreamGate::new(user_config.listening_mode(), streaming_enabled.clone(), is_local_address);
        stream_gate.set_blocked(user_config.blocked_devices.iter().map(|d| d.address));
        let catch_up_step = Arc::new(AtomicU32::new(4));
        let app = Arc::new(Self {
            stream_port: std::sync::atomic::AtomicU16::new(config.bind.port()),
            link_move: Mutex::new(None),
            config,
            discovery,
            airplay_discovery,
            typed_airplay_passwords: Mutex::new(std::collections::HashMap::new()),
            typed_passwords: std::sync::atomic::AtomicU64::new(0),
            airplay_asked_password: Mutex::new(std::collections::HashSet::new()),
            session,
            last_speaker_id,
            hub: StreamHub::new(),
            vsync,
            speaker_control,
            windows_volume,
            stream_active: Arc::new(AtomicBool::new(true)),
            sound_input_lost: Mutex::new(None),
            streaming_enabled,
            web_access: access,
            delay: crate::delay::DelayEngine::new(catch_up_step.clone(), &user_config),
            rate_fudge_ppm: Arc::new(AtomicI32::new(0)),
            silence_pace_ms: Arc::new(AtomicU64::new(10)),
            latency_adjust_step_frames: catch_up_step,
            eq,
            packets_published_total: Arc::new(AtomicU64::new(0)),
            idle_silence_packets: Arc::new(AtomicU64::new(0)),
            source_packet_at_ms: AtomicU64::new(0),
            source_sound_at_ms: AtomicU64::new(0),
            started_at: Instant::now(),
            session_started: Mutex::new(None),
            airplay_evidence: Mutex::new(None),
            reconnects: AtomicU32::new(0),
            last_fault: Mutex::new(None),
            shutdown: Arc::new(AtomicBool::new(false)),
            quit_now: AtomicBool::new(false),
            quit_hook_finished: AtomicBool::new(false),
            on_quit: OnceLock::new(),
            update: Mutex::new(UpdateState::default()),
            update_install: crate::update_install::Pipeline::new(crate::update_install::Parts::this_pc()),
            rescan_in_flight: Arc::new(AtomicBool::new(false)),
            rescan_browsers: AtomicBool::new(false),
            search_status: Mutex::new(SearchStatus { started: Instant::now(), error: None, network_changed: false }),
            last_rescan_finished_unix: Arc::new(AtomicI64::new(0)),
            last_rescan_count: Arc::new(AtomicUsize::new(0)),
            stream_gate,
            settings_health: user_config.save_health(),
            settings_notice: Mutex::new(Some(user_config.load_notice().clone()).filter(|n| !n.is_empty())),
            settings_retry_at: Mutex::new(None),
            settings_retrying: Arc::new(AtomicBool::new(false)),
            user_config: Arc::new(crate::user_config::SettingsCell::new(user_config)),
            delay_shortcuts: Mutex::default(),
            last_error: Mutex::new(None),
            connecting: Mutex::new(None),
            connect_detail: Mutex::new(None),
            user_picks: AtomicU64::new(0),
            realtime_recovery: Mutex::new(None),
            player_wish: Mutex::new(None),
            pin_ceremony: Mutex::new(None),
            sendspin: crate::sendspin_app::SendspinAppState {
                ma_level: Arc::new(std::sync::atomic::AtomicU8::new(ma_level)),
                ..Default::default()
            },
            manual_resolved: Mutex::new(std::collections::HashMap::new()),
            discovery_scope: Mutex::new(Resolved::All),
            adapters_cache: Mutex::new(Vec::new()),
            mdns: Mutex::new(None),
            scope_apply: Mutex::new(()),
            discovery_error: Mutex::new(None),
            command_sink: OnceLock::new(),
            engine_port: OnceLock::new(),
            engine_connects: Mutex::new(EngineConnects::default()),
            engine_connect_ended: Condvar::new(),
            level_read: AtomicU64::new(0),
            test_sound: Mutex::new(None),
            delay_check: Mutex::default(),
            capture_tap: Default::default(),
            listeners: Mutex::new(Vec::new()),
            hidden_listeners: Mutex::default(),
            allowed: Mutex::new(Vec::new()),
            push_grant: Mutex::new(None),
            neighbour,
            unsaved_revocations: Mutex::new(Default::default()),
            unsaved_closures: Mutex::new(Default::default()),
            transport_change: Mutex::new(None),
            topology: Mutex::new(None),
            topology_watch: Mutex::default(),
            signals: Default::default(),
            sounding_apps: Mutex::default(),
            last_ended: Mutex::new(None),
            device_uses: Arc::default(),
        });
        if web_initial {
            if let Err(e) = app.set_web_ui_enabled(true) {
                app.record_error(format!("Couldn't turn the web UI on: {}", e));
            }
        }
        app.delay_watch_cut_outs();
        app.delay.catch_up().set_at_once(app.user_config.lock().unwrap().delay_at_once);
        app
    }

    /// Record a user-facing error. Logs it AND stashes it for the GUI
    /// to surface as a transient inline banner. Callers should use
    /// short, plain-language messages — the GUI shows them verbatim.
    pub fn record_error(&self, msg: impl Into<String>) {
        self.store_error(std::borrow::Cow::Owned(msg.into()));
    }

    /// A fixed app sentence contains no fields from a device or the PC.
    pub(crate) fn record_fixed_error(&self, msg: &'static str) {
        self.store_error(std::borrow::Cow::Borrowed(msg));
    }

    fn store_error(&self, msg: std::borrow::Cow<'static, str>) {
        warn!("{}", msg);
        *self.last_error.lock().unwrap() = Some((msg, Instant::now()));
    }

    /// Returns the current error message if one was recorded within
    /// the last 8 s, else None. The 8-s window is the standard toast
    /// duration; longer would feel sticky.
    pub fn current_error(&self) -> Option<String> {
        let le = self.last_error.lock().unwrap();
        match le.as_ref() {
            Some((msg, when)) if when.elapsed() < ERROR_BANNER_TTL => Some(msg.to_string()),
            _ => None,
        }
    }

    /// Clear the current error (user dismissed the banner).
    pub fn dismiss_error(&self) {
        *self.last_error.lock().unwrap() = None;
    }

    /// What the window says about the settings: why they can't be saved,
    /// for as long as that lasts, and what loading them found, until
    /// dismissed.
    pub fn settings_attention(&self) -> (Option<String>, Option<String>) {
        let problem = self.settings_health.problem().map(|p| p.describe());
        let notice = self.settings_notice.lock().unwrap().clone();
        // Speakers by the names the app has for them now (discovery may
        // find one a moment after the start).
        (problem, notice.and_then(|n| n.describe(&|id| self.speaker_name(id))))
    }

    pub(crate) fn panel_settings_attention(&self, lang: crate::model::text::Lang) -> (Option<crate::model::facts::SettingsNotice>, Option<crate::model::facts::SettingsNotice>) {
        use crate::model::{facts::SettingsNotice, Open};
        let save = self.settings_health.problem().map(|p| p.panel_notice(lang));
        let load = self.settings_notice.lock().unwrap().clone().and_then(|n| {
            Some(SettingsNotice {
                text: n.panel_text(lang, &|id| self.speaker_name(id))?,
                open: (n.reset_kept_as.is_some() || n.unusable_kept_as.is_some()).then_some(Open::ShowSettingsCopy),
            })
        });
        (save, load)
    }

    /// While the last save failed (not while the file is left alone on
    /// purpose), save again if the last try was [`SETTINGS_RETRY`] ago or
    /// more, so a passing fault (a virus scanner holding the file, a share
    /// that was offline) heals by itself and the window's strip goes. The
    /// window calls this while it is open; without one, every later change
    /// saves anyway. The save runs on a thread of its own, so the window
    /// never waits for the disk (nor for the brief retries of a refused
    /// rename); its handle, when one was started.
    pub fn retry_settings_save_if_due(self: &Arc<Self>, now: Instant) -> Option<std::thread::JoinHandle<()>> {
        if !matches!(self.settings_health.problem(), Some(crate::user_config::SaveProblem::Failed { .. })) {
            return None;
        }
        {
            let mut last = self.settings_retry_at.lock().unwrap();
            if last.is_some_and(|t| now.saturating_duration_since(t) < SETTINGS_RETRY) {
                return None;
            }
            if self.settings_retrying.swap(true, Ordering::SeqCst) {
                return None;
            }
            *last = Some(now);
        }
        let app = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("settings-retry".into()).spawn(move || {
            app.user_config.lock().unwrap().save();
            app.settings_retrying.store(false, Ordering::SeqCst);
        });
        match spawned {
            Ok(handle) => Some(handle),
            Err(e) => {
                debug!("settings: couldn't start the retry ({e}); the next change saves");
                self.settings_retrying.store(false, Ordering::SeqCst);
                None
            }
        }
    }

    /// Whether settings saves aren't reaching `config.json` now (the last
    /// one failed, or the file is left alone this run).
    pub(crate) fn settings_unsaved(&self) -> bool {
        self.settings_health.problem().is_some()
    }

    /// The person dismissed what loading the settings found.
    pub fn dismiss_settings_notice(&self) {
        *self.settings_notice.lock().unwrap() = None;
    }

    /// Drop a "Still connecting to …" notice once that connect has ended:
    /// it no longer says anything true.
    fn clear_connecting_notice(&self) {
        let mut le = self.last_error.lock().unwrap();
        if le.as_ref().is_some_and(|(m, _)| m.starts_with(STILL_CONNECTING_PREFIX)) {
            *le = None;
        }
    }

    /// Mark the onboarding card as dismissed and persist immediately.
    pub fn dismiss_onboarding(&self) {
        let mut uc = self.user_config.lock().unwrap();
        if !uc.onboarding_dismissed {
            uc.onboarding_dismissed = true;
            uc.save();
        }
    }

    /// Two weeks from first playback, then one month between appearances.
    pub fn should_show_donation_prompt(&self) -> bool {
        let mut uc = self.user_config.lock().unwrap();
        if uc.donation_dismissed { return false; }
        let uc = &mut *uc;
        let Some(until) = uc.donation_prompt_hidden_until.as_mut() else { return false };
        let changed = crate::user_config::ReminderWait::advance(
            &mut uc.donation_wait, until, now_unix(), uptime_secs(), 365 * 86400);
        let due = *until == 0;
        if changed { uc.save(); }
        due
    }

    pub(crate) fn start_donation_wait(uc: &mut crate::user_config::UserConfig, wall: u64) -> bool {
        if uc.donation_dismissed || uc.donation_prompt_hidden_until.is_some() {
            return false;
        }
        Self::set_donation_wait(uc, DONATION_FIRST_WAIT_DAYS, wall);
        true
    }

    fn set_donation_wait(uc: &mut crate::user_config::UserConfig, days: u64, wall: u64) {
        let seconds = days * 86400;
        uc.donation_prompt_hidden_until = Some(wall.saturating_add(seconds));
        uc.donation_wait = Some(crate::user_config::ReminderWait { seconds, uptime: uptime_secs() });
    }

    pub fn snooze_donation_prompt(&self, days: u64) {
        let mut uc = self.user_config.lock().unwrap();
        Self::set_donation_wait(&mut uc, days, now_unix());
        uc.save();
    }

    pub fn dismiss_donation_prompt(&self) {
        let mut uc = self.user_config.lock().unwrap();
        uc.donation_dismissed = true;
        uc.save();
    }

    // ---- Update check ----------------------------------------------------

    pub fn is_check_for_updates(&self) -> bool {
        self.user_config.lock().unwrap().check_for_updates
    }

    pub fn set_check_for_updates(&self, on: bool) {
        let mut uc = self.user_config.lock().unwrap();
        if uc.check_for_updates != on {
            uc.check_for_updates = on;
            uc.save();
        }
    }

    pub fn update_state(&self) -> UpdateState {
        self.update.lock().unwrap().clone()
    }

    /// The newer release on offer, if any: newer than this version and not
    /// skipped. Works off the cached last result so it is correct from the
    /// first frame. Hiding the panel's line about it doesn't hide it here.
    pub fn update_banner(&self) -> Option<ReleaseInfo> {
        let current = update_check::current_version()?;
        let uc = self.user_config.lock().unwrap();
        let tag = uc.update_latest_tag.as_deref()?;
        let version = update_check::banner_candidate(
            &current,
            tag,
            uc.update_skipped_tag.as_deref(),
            None,
            now_unix(),
        )?;
        Some(ReleaseInfo {
            tag: tag.to_string(),
            version,
            url: uc
                .update_latest_url
                .clone()
                .unwrap_or_else(|| update_check::RELEASES_PAGE.to_string()),
            installer: None,
        })
    }

    /// Keep this release off the panel. A manual check can offer it in Settings.
    pub fn skip_update(&self, tag: &str) {
        {
            let mut uc = self.user_config.lock().unwrap();
            uc.update_skipped_tag = Some(tag.to_string());
            uc.save();
        }
        self.update.lock().unwrap().manual_offer = None;
        self.update_install.clear_stop();
    }

    pub(crate) fn skipped_version(&self, tag: &str) -> bool {
        self.user_config.lock().unwrap().update_skipped_tag.as_deref()
            .is_some_and(|skip| update_check::same_version(skip, tag))
    }

    /// The version *Update now* offers now, as people read it.
    pub fn offered_update(&self) -> Option<String> {
        self.settings_update_release().map(|r| update_check::shown_version(&r.tag))
    }

    pub(crate) fn settings_update_release(&self) -> Option<ReleaseInfo> {
        let state = self.update_state();
        if let Some((UpdateOutcome::Available(release), _)) = state.last {
            if !self.skipped_version(&release.tag) || state.manual_offer.as_deref()
                .is_some_and(|tag| update_check::same_version(tag, &release.tag)) {
                return Some(release);
            }
        }
        self.update_banner()
    }

    /// Whether *Update now* installs here (see `update_install`).
    pub fn installs_here(&self) -> bool {
        self.update_install.installs_here()
    }

    /// *Update now*: download Setup and have it checked. `false` when this
    /// app doesn't update in place, or a try is under way.
    pub fn update_now(self: &Arc<Self>, displayed: Option<String>) -> bool {
        let current = self.offered_update();
        if displayed.as_deref().is_some_and(|v| self.skipped_version(v)
            && !current.as_deref().is_some_and(|tag| update_check::same_version(v, tag))) {
            return false;
        }
        let wanted = displayed.or(current);
        if wanted.is_none() {
            let cached = self.user_config.lock().unwrap().update_latest_tag.clone();
            if cached.is_some_and(|tag| self.skipped_version(&tag)) { return false; }
        }
        self.update_install.update_now(Arc::new(UpdateHost(self.clone())), wanted)
    }

    /// *Install*: start the checked Setup.
    pub fn install_update(self: &Arc<Self>) {
        self.update_install.install(Arc::new(UpdateHost(self.clone())));
    }

    /// *Cancel* beside the download or the checked Setup.
    pub fn cancel_update(&self) {
        self.update_install.cancel();
    }

    /// Note, before Setup starts, that it is to close the app for an
    /// update, so that the next start is one after an update (the engine
    /// reads the note, which its `Release` command writes too); withdraw it
    /// when Setup ended and the app still runs. Written at once: Setup may
    /// end the app without warning.
    fn set_closed_for_update(&self, on: bool) {
        let mut cfg = self.user_config.lock().unwrap();
        cfg.closed_for_update = on;
        if let Err(e) = cfg.try_save() {
            warn!("update: couldn't save that the app closes for an update: {e}");
        }
    }

    /// Keep GitHub's answer about the newest release: the banner's cache and
    /// the check's outcome.
    fn remember_release(&self, rel: &ReleaseInfo, current: &semver::Version) -> UpdateOutcome {
        let now = now_unix();
        {
            let mut uc = self.user_config.lock().unwrap();
            uc.update_last_check_unix = Some(now);
            uc.update_latest_tag = Some(rel.tag.clone());
            uc.update_latest_url = Some(rel.url.clone());
            uc.save();
        }
        if update_check::is_newer(&rel.version, current) {
            log::info!("update available: {} (this is v{}) — {}", rel.tag, crate::display_version(), rel.url);
            UpdateOutcome::Available(rel.clone())
        } else {
            log::info!("update check: v{} is the latest release", crate::display_version());
            UpdateOutcome::UpToDate
        }
    }

    pub fn snooze_update_banner(&self, version: &str) {
        let mut uc = self.user_config.lock().unwrap();
        let seconds = 7 * 86400;
        uc.update_banner_hidden_until = Some(now_unix().saturating_add(seconds));
        uc.update_banner_hidden_tag = Some(version.to_owned());
        uc.update_banner_wait = Some(crate::user_config::ReminderWait { seconds, uptime: uptime_secs() });
        uc.save();
    }

    fn update_line_hidden(uc: &mut UserConfig, version: &str, wall: u64, uptime: u64) -> bool {
        if !uc.update_banner_hidden_tag.as_deref().is_some_and(|tag| update_check::same_version(tag, version)) {
            return false;
        }
        let Some(until) = uc.update_banner_hidden_until.as_mut() else { return false };
        let changed = crate::user_config::ReminderWait::advance(
            &mut uc.update_banner_wait, until, wall, uptime, 7 * 86400);
        let hidden = *until != 0;
        if changed { uc.save(); }
        hidden
    }

    /// The newer version for the panel's line: on offer, while the update
    /// checks are on and its line isn't hidden.
    pub fn update_offer(&self) -> Option<crate::model::facts::UpdateOffer> {
        if !self.is_check_for_updates() {
            return None;
        }
        let release = self.update_banner()?;
        let hidden = {
            let mut uc = self.user_config.lock().unwrap();
            Self::update_line_hidden(&mut uc, &release.tag, now_unix(), uptime_secs())
        };
        let (progress, stopped) = self.update_install.view();
        (!hidden).then(|| crate::model::facts::UpdateOffer {
            progress, stopped,
            version: update_check::shown_version(&release.tag),
            installs_here: self.installs_here(),
        })
    }

    /// The version the app was updated to, until the panel's line about it
    /// is closed or its release notes opened.
    pub fn updated_to(&self) -> Option<String> {
        let version = crate::display_version();
        let uc = self.user_config.lock().unwrap();
        let before = uc.last_version_seen.as_deref()?;
        let parse = |v: &str| semver::Version::parse(v.trim_start_matches('v'));
        let newer = match (parse(version), parse(before)) {
            (Ok(now), Ok(before)) => now > before,
            _ => before != version,
        };
        newer.then(|| version.to_string())
    }

    /// The panel's line about the update was closed, or its release notes
    /// opened: it doesn't show again for this version.
    pub fn version_seen(&self) {
        let mut uc = self.user_config.lock().unwrap();
        uc.last_version_seen = Some(crate::display_version().to_string());
        uc.save();
    }

    fn update_check_due(&self) -> bool {
        let uc = self.user_config.lock().unwrap();
        if !uc.check_for_updates {
            return false;
        }
        match uc.update_last_check_unix {
            None => true,
            Some(t) => now_unix().saturating_sub(t) >= update_check::CHECK_INTERVAL.as_secs(),
        }
    }

    pub(crate) fn finish_update_check(&self, outcome: UpdateOutcome, manual: bool) {
        let mut state = self.update.lock().unwrap();
        if manual {
            state.manual_offer = match &outcome {
                UpdateOutcome::Available(r) => Some(r.tag.clone()),
                _ => None,
            };
        }
        state.checking = false;
        state.last = Some((outcome, now_unix()));
    }

    /// One blocking check (call off the UI thread). `manual` bypasses the
    /// enable switch and the daily cadence; a dev build never checks.
    pub fn run_update_check(&self, manual: bool) {
        let Some(current) = update_check::current_version() else {
            self.finish_update_check(UpdateOutcome::DevBuild, manual);
            return;
        };
        if !manual && !self.is_check_for_updates() {
            self.update.lock().unwrap().checking = false;
            return;
        }
        self.update_install.clear_stop();
        self.update.lock().unwrap().checking = true;
        let result = update_check::fetch_latest_release();
        let now = now_unix();
        let outcome = match result {
            Ok(rel) => self.remember_release(&rel, &current),
            Err(e) => {
                // Stamp the attempt so an offline machine retries once a
                // day, not every hour; the cached latest (if any) still
                // drives the banner.
                let mut uc = self.user_config.lock().unwrap();
                uc.update_last_check_unix = Some(now);
                uc.save();
                log::warn!("update check failed: {:#}", e);
                UpdateOutcome::Failed(format!("{e:#}"))
            }
        };
        self.finish_update_check(outcome, manual);
    }

    /// Sleep `d` in slices, returning false early if shutdown began.
    pub(crate) fn sleep_unless_shutdown(&self, d: Duration) -> bool {
        let end = Instant::now() + d;
        loop {
            if self.is_shutting_down() {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(250)));
        }
    }

    /// Background once-a-day update check: first attempt ~20 s after
    /// launch (never on the startup path), then whenever 24 h have passed
    /// since the last attempt, re-evaluated hourly. Everything it does is
    /// gated by `check_for_updates`; a dev build is a no-op.
    pub fn spawn_update_checker(self: &Arc<Self>) {
        let app = self.clone();
        std::thread::Builder::new()
            .name("stream-to-speaker-update-check".into())
            .spawn(move || {
                // Downloads of earlier runs go; whether updates install in
                // place is looked at once (it reads the app's signature).
                app.update_install.look(&UpdateHost(app.clone()));
                if !app.sleep_unless_shutdown(update_check::STARTUP_DELAY) {
                    return;
                }
                loop {
                    if app.update_check_due() {
                        app.run_update_check(false);
                    }
                    if !app.sleep_unless_shutdown(Duration::from_secs(60 * 60)) {
                        return;
                    }
                }
            })
            .ok();
    }

    /// Help menu "Check for updates now": one manual check on a worker
    /// thread. `checking` is set here so the menu reflects it immediately.
    pub fn check_for_updates_now(self: &Arc<Self>) {
        {
            let mut st = self.update.lock().unwrap();
            if st.checking {
                return;
            }
            st.checking = true;
        }
        self.update_install.clear_stop();
        let app = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stream-to-speaker-update-check-manual".into())
            .spawn(move || app.run_update_check(true));
        if spawned.is_err() {
            // Nothing will finish the check: don't leave "Checking…" up.
            self.update.lock().unwrap().checking = false;
            self.record_fixed_error("Couldn't check for updates (no thread available). Try again in a moment.");
        }
    }

    /// Undo the onboarding dismissal (Help menu → "Show getting-
    /// started again"). Persists immediately.
    pub fn reset_onboarding(&self) {
        if self.send_command(crate::model::Surface::Settings,
            crate::model::Command::FirstRunAction(crate::model::command::FirstRunAction::ShowAgain)) {
            return;
        }
        let mut uc = self.user_config.lock().unwrap();
        if uc.onboarding_dismissed {
            uc.onboarding_dismissed = false;
            uc.save();
        }
    }

    /// Only the place engine can choose the startup route. The old transport
    /// launch planner remains callable by older integrations.
    pub fn is_auto_reconnect_on_launch(&self) -> bool {
        false
    }

    /// The stored AirPlay password for a device id, if any.
    pub fn airplay_password(&self, id: &str) -> Option<String> {
        self.user_config.lock().unwrap().airplay_passwords.get(id).cloned()
    }

    /// Store (or clear, when `pw` is empty) the AirPlay password for a
    /// device id and persist it. Under a newcomer's id (see
    /// [`crate::airplay::discovery::is_instance_id`]) nothing is stored,
    /// whatever its record says now: it is kept only for its next connect.
    pub fn set_airplay_password(&self, id: &str, pw: &str) {
        if crate::airplay::discovery::is_instance_id(id) {
            self.keep_typed_password(id, pw);
            return;
        }
        self.forget_typed_password(id);
        let mut uc = self.user_config.lock().unwrap();
        if pw.is_empty() {
            uc.remove_airplay_password(id);
        } else {
            uc.airplay_passwords.insert(id.to_string(), pw.to_string());
        }
        uc.save();
        // Written as the lock goes.
        drop(uc);
        if self.settings_unsaved() && !pw.is_empty() {
            self.record_fixed_error(
                "The password can't be saved with the settings, so you'll need to enter it again \
                 after the app restarts.",
            );
        }
    }

    /// The password dialog for `id` (`name` for its title), as it opens:
    /// whether what is typed there is kept for the speaker or used for one
    /// connection is decided now, from the record, and travels with the
    /// dialog.
    pub fn password_dialog(&self, id: &str, name: &str) -> PasswordDialog {
        let one_session = self.is_airplay_newcomer(id) || crate::airplay::discovery::is_instance_id(id);
        PasswordDialog { id: id.to_string(), name: name.to_string(), one_session }
    }

    /// Take what was typed in `dialog`, as the dialog decided when it
    /// opened (never by asking the record again: it may have changed
    /// while the dialog was open). If the entry it was opened for has gone
    /// meanwhile, nothing is taken, and the error says what to do.
    pub fn enter_airplay_password(&self, dialog: &PasswordDialog, pw: &str) -> Result<(), String> {
        let listed = self.find_manual_speaker(&dialog.id).is_some()
            || self.airplay_discovery.as_ref().and_then(|d| d.find_by_id(&dialog.id)).is_some();
        if !listed {
            return Err(format!(
                "Couldn't connect: “{}” is no longer in the speaker list, and the password you typed wasn't kept. \
                 When it's back in the list, pick it and enter the password again.",
                dialog.name
            ));
        }
        if dialog.one_session {
            self.keep_typed_password(&dialog.id, pw);
        } else {
            self.set_airplay_password(&dialog.id, pw);
            if !pw.is_empty() {
                let typed = (self.next_typed_password(), TypedPassword::Saved);
                self.typed_airplay_passwords.lock().unwrap().insert(dialog.id.clone(), typed);
            }
        }
        Ok(())
    }

    /// The window's password dialog was confirmed: take the password, then
    /// connect.
    pub fn submit_password_dialog(self: &Arc<Self>, dialog: &PasswordDialog, pw: &str) -> Result<(), String> {
        self.enter_airplay_password(dialog, pw)?;
        self.select_speaker_async(&dialog.id);
        Ok(())
    }

    /// Keep `pw` for the next connect to `id` only (an empty one clears
    /// it); never stored.
    fn keep_typed_password(&self, id: &str, pw: &str) {
        let number = self.next_typed_password();
        let mut typed = self.typed_airplay_passwords.lock().unwrap();
        if pw.is_empty() {
            typed.remove(id);
        } else {
            typed.insert(id.to_string(), (number, TypedPassword::Once(pw.to_string())));
        }
    }

    fn next_typed_password(&self) -> u64 {
        self.typed_passwords.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// A password typed for one connection lives until the connect it was
    /// typed for ends, used or not.
    pub(crate) fn forget_typed_password(&self, id: &str) {
        self.typed_airplay_passwords.lock().unwrap().remove(id);
    }

    /// The end of a connect that began when `typed` passwords had been
    /// typed in this run: one typed since then is for the next connect to
    /// `id`, and stays.
    fn forget_typed_password_before(&self, id: &str, typed: u64) {
        let mut all = self.typed_airplay_passwords.lock().unwrap();
        if all.get(id).is_some_and(|(number, _)| *number <= typed) {
            all.remove(id);
        }
    }

    /// The password to send, and whether it came from the dialog for this connection.
    /// A one-connection password follows its instance if an identity conflict ends.
    fn airplay_password_for(&self, renderer: &AirPlayRenderer) -> (Option<String>, bool) {
        let stable_id = renderer.stable_id();
        let typed = {
            let mut typed = self.typed_airplay_passwords.lock().unwrap();
            renderer.instance_id().and_then(|k| typed.remove(&k)).or_else(|| typed.remove(&stable_id)).map(|(_, typed)| typed)
        };
        if let Some(TypedPassword::Once(pw)) = typed {
            return (Some(pw), true);
        }
        let password = self.user_config.lock().unwrap().airplay_passwords.get(&stable_id).filter(|_| !renderer.is_newcomer()).cloned();
        let entered = password.is_some() && matches!(typed, Some(TypedPassword::Saved));
        (password, entered)
    }

    /// Does `id` name a discovered AirPlay receiver (or pair) that
    /// announces another speaker's identity? Asked of the record.
    pub(crate) fn is_airplay_newcomer(&self, id: &str) -> bool {
        self.airplay_discovery
            .as_ref()
            .and_then(|d| d.find_by_id(id))
            .is_some_and(|r| r.is_newcomer())
    }

    /// Whether a discovered device is password-protected (needs a
    /// password entered before it can connect).
    pub fn is_password_protected(&self, id: &str) -> bool {
        self.asked_for_password(id)
            || self
                .airplay_discovery
                .as_ref()
                .and_then(|d| d.find_by_id(id))
                .map(|r| r.password_protected)
                .unwrap_or(false)
    }

    /// Whether to forward Windows "now playing" to the speaker.
    pub fn is_forward_now_playing(&self) -> bool {
        self.user_config.lock().unwrap().forward_now_playing
    }

    // ---- Equalizer -------------------------------------------------------

    /// The saved equalizer curve.
    pub fn eq_saved(&self) -> EqSettings {
        self.user_config.lock().unwrap().equalizer.clone()
    }

    /// Apply `settings` to the running stream without saving (live
    /// preview while editing). No reconnect: the change is crossfaded in.
    pub fn eq_preview(&self, settings: &EqSettings) {
        self.eq.request(settings.clone());
    }

    /// Headroom figures of the most recently designed curve.
    pub fn eq_report(&self) -> Option<EqReport> {
        self.eq.report()
    }

    // ---- Other devices --------------------------------------------------

    pub fn listening_mode(&self) -> ListeningMode { self.stream_gate.mode() }

    pub fn set_listening_mode(&self, mode: ListeningMode) {
        self.apply_listening_choice(Some(mode));
    }

    fn apply_listening_choice(&self, choice: Option<ListeningMode>) {
        let mut cfg = self.user_config.lock().unwrap();
        cfg.set_listening_choice(choice);
        let mode = cfg.listening_mode();
        self.stream_gate.set_mode(mode);
        self.note_closing(Closing::AnyDevice, mode == ListeningMode::AlwaysBlock, cfg.try_save());
        drop(cfg);
        for r in self.listeners.lock().unwrap().iter_mut() { r.previous_choice = None; }
        if mode == ListeningMode::AlwaysBlock { self.prune_stream_clients(); }
    }

    fn stop_listener(&self, row: &ListeningRequest) {
        let mut cfg = self.user_config.lock().unwrap();
        if !cfg.blocked_devices.iter().any(|d| d.address == row.address) {
            cfg.blocked_devices.push(crate::user_config::AllowedDevice {
                address: row.address, identity: row.identity.clone(),
                name: (row.name != row.address.to_string()).then(|| row.name.clone()),
            });
        }
        self.stream_gate.set_blocked(cfg.blocked_devices.iter().map(|d| d.address));
        self.prune_stream_clients();
        cfg.save();
    }

    fn allow_picked_room(&self, r: &Renderer) {
        for ip in std::iter::once(&r.ip).chain(&r.host_addrs) { self.allow_again((*ip).into()); }
    }

    pub fn allow_again(&self, address: Peer) {
        let mut cfg = self.user_config.lock().unwrap();
        let before = cfg.blocked_devices.len();
        cfg.blocked_devices.retain(|d| d.address != address);
        if cfg.blocked_devices.len() != before {
            self.stream_gate.set_blocked(cfg.blocked_devices.iter().map(|d| d.address));
            cfg.save();
            // It may now ask again. Its closed stream is no longer playing.
            self.listeners.lock().unwrap().retain(|r| r.address != address || !r.stopped);
        }
    }

    /// Whether `peer` belongs to the active speaker (or its group). The
    /// HTTP server never lets other clients crowd these out.
    pub fn is_speaker_peer(&self, peer: IpAddr) -> bool {
        self.stream_gate.is_granted(peer)
    }

    /// Check a new request and record a refusal beside the connection that offered the stream.
    pub fn check_stream_client(&self, peer: IpAddr) -> Result<(), Refusal> {
        self.check_listening_peer(peer.into(), None)
    }

    pub fn check_listening_peer(&self, peer: Peer, offer: Option<u64>) -> Result<(), Refusal> {
        self.check_stream_request(peer, offer, true)
    }

    pub fn check_stream_request(&self, peer: Peer, offer: Option<u64>, plays: bool) -> Result<(), Refusal> {
        self.refresh_listener(peer, true);
        let admission = self.stream_gate.admission(peer);
        if plays && admission == Ok(crate::stream_gate::Admission::TellMe) {
            // A reader can reuse an old URL. Describe the speaker playing now.
            let by = self.stream_gate.live_offer(offer);
            if let Some(id) = by { self.note_listener(peer, Some(id), true); }
        }
        let verdict = admission.map(|_| ());
        if verdict == Err(Refusal::NotGranted) || (verdict == Err(Refusal::StreamingOff)
            && self.stream_gate.offered_by(None) == crate::stream_gate::Offer::NoSpeaker) {
            self.note_listener(peer, offer, false);
        }
        if verdict == Err(Refusal::NotGranted) && self.stream_gate.note_refusal(peer.ip) {
            self.record_error(crate::model::view::refused_stream(
                crate::model::text::Lang::English, &self.describe_peer(peer.ip),
            ));
        }
        verdict
    }

    /// The stream gate for a stream that is already open, asked once a
    /// second from its HTTP thread: one the gate stops admitting (the
    /// sound moved to another place, streaming was disabled) is cut.
    /// Rechecks a saved device's identity. Nothing is noted: a speaker whose stream
    /// outlived its turn didn't ask for the sound and get refused.
    pub fn check_open_stream(&self, peer: IpAddr) -> Result<(), Refusal> {
        self.check_open_peer(peer.into())
    }

    pub fn check_open_peer(&self, peer: Peer) -> Result<(), Refusal> {
        self.refresh_listener(peer, false);
        self.stream_gate.check_peer(peer)
    }

    /// "Kitchen (192.168.1.50)" when discovery knows the address, else
    /// the bare address. Brief locks only.
    fn describe_peer(&self, peer: IpAddr) -> String {
        let peer = canonical_ip(peer);
        let upnp = self.discovery.as_ref().and_then(|d| {
            d.renderers()
                .into_iter()
                .find(|r| r.own_addresses().any(|ip| canonical_ip(ip) == peer))
                .map(|r| r.friendly_name)
        });
        let name = upnp.or_else(|| {
            self.airplay_discovery.as_ref().and_then(|d| {
                d.renderers()
                    .into_iter()
                    .find(|r| canonical_ip(r.ip) == peer)
                    .map(|r| r.friendly_name)
            })
        });
        match name {
            Some(n) => format!("{} ({})", n, peer),
            None => peer.to_string(),
        }
    }

    /// Cut off every `/stream.raw` listener the gate no longer admits —
    /// after a speaker switch, Disable, Forget, or privacy turning on.
    /// The snapshot includes both the listening switch and the live grants,
    /// so the hub's subscriber lock (taken by the audio thread per packet)
    /// is held only for a pure predicate, never while waiting on anything.
    pub fn prune_stream_clients(&self) {
        let snapshot = self.stream_gate.snapshot();
        let cut = self.hub.disconnect_clients(|ip| !snapshot.allows_peer(ip));
        if cut > 0 {
            info!(
                "stream: disconnected {} listener(s) no longer allowed ({})",
                cut,
                if !snapshot.streaming() { "streaming is disabled" } else { "stream access changed" }
            );
        }
    }

    /// The user's last explicitly-selected speaker, as persisted in
    /// `user_config`. Returns `None` on a fresh install (which is what
    /// makes `main.rs` skip auto-reconnect on the first launch — the
    /// user picks manually that one time).
    pub fn saved_speaker_id(&self) -> Option<String> {
        self.user_config.lock().unwrap().last_speaker_id.clone()
    }

    // -------------------------------------------------------------------
    // Manually added speakers
    // -------------------------------------------------------------------

    /// Speakers the user added by address, in the order added.
    pub fn manual_speakers(&self) -> Vec<ManualSpeaker> {
        self.user_config.lock().unwrap().manual_speakers.clone()
    }

    /// The manual entry with this id, if any.
    pub fn find_manual_speaker(&self, id: &str) -> Option<ManualSpeaker> {
        if !manual_speakers::is_manual_id(id) {
            return None;
        }
        self.user_config
            .lock()
            .unwrap()
            .manual_speakers
            .iter()
            .find(|m| m.id() == id)
            .cloned()
    }

    /// Validate and persist a new manual speaker (the add dialog's
    /// fields). Returns its id, or a user-facing reason it was refused.
    pub fn add_manual_speaker(
        &self,
        kind: ManualKind,
        name: &str,
        host: &str,
        port: &str,
    ) -> Result<String, String> {
        self.add_probed_speaker(kind, name, host, port, None)
    }

    pub(crate) fn add_probed_speaker(
        &self, kind: ManualKind, name: &str, host: &str, port: &str, receiver: Option<AirPlayRenderer>,
    ) -> Result<String, String> {
        let mut uc = self.user_config.lock().unwrap();
        let entry = manual_speakers::validate(kind, name, host, port, &uc.manual_speakers)?;
        let id = entry.id();
        info!("manual speaker added: {} ({})", entry.display_name(), id);
        uc.manual_speakers.push(entry);
        if let Some(r) = receiver.filter(|r| r.stable_id() == id) {
            self.manual_resolved.lock().unwrap().insert(id.clone(), r);
        }
        uc.save();
        Ok(id)
    }

    /// Remove a manual speaker: disconnect it if it's the active one and
    /// drop what was stored under its id.
    /// The teardown runs on a worker thread: it is network I/O and this is
    /// called from the GUI. A connect in flight meanwhile may be to this
    /// speaker: if it binds it, that is undone once it ends.
    pub fn remove_manual_speaker(self: &Arc<Self>, id: &str) {
        let stopped = {
            let mut guard = self.session.lock().unwrap();
            if guard.as_ref().map_or(false, |s| s.stable_id() == id) {
                guard.take().map(|s| self.releasing(s, None))
            } else {
                None
            }
        };
        if let Some(s) = stopped {
            let cell = Arc::new(Mutex::new(Some(s)));
            let app = self.clone();
            let worker_cell = cell.clone();
            let spawned = std::thread::Builder::new()
                .name("stream-to-speaker-stop".into())
                .spawn(move || {
                    if let Some(s) = worker_cell.lock().unwrap().take() {
                        s.stop();
                    }
                    // Its privacy grant went with it.
                    app.prune_stream_clients();
                });
            if spawned.is_err() {
                if let Some(s) = cell.lock().unwrap().take() {
                    s.stop();
                }
                self.prune_stream_clients();
            }
        }
        {
            let mut last = self.last_speaker_id.lock().unwrap();
            if last.as_deref() == Some(id) {
                *last = None;
            }
        }
        self.manual_resolved.lock().unwrap().remove(id);
        let mut uc = self.user_config.lock().unwrap();
        let before = uc.manual_speakers.len();
        uc.manual_speakers.retain(|m| m.id() != id);
        if uc.manual_speakers.len() == before {
            return;
        }
        if uc.last_speaker_id.as_deref() == Some(id) {
            uc.last_speaker_id = None;
        }
        // Everything kept for it goes with it: its password and pairing,
        // sealed copies this account can't open included (a save would
        // keep those), and its settings, so the same address added again
        // is a new speaker.
        uc.remove_airplay_password(id);
        uc.remove_airplay_pairing(id);
        uc.speaker_settings.remove(id);
        uc.save();
        drop(uc);
        self.forget_allowed(id);
        info!("manual speaker removed: {}", id);
        // Gone from the list first, then: a connect that starts from now on
        // can't find it, and one already under way may have, and is watched.
        if self.connecting_to().is_some() {
            self.undo_connect_once_done(id.to_string());
        }
    }

    /// Once the connect in flight has ended: if it bound the removed
    /// speaker `id` (and saved it as the last one), stop it and forget it.
    /// Off the caller's thread; gives up after a minute.
    fn undo_connect_once_done(self: &Arc<Self>, id: String) {
        let app = self.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-removed".into()).spawn(move || {
            let end = Instant::now() + Duration::from_secs(60);
            while app.connecting_to().is_some() && Instant::now() < end {
                if !app.sleep_unless_shutdown(Duration::from_millis(50)) {
                    return;
                }
            }
            let stopped = {
                let mut guard = app.session.lock().unwrap();
                if guard.as_ref().is_some_and(|s| s.stable_id() == id) {
                    guard.take().map(|s| app.releasing(s, None))
                } else {
                    None
                }
            };
            {
                let mut last = app.last_speaker_id.lock().unwrap();
                if last.as_deref() == Some(id.as_str()) {
                    *last = None;
                }
            }
            {
                let mut uc = app.user_config.lock().unwrap();
                if uc.last_speaker_id.as_deref() == Some(id.as_str()) {
                    uc.last_speaker_id = None;
                    uc.save();
                }
            }
            if let Some(s) = stopped {
                info!("stopped {:?}: it was removed while connecting", id);
                s.stop();
                app.prune_stream_clients();
            }
        });
        if spawned.is_err() {
            warn!("couldn't watch the connect under way: if it was to the removed speaker, it stays connected");
        }
    }

    /// Display name for any speaker id: discovered UPnP, discovered
    /// AirPlay, or manual.
    pub(crate) fn speaker_name(&self, id: &str) -> Option<String> {
        if let Some(name) = self.speaker_settings(id).show_as.filter(|n| !n.trim().is_empty()) {
            return Some(name);
        }
        self.speaker_own_name(id)
    }

    /// The name a speaker goes by where the person gave it no *Show as*
    /// name: its own, or its manual entry's; while it isn't found, the
    /// name it was last listed under.
    pub(crate) fn speaker_own_name(&self, id: &str) -> Option<String> {
        if let Some(m) = self.find_manual_speaker(id) {
            return Some(m.display_name());
        }
        self.discovery
            .as_ref()
            .and_then(|d| d.find_by_id(id))
            .map(|r| r.display_name())
            .or_else(|| {
                self.airplay_discovery
                    .as_ref()
                    .and_then(|d| d.find_by_id(id))
                    .map(|r| r.friendly_name)
            })
            .or_else(|| self.sendspin_name_for(id))
            .or_else(|| self.speaker_settings(id).seen_name.filter(|n| !n.trim().is_empty()))
    }

    /// The AirPlay receiver record for an id: discovered, or the last
    /// probe of a manual entry.
    pub(crate) fn find_airplay_renderer(&self, id: &str) -> Option<AirPlayRenderer> {
        if manual_speakers::is_manual_id(id) {
            return self.manual_resolved.lock().unwrap().get(id).cloned();
        }
        self.airplay_discovery.as_ref().and_then(|d| d.find_by_id(id))
    }

    // -------------------------------------------------------------------
    // Speaker view
    // -------------------------------------------------------------------

    /// Snapshot of discovered speakers and which one (if any) is active.
    /// Merges the UPnP and AirPlay discovery lists; the GUI sees a
    /// single sorted list with one row per speaker regardless of which
    /// protocol it speaks.
    pub fn speaker_view(&self) -> SpeakerView {
        self.speaker_view_opts(false)
    }

    /// [`speaker_view`] with the user-hidden speakers included (flagged)
    /// when `include_hidden`; without it they're left out unless active.
    ///
    /// [`speaker_view`]: App::speaker_view
    pub fn speaker_view_opts(&self, include_hidden: bool) -> SpeakerView {
        let (active_id, active_upnp) = {
            let guard = self.session.lock().unwrap();
            let id = guard.as_ref().map(|s| s.stable_id());
            let upnp = match guard.as_ref() {
                Some(ActiveSession::Upnp(s)) => Some(s.renderer.clone()),
                _ => None,
            };
            (id, upnp)
        };
        let mut speakers: Vec<SpeakerInfo> = Vec::new();

        let mut upnp_at = std::collections::HashMap::<IpAddr, usize>::new();

        if let Some(d) = self.discovery.as_ref() {
            for r in d.renderers() {
                let id = r.stable_id();
                let active = active_id.as_deref() == Some(id.as_str())
                    || active_upnp.as_ref().map(|a| a.same_device_as(&r)).unwrap_or(false);
                *upnp_at.entry(r.ip).or_default() += 1;
                // Sonos group coordinators present as one row for the
                // whole group ("Living Room + Kitchen"); the grouped
                // members themselves are filtered out at discovery time
                // because streaming to one would silently ungroup it.
                let note = r.is_group().then(|| {
                    let mut all = vec![r
                        .zone_name
                        .clone()
                        .unwrap_or_else(|| r.friendly_name.clone())];
                    all.extend(r.group_members.iter().cloned());
                    format!(
                        "Sonos group: {}. Audio plays on every speaker in the group and the \
                         volume slider moves the whole group. To stream to a single speaker, \
                         ungroup it in the Sonos app first.",
                        all.join(" + ")
                    )
                });
                speakers.push(SpeakerInfo {
                    id,
                    friendly_name: r.display_name(),
                    ip: r.ip.to_string(),
                    active,
                    note,
                    manual: false,
                    hidden: false,
                });
            }
        }
        if let Some(d) = self.airplay_discovery.as_ref() {
            for r in d.renderers() {
                let id = r.stable_id();
                let active = active_id.as_deref() == Some(id.as_str());
                let transport = r.transport();
                let has_upnp_twin = r.can_fold_with_upnp(upnp_at.get(&r.ip) == Some(&1));
                // Annotate the row so the user can tell which protocol a
                // click will use (Sonos advertises both UPnP and AirPlay)
                // and why an unsupported one might fail.
                let pw = if r.password_protected { ", password" } else { "" };
                if let Some(pair) = &r.pair {
                    let members: Vec<&str> = pair.members.iter().map(|m| m.friendly_name.as_str()).collect();
                    let (name, note) = if pair.is_complete() {
                        (
                            format!("{} (AirPlay 2 stereo pair)", r.friendly_name),
                            format!(
                                "HomePod stereo pair: {}. Both HomePods play, each its own channel, and the \
                                 volume slider moves both.",
                                members.join(" + ")
                            ),
                        )
                    } else {
                        (
                            format!(
                                "{} (stereo pair, {} of {} present)",
                                r.friendly_name,
                                pair.members.len(),
                                pair.expected
                            ),
                            "Waiting for the other HomePod of this stereo pair to come online. The pair \
                             can only be played with both HomePods present."
                                .to_string(),
                        )
                    };
                    speakers.push(SpeakerInfo {
                        id,
                        friendly_name: name,
                        ip: r.ip.to_string(),
                        active,
                        note: Some(note),
                        manual: false,
                        hidden: false,
                    });
                    continue;
                }
                let name = match transport {
                    Some(Transport::RaopLegacy) => {
                        format!("{} (AirPlay{})", r.friendly_name, pw)
                    }
                    Some(Transport::AirPlay2) => format!("{} (AirPlay 2{})", r.friendly_name, pw),
                    None if r.password_protected => {
                        format!("{} (AirPlay, password-protected)", r.friendly_name)
                    }
                    None => format!("{} (AirPlay, unsupported)", r.friendly_name),
                };
                let note = has_upnp_twin.then(|| {
                    "This speaker also has a UPnP entry. Its page shows the delay for each way.".to_string()
                });
                speakers.push(SpeakerInfo {
                    id,
                    friendly_name: name,
                    ip: r.ip.to_string(),
                    active,
                    note,
                    manual: false,
                    hidden: false,
                });
            }
        }
        speakers.extend(self.sendspin_speakers(active_id.as_deref()));
        for m in self.manual_speakers() {
            let id = m.id();
            let active = active_id.as_deref() == Some(id.as_str());
            let (proto, how) = match m.kind {
                ManualKind::AirPlay => ("AirPlay", "AirPlay receiver"),
                ManualKind::Upnp => ("UPnP", "UPnP device description"),
            };
            speakers.push(SpeakerInfo {
                friendly_name: format!("{} ({}, added manually)", m.display_name(), proto),
                ip: m.address_label(),
                active,
                note: Some(format!(
                    "Added by address ({} at {}). It's always listed, even when discovery \
                     doesn't see it; connecting tells you if it can't be reached.",
                    how, m.host
                )),
                manual: true,
                hidden: false,
                id,
            });
        }
        {
            let uc = self.user_config.lock().unwrap();
            for sp in speakers.iter_mut() {
                sp.hidden = uc.speaker_settings.get(&sp.id).map_or(false, |s| s.hidden);
            }
        }
        if !include_hidden {
            speakers.retain(|sp| !sp.hidden || sp.active);
        }
        speakers.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
        SpeakerView { speakers, active_id }
    }

    /// Returns the active UPnP renderer if the session is UPnP-flavoured.
    /// Returns `None` for AirPlay sessions or no session — callers that
    /// need the SOAP URL only work with UPnP anyway.
    pub fn current_renderer(&self) -> Option<Renderer> {
        match self.session.lock().unwrap().as_ref() {
            Some(ActiveSession::Upnp(s)) => Some(s.renderer.clone()),
            _ => None,
        }
    }

    /// Returns the active AirPlay renderer if the session is AirPlay-
    /// flavoured. Mirror of `current_renderer` for the AirPlay path.
    pub fn current_airplay_renderer(&self) -> Option<AirPlayRenderer> {
        match self.session.lock().unwrap().as_ref() {
            Some(ActiveSession::AirPlay(s)) => Some(s.renderer.clone()),
            _ => None,
        }
    }

    /// Transport-agnostic view of the bound speaker for the UI status
    /// banner and tray — works for UPnP, AirPlay 1 and AirPlay 2 alike.
    pub fn selected_speaker(&self) -> Option<SelectedSpeaker> {
        self.session.lock().unwrap().as_ref().map(|s| SelectedSpeaker {
            friendly_name: s.friendly_name(),
            ip: s.ip(),
        })
    }

    /// The bound session has dropped: it stays bound until the engine
    /// lets it go or connects again.
    pub fn selected_session_dead(&self) -> bool {
        self.session.lock().unwrap().as_ref().is_some_and(|s| s.is_dead())
    }

    /// What the bound AirPlay session knows of its speaker reaching this
    /// PC, once the session is old enough for the speaker to have done so.
    pub(crate) fn speaker_reached_this_pc(&self) -> Option<crate::airplay::Reached> {
        let (id, reached) = {
            let guard = self.session.lock().unwrap();
            let session = guard.as_ref()?;
            (session.stable_id(), session.reached()?)
        };
        let old_enough = self.session_started.lock().unwrap().as_ref().is_some_and(|(of, at)| *of == id && at.elapsed() >= REACH_WAIT);
        old_enough.then_some(reached)
    }

    /// What the AirPlay session to speaker `id` shows of its way of sending
    /// (see `airplay::evidence`): the bound session's evidence as it stands,
    /// or the last session's as it stood when that ended. `None` when no
    /// AirPlay session to `id` was bound since the app started, or another
    /// AirPlay session was bound since.
    pub fn airplay_evidence(&self, id: &str) -> Option<crate::airplay::evidence::SessionEvidence> {
        self.airplay_evidence.lock().unwrap().as_ref().filter(|b| b.id == id).map(|b| b.probe.read())
    }

    /// The bound AirPlay session's speaker and the way of sending it uses:
    /// what [`Self::record_heard`] is told when a person says what they hear.
    pub fn airplay_way_now(&self) -> Option<(String, crate::airplay::record::AirPlayWay)> {
        let number = self.session_number();
        let bound = self.session.lock().unwrap().as_ref().filter(|s| s.evidence_probe().is_some()).map(|s| s.stable_id())?;
        let evidence = self.airplay_evidence.lock().unwrap();
        evidence.as_ref().filter(|b| b.number == number && b.id == bound).map(|b| (b.id.clone(), b.probe.read().way))
    }

    /// What speaker `id`'s record holds about sending it `way` (see
    /// `airplay::record`): what a person said they hear, what the app saw
    /// fail, each with its date and the firmware it was noted on. `None`
    /// when nothing is recorded for that way.
    pub fn airplay_way_record(&self, id: &str, way: crate::airplay::record::AirPlayWay) -> Option<crate::airplay::record::WayRecord> {
        let uc = self.user_config.lock().unwrap();
        crate::airplay::record::find(&uc.speaker_settings.get(id)?.airplay_ways, way).cloned()
    }

    /// A person says what they hear on speaker `id` sent `way`: it plays
    /// ([`Heard::Plays`](crate::airplay::record::Heard)) or it stays silent
    /// ([`Heard::Silent`](crate::airplay::record::Heard)). Kept with today's
    /// date and the firmware the speaker announces now, replacing what was
    /// said of that way before. Nothing is kept under a newcomer's id.
    pub fn record_heard(&self, id: &str, way: crate::airplay::record::AirPlayWay, says: crate::airplay::record::Heard) {
        let realtime = way.stream == crate::airplay::record::Stream::Realtime
            && self.delay_status_of(id).choice != Some(crate::delay::DelayChoice::Steady);
        self.record_airplay_answer(id, Some(way), realtime, says);
    }

    /// Keep an answer for the named delay choice and, when a session exists,
    /// its actual transport. Buffered can use a realtime transport at a longer delay.
    pub(crate) fn record_airplay_answer(&self, id: &str, way: Option<crate::airplay::record::AirPlayWay>,
        realtime_choice: bool, says: crate::airplay::record::Heard) {
        if realtime_choice && says == crate::airplay::record::Heard::Plays {
            self.end_realtime_recovery(id);
        }
        if crate::airplay::discovery::is_instance_id(id) { return; }
        let firmware = self.announced_firmware(id);
        let mut cfg = self.user_config.lock().unwrap();
        let entry = cfg.speaker_settings.entry(id.to_owned()).or_default();
        let changed = way.is_some_and(|way| crate::airplay::record::note_heard(
            &mut entry.airplay_ways, way, firmware.as_deref(), says, crate::airplay::record::now_secs()));
        let choice_changed = realtime_choice && entry.realtime_answer != Some(says);
        if choice_changed { entry.realtime_answer = Some(says); }
        if changed || choice_changed { cfg.save(); }
    }

    pub(crate) fn end_realtime_recovery(&self, id: &str) {
        self.realtime_recovery.lock().unwrap().take_if(|(speaker, _)| speaker == id);
    }

    /// What speaker `id` announces about its software now: the bound
    /// session's record of it, else discovery's.
    fn announced_firmware(&self, id: &str) -> Option<String> {
        let bound = self.session.lock().unwrap().as_ref().filter(|s| s.stable_id() == id).map(|s| s.airplay_firmware());
        bound.unwrap_or_else(|| self.find_airplay_renderer(id).and_then(|r| r.firmware))
    }

    /// Put into the speaker's record what the bound AirPlay session has
    /// shown, each fact once per session (see `airplay::record`): a way that
    /// failed (the speaker refused the buffered stream at its SETUP or at
    /// every anchor; a speaker that keeps its own clock while a realtime
    /// session times its audio on a clock that doesn't work for it), and
    /// the session's way coming up, which clears a failure noted for it,
    /// never what a person said. Nothing a session shows says the speaker
    /// plays: only a person says that ([`Self::record_heard`]). The engine
    /// calls this as it watches the session, before it acts on the
    /// session's end, so a reconnect after a refused anchor already finds
    /// it in the record.
    pub(crate) fn learn_from_airplay_session(&self) {
        use crate::airplay::evidence::BufferedRefusal;
        use crate::airplay::record::{self, AirPlayWay, WayFailure};
        enum Fact {
            Failed(AirPlayWay, WayFailure),
            CameUp(AirPlayWay),
        }
        let number = self.session_number();
        let (id, firmware, facts) = {
            let mut evidence = self.airplay_evidence.lock().unwrap();
            let Some(b) = evidence.as_mut().filter(|b| b.number == number && b.own) else { return };
            let ev = b.probe.read();
            let mut facts = Vec::new();
            if REMEMBER_BUFFERED_REFUSAL && !b.noted.buffered_refused {
                if let Some(why) = ev.buffered_refused {
                    b.noted.buffered_refused = true;
                    let why = match why {
                        BufferedRefusal::Setup => WayFailure::BufferedSetupRefused,
                        BufferedRefusal::Anchor => WayFailure::BufferedAnchorRefused,
                    };
                    facts.push(Fact::Failed(AirPlayWay::AIRPLAY2_BUFFERED, why));
                }
            }
            // A way that came up in this session isn't said to fail later in
            // it; one that failed and then came up is cleared.
            if ev.way_failed() && !b.noted.failed && !b.noted.came_up {
                b.noted.failed = true;
                facts.push(Fact::Failed(ev.way, WayFailure::KeepsItsOwnClock));
            }
            if ev.came_up() && !b.noted.came_up {
                b.noted.came_up = true;
                facts.push(Fact::CameUp(ev.way));
            }
            if facts.is_empty() {
                return;
            }
            (b.id.clone(), b.firmware.clone(), facts)
        };
        let at = record::now_secs();
        let mut uc = self.user_config.lock().unwrap();
        let entry = uc.speaker_settings.entry(id.clone()).or_default();
        let mut changed = false;
        for fact in facts {
            changed |= match fact {
                Fact::Failed(way, why) => {
                    let noted = record::note_failed(&mut entry.airplay_ways, way, firmware.as_deref(), why, at);
                    if noted {
                        info!("AirPlay: {id}: {way:?} failed ({why:?}); noted in its record");
                    }
                    noted
                }
                Fact::CameUp(way) => record::note_came_up(&mut entry.airplay_ways, way),
            };
        }
        let empty = entry.is_default();
        if empty {
            uc.speaker_settings.remove(&id);
        }
        if changed {
            uc.save();
        }
    }

    /// How a connect to `renderer` goes: AirPlay 2 first when it requires
    /// it, when it is an Apple TV or a HomePod that offers it
    /// ([`AirPlayRenderer::airplay2_first`]), or when it is one a person
    /// said AirPlay 1 stays silent on ([`AIRPLAY2_FIRST_AFTER_SILENT_AIRPLAY1`]);
    /// the realtime stream on every delay with `prefer_realtime_airplay`,
    /// or when its record says it refused the buffered stream lately
    /// ([`REMEMBER_BUFFERED_REFUSAL`]); and what a HomePod reported it needs
    /// when it last played. Nothing stored for a speaker is used with a
    /// newcomer.
    pub(crate) fn airplay_route(&self, renderer: &AirPlayRenderer) -> AirPlayRoute {
        use crate::airplay::record::{self, find, AirPlayWay};
        // Before the settings' lock: the need has a lock of its own.
        let homepod_need_ms = self.delay.need(&renderer.stable_id());
        let sonos_twin = self.discovery.as_ref().is_some_and(|d| {
            let renderers = d.renderers();
            let mut at = renderers.iter().filter(|r| r.ip == renderer.ip);
            let first = at.next();
            renderer.can_fold_with_upnp(first.is_some() && at.next().is_none()) && first.is_some_and(|r| r.is_sonos())
        });
        let family = if sonos_twin { crate::delay::Family::Sonos } else { crate::delay::engine::airplay_family(renderer) };
        let uc = self.user_config.lock().unwrap();
        let ways = uc
            .speaker_settings
            .get(&renderer.stable_id())
            .filter(|_| !renderer.is_newcomer())
            .map(|s| s.airplay_ways.as_slice())
            .unwrap_or_default();
        let firmware = renderer.firmware.as_deref();
        let silent = |way| find(ways, way).is_some_and(|w| w.silent_on(firmware));
        let airplay1_silent = AIRPLAY2_FIRST_AFTER_SILENT_AIRPLAY1
            && (renderer.is_apple_tv() || renderer.is_homepod())
            && silent(AirPlayWay::AIRPLAY1)
            && !silent(AirPlayWay::AIRPLAY2_REALTIME);
        // Only the buffered stream's own refusals count, and only while
        // recent (a date ahead of the clock by as much counts as old).
        let now = record::now_secs();
        let buffered_refused = find(ways, AirPlayWay::AIRPLAY2_BUFFERED)
            .and_then(|w| w.failure_on(firmware))
            .is_some_and(|f| f.why.is_buffered_refusal() && f.at.abs_diff(now) < BUFFERED_REFUSAL_KEPT_FOR.as_secs());
        AirPlayRoute {
            family,
            airplay2_first: renderer.airplay2_first() || airplay1_silent,
            prefer_realtime: uc.prefer_realtime_airplay || crate::delay::engine::default_realtime(renderer, &uc),
            buffered_refused: REMEMBER_BUFFERED_REFUSAL && buffered_refused,
            homepod_need_ms,
        }
    }

    /// True if any speaker (any transport) is currently bound.
    pub fn is_speaker_bound(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    // -------------------------------------------------------------------
    // Speaker actions
    // -------------------------------------------------------------------

    /// Friendly name of an in-flight background connect, if any.
    pub fn connecting_to(&self) -> Option<String> {
        if let Some(view) = self.engine_view() {
            // A cancelled worker can still be unwinding a socket. Settings
            // and the web page follow the same attempt as the tray.
            let state = &view.scene.situation;
            let speaker = state.picking.as_ref().map(|pick| &pick.speaker).or_else(|| {
                matches!(state.doing, crate::model::situation::Doing::Connecting | crate::model::situation::Doing::Trying)
                    .then(|| state.place_speaker()).flatten()
            });
            return speaker.map(|id| view.scene.speaker_name(id));
        }
        self.connecting.lock().unwrap().clone()
    }

    /// Non-blocking [`select_speaker`]: runs the (seconds-long) session
    /// bring-up on a worker thread so the GUI stays responsive, exposing
    /// progress via [`connecting_to`] and failures via `record_error`.
    /// A second call while one is in flight is refused with a toast.
    ///
    /// This is the *interactive* entry point (GUI speaker click): a
    /// receiver that turns out to need one-time PIN pairing gets the
    /// ceremony launched. Automatic callers (the engine's tries, the
    /// ceremony's own post-pair reconnect) use
    /// [`select_speaker_async_opts`] with `interactive = false` so an
    /// unattended retry can never pop a PIN prompt on the user's TV.
    ///
    /// [`select_speaker_async_opts`]: App::select_speaker_async_opts
    pub fn select_speaker_async(self: &Arc<Self>, id: &str) {
        // The window's click: a person in the app's own window.
        if self.send_command(crate::model::Surface::Panel, crate::model::Command::Switch { place: place_of(id), way: None }) {
            return;
        }
        self.note_user_pick();
        self.reconnects.store(0, Ordering::Relaxed);
        self.select_speaker_async_opts(id, true, false);
    }

    /// Record that the user picked a speaker (see `user_picks`).
    pub(crate) fn note_user_pick(&self) -> u64 {
        let picks = self.user_picks.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        self.dismiss_sendspin_prompt_before(picks);
        picks
    }

    /// How many times the person chose where the sound plays.
    pub(crate) fn user_pick_count(&self) -> u64 {
        self.user_picks.load(Ordering::SeqCst)
    }

    /// Non-interactive [`select_speaker_async`] for automatic callers
    /// (launch reconnect to a speaker added by address).
    ///
    /// [`select_speaker_async`]: App::select_speaker_async
    pub fn connect_in_background(self: &Arc<Self>, id: &str) {
        // With the engine, a launch reconnect is its own decision.
        if self.command_sink.get().is_some() {
            return;
        }
        self.select_speaker_async_opts(id, false, false);
    }

    /// `only_if_idle`: give up unless nothing is bound either — decided
    /// under the same `connecting` lock every select claims, so an
    /// automatic connect can never replace a speaker the user picked.
    fn select_speaker_async_opts(self: &Arc<Self>, id: &str, interactive: bool, only_if_idle: bool) {
        self.select_speaker_async_full(id, interactive, only_if_idle, None);
    }

    /// Automatic, non-interactive connect that gives way to the user:
    /// skipped when they picked a speaker since [`user_pick_count`]
    /// returned `picks_seen`, decided under the `connecting` lock.
    ///
    /// [`user_pick_count`]: App::user_pick_count
    pub(crate) fn connect_unless_user_picked(self: &Arc<Self>, id: &str, picks_seen: u64) {
        // With the engine, a launch reconnect is its own decision.
        if self.command_sink.get().is_some() {
            return;
        }
        self.select_speaker_async_full(id, false, false, Some(picks_seen));
    }

    fn select_speaker_async_full(
        self: &Arc<Self>,
        id: &str,
        interactive: bool,
        only_if_idle: bool,
        unless_picked_since: Option<u64>,
    ) {
        {
            let mut guard = self.connecting.lock().unwrap();
            if only_if_idle && guard.is_none() && self.session.lock().unwrap().is_some() {
                return;
            }
            if unless_picked_since.is_some_and(|seen| seen != self.user_pick_count()) {
                debug!("select of {} skipped — the user picked a speaker", id);
                return;
            }
            if let Some(name) = guard.as_ref() {
                if interactive {
                    self.record_error(format!("{}{} — give it a moment.", STILL_CONNECTING_PREFIX, name));
                    self.forget_typed_password(id);
                } else {
                    debug!("select of {} skipped — still connecting to {}", id, name);
                }
                return;
            }
            // Resolve a display name best-effort for the banner.
            let name = self.speaker_name(id).unwrap_or_else(|| id.to_string());
            *guard = Some(name);
        }
        let app = self.clone();
        let requested = id;
        let id = id.to_string();
        if std::thread::Builder::new()
            .name("stream-to-speaker-connect".into())
            .spawn(move || {
                // A click is the user's choice; other background connects
                // (reconnects, auto-connect) only bind while streaming is
                // still enabled.
                let result = app.select_speaker_opts(&id, interactive, interactive);
                app.forget_typed_password(&id);
                *app.connecting.lock().unwrap() = None;
                app.clear_connecting_notice();
                if let Err(e) = result {
                    let msg = format!("Couldn't connect to speaker: {}", e);
                    app.record_fault(&msg);
                    app.record_error(msg);
                }
            })
            .is_err()
        {
            *self.connecting.lock().unwrap() = None;
            self.forget_typed_password(requested);
            self.record_fixed_error("Couldn't start connecting (no thread available).");
        }
    }

    /// Background forwarder: when enabled, pushes the OS "now playing"
    /// (title/artist/album) to the bound speaker as it changes, so the
    /// track shows on the speaker's display / app: only a music app's
    /// title, while it plays and no other app's sound plays too (see
    /// [`title_to_send`]). RAOP only (AP2/UPnP sessions are skipped).
    /// Entirely best-effort — metadata is non-fatal on every receiver, so
    /// a failure or an unsupported OS never touches the audio path.
    pub fn spawn_now_playing_forwarder(self: &Arc<Self>) {
        let app = self.clone();
        std::thread::Builder::new()
            .name("stream-to-speaker-now-playing".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    // Best-effort MTA init so the WinRT SMTC calls work on
                    // this thread; harmless if COM is already initialised.
                    use windows::Win32::System::Com::{
                        CoInitializeEx, COINIT_MULTITHREADED,
                    };
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }

                let mut last_sent: Option<crate::now_playing::NowPlaying> = None;
                loop {
                    for _ in 0..20 {
                        if app.is_shutting_down() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }

                    // Grab a detached metadata handle (RAOP only) under a
                    // brief session lock, then release it — the network send
                    // below must NOT hold the session mutex (the GUI polls
                    // it every repaint; a slow send would freeze the UI).
                    let receiver = app.session.lock().unwrap().as_ref().and_then(|s| {
                        s.metadata_handle().map(|handle| (s.stable_id(), handle))
                    });
                    let Some((id, handle)) = receiver.filter(|(id, _)| app.song_titles_for(id)) else {
                        last_sent = None;
                        continue;
                    };

                    let np = app.title_now_for(&id);
                    if np == last_sent {
                        continue; // unchanged (incl. both None)
                    }

                    if let Some(track) = &np {
                        match handle.send(&track.title, &track.artist, &track.album) {
                            Ok(()) => {
                                debug!("Song details updated on the speaker");
                            }
                            Err(_) => {
                                // Non-fatal — the receiver may not support
                                // metadata. Record it as attempted anyway so
                                // we don't re-send the SAME track every tick
                                // (which, on a receiver that hangs on it,
                                // could otherwise churn reconnects).
                                debug!("Couldn’t update song details on the speaker");
                            }
                        }
                        // Mark this track attempted regardless of outcome.
                        last_sent = np;
                    } else {
                        // Nothing playing now; remember so we re-send when
                        // it resumes.
                        last_sent = None;
                    }
                }
            })
            .ok();
    }

    /// Switch to the speaker with the given stable id. Tears down any
    /// existing session, starts a new one. Remembers the id so Disable→
    /// Enable rebinds to the same speaker.
    ///
    /// Dispatches based on the id prefix:
    ///   * `"airplay:<mac>"` → AirPlay RAOP session
    ///   * anything else     → UPnP / OpenHome session
    ///
    /// Non-interactive: a receiver that needs one-time PIN pairing yields
    /// an actionable error instead of launching the ceremony (this is the
    /// entry point of the web API / tray toggle / launch reconnect, where
    /// nobody could answer a PIN prompt).
    pub fn select_speaker(self: &Arc<Self>, id: &str) -> Result<(), String> {
        self.select_speaker_from(crate::model::Surface::Api, id)
    }

    /// [`Self::select_speaker`] from `from` (the web API, the terminal
    /// prompt): with the engine running, the pick goes to it, after the same
    /// guard as before.
    pub fn select_speaker_from(self: &Arc<Self>, from: crate::model::Surface, id: &str) -> Result<(), String> {
        self.switch_from(from, id).map_err(Declined::into_text)
    }

    /// [`Self::select_speaker_from`], telling a switch the app refuses from
    /// one that was tried and didn't happen.
    pub(crate) fn switch_from(self: &Arc<Self>, from: crate::model::Surface, id: &str) -> Result<(), Declined> {
        // A receiver announcing another speaker's identity plays only when
        // a person picks it in the window, never through this entry: the
        // web API (which scripts can drive), the launch connect, a resync
        // (which leaves the session playing) or Enable.
        if self.is_airplay_newcomer(id) {
            return Err(Declined::Refused(self.newcomer_refusal(id)));
        }
        if self.command_sink.get().is_some() {
            return self.play_and_wait_declined(from, id, None);
        }
        self.select_speaker_now(id).map_err(Declined::Failed)
    }

    /// Ask the engine to play on `id` and wait (on this thread, which does
    /// no network I/O meanwhile) until the connect it starts has ended:
    /// `Ok` once the speaker plays, else the words saying why not.
    fn play_and_wait(self: &Arc<Self>, from: crate::model::Surface, id: &str, picks_seen: Option<u64>) -> Result<(), String> {
        self.play_and_wait_declined(from, id, picks_seen).map_err(Declined::into_text)
    }

    /// [`Self::play_and_wait`], telling the engine's refusal from a switch
    /// that was tried and didn't happen.
    fn play_and_wait_declined(
        self: &Arc<Self>,
        from: crate::model::Surface,
        id: &str,
        picks_seen: Option<u64>,
    ) -> Result<(), Declined> {
        let speaker = crate::engine::place_driver::speaker_for_pick(self, id);
        // Only a generation that had already ended can be ignored.
        let finished_before = self.engine_connects.lock().unwrap().by_id.get(speaker.as_str())
            .and_then(|(gen, result)| result.as_ref().map(|_| *gen));
        let Some(sink) = self.command_sink.get() else {
            return Err(Declined::Failed("Stream To Speaker isn't running.".into()));
        };
        let command = match picks_seen {
            Some(count) => crate::model::Command::PlayWhenListed { speaker: speaker.clone(), picks_seen: count },
            None => crate::model::Command::Switch { place: place_of(id), way: None },
        };
        let outcome = sink(from, command).wait(Duration::from_secs(10));
        let Some(outcome) = outcome else {
            return Err(Declined::Failed(format!("{} didn't answer. Try again in a moment.", PRODUCT_NAME)));
        };
        let latest = || self.engine_view().unwrap_or_else(|| outcome.snapshot.clone());
        if let Err(why) = &outcome.result {
            let view = latest();
            return Err(Declined::Refused(crate::model::view::refusal_text_for_run(view.lang, why, &view, self.has_window())));
        }
        // The connect it started, or the one already under way to it.
        let end = Instant::now() + CONNECT_BUDGET + Duration::from_secs(15);
        let mut connects = self.engine_connects.lock().unwrap();
        loop {
            match connects.by_id.get(speaker.as_str()).cloned() {
                Some((gen, Some(result))) if Some(gen) != finished_before => return result.map_err(Declined::Failed),
                Some((_, None)) => {}
                // Nothing new to wait for: it plays there already, or the
                // engine had no reason to connect.
                _ => {
                    let view = latest();
                    return if view.scene.situation.place_speaker() == Some(&speaker) {
                        Ok(())
                    } else if from == crate::model::Surface::CommandLine {
                        Err(Declined::Failed(view.cli_status.clone()))
                    } else {
                        Err(Declined::Failed(view.status.clone()))
                    };
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Declined::Failed(format!(
                    "{} is still connecting to {}.",
                    PRODUCT_NAME,
                    latest().scene.speaker_name(&speaker)
                )));
            }
            if crate::http_server::worker_cancelled() { return Err(Declined::Failed("The connection closed.".into())); }
            connects = self.engine_connect_ended.wait_timeout(connects, left.min(Duration::from_millis(100))).unwrap().0;
        }
    }

    /// Whether the bound speaker is still being asked for its level as its
    /// session starts (see `level_read`).
    pub(crate) fn reading_level_on_connect(&self) -> bool {
        let session = self.level_read.load(Ordering::Acquire);
        session != 0 && session == self.session_number()
    }

    /// The engine started connect `gen` to `id`.
    pub(crate) fn engine_connect_started(&self, id: &str, gen: u64) {
        self.engine_connects.lock().unwrap().by_id.insert(id.to_string(), (gen, None));
    }

    /// The engine's connect `gen` to `id` ended.
    pub(crate) fn engine_connect_ended(&self, id: &str, gen: u64, result: Result<(), String>) {
        let mut connects = self.engine_connects.lock().unwrap();
        if connects.by_id.get(id).is_some_and(|(g, result)| *g == gen && result.is_none()) {
            connects.by_id.insert(id.to_string(), (gen, Some(result)));
            self.engine_connect_ended.notify_all();
        }
    }

    /// Connect `id` now, on this thread, as a person's choice that can't
    /// answer a code prompt (today's path, without the engine).
    pub(crate) fn select_speaker_now(self: &Arc<Self>, id: &str) -> Result<(), String> {
        if self.is_airplay_newcomer(id) {
            return Err(self.newcomer_refusal(id));
        }
        self.note_user_pick();
        // Claim the same `connecting` slot the background connects use, so
        // the two can't run at once and auto-connect sees this one.
        {
            let mut guard = self.connecting.lock().unwrap();
            if let Some(name) = guard.as_ref() {
                return Err(format!("Still connecting to {} — try again in a moment.", name));
            }
            *guard = Some(self.speaker_name(id).unwrap_or_else(|| id.to_string()));
        }
        struct Release<'a>(&'a Mutex<Option<String>>);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = None;
            }
        }
        let _release = Release(&self.connecting);
        self.select_speaker_opts(id, false, true)
    }

    /// Connect speaker `id`, which plays, again with what its settings hold
    /// now (a delay change), on this thread: not the person's pick, never a
    /// PIN prompt, and only while streaming is enabled. `Err(None)` while
    /// another connect is under way.
    pub(crate) fn connect_again(self: &Arc<Self>, id: &str) -> Result<(), Option<String>> {
        {
            let mut guard = self.connecting.lock().unwrap();
            if guard.is_some() {
                return Err(None);
            }
            *guard = Some(self.speaker_name(id).unwrap_or_else(|| id.to_string()));
        }
        let result = self.select_speaker_opts(id, false, false);
        *self.connecting.lock().unwrap() = None;
        self.clear_connecting_notice();
        result.map_err(Some)
    }

    /// `user_choice`: the user asked for this speaker now, which (re-)enables
    /// streaming up front. Either way the new session binds only if
    /// streaming is still enabled when it is up — a Disable pressed while
    /// it was connecting wins, and the fresh session is stopped instead.
    fn select_speaker_opts(
        self: &Arc<Self>,
        id: &str,
        interactive: bool,
        user_choice: bool,
    ) -> Result<(), String> {
        // A receiver that announces another speaker's identity is played
        // only when a person picks it, one session at a time: no
        // reconnect, no automatic connect.
        if !user_choice && self.is_airplay_newcomer(id) {
            return Err(format!(
                "Not connecting to {} by itself: it announces the same identity as another speaker. Pick it in the \
                 speaker list to play to it.",
                self.speaker_name(id).unwrap_or_else(|| id.to_string())
            ));
        }
        if user_choice {
            self.streaming_enabled.store(true, Ordering::Release);
        }
        // However the connect ends, the delay follows the speaker that plays
        // then: a change made while it connected applies (see `delay`).
        struct DelayFollows<'a>(&'a Arc<App>);
        impl Drop for DelayFollows<'_> {
            fn drop(&mut self) {
                self.0.delay_session_bound();
                self.0.tone_follows_speaker();
            }
        }
        let _delay_follows = DelayFollows(self);
        // A PIN ceremony in flight for THIS device owns its pairing state:
        // a concurrent transient pair-setup would reset the accessory's
        // single in-progress HAP pairing session and make the ceremony
        // fail with "wrong PIN" despite a correct one. (Selecting a
        // *different* speaker meanwhile is fine.)
        if let Some((cid, cname)) = self.pin_pairing_device() {
            if cid == id {
                return Err(format!(
                    "Pairing with {} is in progress — enter the PIN shown on its screen.",
                    cname
                ));
            }
        }
        // Re-selecting the receiver that's already bound — e.g. retrying a
        // silent AirPlay session — must tear the old session down FIRST.
        // While we're still streaming to it the receiver is occupied and
        // refuses a fresh pairing/connection (it just times out → 10060).
        // For a *different* receiver we keep the old session until the new
        // one is up, so a failed switch doesn't drop a working stream.
        // Compare devices, not id strings: a UPnP speaker's id switches
        // between its UDN and its address as identity conflicts appear and
        // clear, and stopping the "old" session after starting the new one
        // would send Stop to the very speaker we just started.
        let target = if id.starts_with("airplay:") {
            None
        } else {
            self.discovery.as_ref().and_then(|d| d.find_by_id(id))
        };
        let replacing = {
            let mut guard = self.session.lock().unwrap();
            if crate::engine::cancel::cancelled() {
                return Err(SUPERSEDED.into());
            }
            if guard.as_ref().is_some_and(|s| s.is_device(id, target.as_ref())) {
                take_for_connect(&mut guard, self.session_number(), crate::engine::cancel::binding().as_deref()).map(|s| self.releasing(s, None))
            } else { None }
        };
        if let Some(old) = replacing { old.stop(); }
        // The session's stable id can legitimately differ from the
        // requested one: selecting a Sonos that joined a group since the
        // last scan streams to its group coordinator instead (see
        // start_upnp). Remember the id we actually bound so reconnect /
        // active-row highlighting track reality.
        let manual = self.find_manual_speaker(id);
        let asking = crate::engine::cancel::asking_speaker();
        // Verify remembered listeners before bringing up a push sender. A
        // slow OS lookup must neither hold the session lock nor start audio
        // that a later choice cannot yet stop.
        let mut listeners = None;
        let mut prepare = |key: &str| listeners = Some(self.session_listeners(key, Vec::new()));
        let started = if id == crate::sendspin_app::MA_OUTPUT_ID {
            prepare(id);
            let device = self.wait_for_release(id, None)?;
            (self.start_ma_output()?, device)
        } else if crate::sendspin_app::is_sendspin_id(id) {
            prepare(id);
            let device = self.wait_for_release(id, None)?;
            (self.start_sendspin_player(id, interactive)?, device)
        } else if let Some(m) = manual.as_ref().filter(|m| m.kind == ManualKind::Upnp) {
            self.start_upnp_manual(m)?
        } else if id.starts_with("airplay:") {
            match self.start_airplay_from(id, manual.as_ref(), &self.hub, prepare) {
                Ok(s) => s,
                Err(SelectFailure::Msg(m)) => return Err(m),
                Err(SelectFailure::NeedsPin { id: pid, name, reason, details }) => {
                    // Keep the other paths' failures visible — the RAOP
                    // fallback's reason would otherwise vanish behind the
                    // pairing message.
                    let suffix = if details.is_empty() {
                        String::new()
                    } else {
                        format!("  (Other paths tried: {})", details)
                    };
                    // GUI speaker click: launch the one-time ceremony — the
                    // receiver will display a PIN and the modal collects
                    // it; the toast narrates what's happening. Automatic or
                    // remote callers: nobody could answer a PIN prompt, so
                    // don't make the receiver display one — the message
                    // says where to do it instead.
                    if interactive {
                        if crate::engine::cancel::binding().is_some() {
                            self.pair_for_job(pid, name)?;
                            return self.select_speaker_opts(id, false, user_choice);
                        }
                        self.begin_pin_pairing(pid, name.clone(), None);
                    }
                    return Err(format!("{}{}", pin_pairing_message(&name, &reason, interactive), suffix));
                }
            }
        } else {
            self.start_upnp(id)?
        };
        drop(asking);
        self.bind_selected_session(started, listeners)
    }

    fn bind_selected_session(self: &Arc<Self>, (new_session, _device): (ActiveSession, DeviceUse), mut listeners: Option<SessionListeners>) -> Result<(), String> {
        let actual_id = new_session.stable_id();
        let is_newcomer = new_session.is_newcomer();
        if let Some(grant) = &mut listeners {
            let ip = new_session.ip();
            if !ip.is_unspecified() { grant.peers.push(ip); }
        }

        let mut guard = self.session.lock().unwrap();
        // A newer choice superseded this connect while it ran: what it set
        // up is stopped, not used.
        loop {
            if crate::engine::cancel::cancelled() {
                // The session that stays bound plays on this very device
                // (a grouped room's coordinator): a Stop for the connect
                // nobody wants any more would stop the room that plays.
                let plays_there = matches!(
                    (guard.as_ref(), &new_session),
                    (Some(ActiveSession::Upnp(bound)), ActiveSession::Upnp(new))
                        if bound.renderer.same_device_as(&new.renderer)
                );
                drop(guard);
                info!("a newer choice superseded the connect to {}; not binding", actual_id);
                match new_session {
                    ActiveSession::Upnp(new) if plays_there => unsubscribe_all(&new),
                    other => other.stop(),
                }
                self.prune_stream_clients();
                return Err(SUPERSEDED.to_string());
            }
            let Some(old) = take_for_connect(&mut guard, self.session_number(), crate::engine::cancel::binding().as_deref()) else { break };
            let old = self.releasing(old, None);
            drop(guard);
            match (&old.session, &new_session) {
                (ActiveSession::Upnp(before), ActiveSession::Upnp(after)) if before.renderer.same_device_as(&after.renderer) => {
                    // The coordinator is already playing the new stream.
                    unsubscribe_all(before);
                }
                _ => old.stop(),
            }
            guard = self.session.lock().unwrap();
        }
        // Checked under the session lock: Disable flips the flag before it
        // takes the session, so either it sees ours or we see its flag.
        if self.is_shutting_down() || !self.streaming_enabled.load(Ordering::Acquire) {
            drop(guard);
            info!("streaming was disabled while connecting to {}; not binding", actual_id);
            new_session.stop();
            self.prune_stream_clients();
            return Ok(());
        }
        // Checked under the session lock: turning Sendspin off saves the
        // setting first and then looks for a Sendspin session here, so
        // either it sees this one or this sees the setting.
        let still_allowed = match &new_session {
            ActiveSession::Sendspin(_) => self.is_sendspin_enabled(),
            // The input stops (and unselects this) when turned off.
            ActiveSession::MusicAssistant(_) => self.is_sendspin_source_enabled(),
            _ => true,
        };
        if !still_allowed {
            drop(guard);
            let msg = match &new_session {
                ActiveSession::MusicAssistant(_) => "the Music Assistant input was turned off",
                _ => "Sendspin was turned off in settings",
            };
            new_session.stop();
            return Err(msg.into());
        }
        // The level of the speaker being bound, when known now (a UPnP
        // speaker is asked below).
        let new_level = new_session.level_on_connect();
        let mute_on_bind = new_session.volume_control().and_then(|control| {
            let muted = self.vsync.is_muted();
            let samples = control.samples();
            let needs_write = samples.muted() != muted;
            samples.mute(muted);
            needs_write.then_some(muted)
        });
        let session_number = self.bind_session(&mut guard, new_session, listeners);
        // CRITICAL: drop the session-mutex guard before calling any
        // method that re-locks it. std::sync::Mutex is NOT re-entrant
        // — methods further down also call `self.session.lock()`, and
        // on the same thread that's a deadlock. Pull out what we need
        // (we just stored it) and drop the guard immediately so the
        // rest of this function stays lock-free. We grab two things:
        // the UPnP renderer (Some only for a UPnP session — used to
        // read the speaker's level, a SOAP-only path) and the friendly
        // name (works for either protocol — used for the Windows
        // endpoint label).
        let new_upnp_renderer = match guard.as_ref() {
            Some(ActiveSession::Upnp(s)) => Some(s.renderer.clone()),
            _ => None,
        };
        #[cfg(windows)]
        let new_friendly_name = guard.as_ref().map(|s| s.friendly_name());
        drop(guard);
        // The old session — and with it its privacy grant — is gone:
        // cut off any listener the allow-set no longer covers.
        self.prune_stream_clients();

        *self.last_speaker_id.lock().unwrap() = Some(actual_id.clone());
        *self.session_started.lock().unwrap() = Some((actual_id.clone(), Instant::now()));
        // Persist so the next launch can auto-reconnect. We do NOT
        // auto-dismiss the onboarding here — picking a speaker only
        // proves step 2 is done; step 1 (routing Windows audio to
        // Stream To Speaker) is the actual prerequisite for audio
        // to flow, and a user can complete step 2 without realising
        // they still need step 1. The card stays visible until they
        // click "Hide this guide" themselves.
        // (Not a receiver announcing another speaker's identity: the next
        // launch must not connect to it by itself.)
        if crate::engine::cancel::binding().is_none() && !is_newcomer && !crate::airplay::discovery::is_instance_id(&actual_id) {
            let mut uc = self.user_config.lock().unwrap();
            if uc.last_speaker_id.as_deref() != Some(actual_id.as_str()) {
                uc.last_speaker_id = Some(actual_id.clone());
                uc.save();
            }
        }
        // Update the Windows endpoint name to "Stream To Speaker → {name}"
        // so the user can see in Sound Settings / volume mixer which
        // speaker is the current destination. Best-effort; the call
        // is detached on a thread and failures are debug-logged.
        #[cfg(windows)]
        {
            crate::endpoint_name::update_endpoint_name(new_friendly_name.as_deref());
        }
        // Start the window, the Windows slider and the speaker out
        // agreeing, on the speaker's level. Without this the window would
        // wait for the first GENA NOTIFY (which can take a few seconds and
        // is silent if the user never adjusts the volume on the speaker
        // side), and the first Windows key press would step from whatever
        // the Windows slider showed before. A UPnP speaker is asked on a
        // detached thread — the call can block ~100 ms.
        if let Some(level) = new_level {
            self.speaker_level_on_connect(session_number, level);
        }
        if let Some(r) = new_upnp_renderer {
            let app = Arc::clone(self);
            self.level_read.store(session_number, Ordering::Release);
            std::thread::spawn(move || {
                // Group sessions read the group volume — that's what the
                // slider will be driving.
                let level = match r.group_volume_control_url() {
                    Some(url) => upnp::get_group_volume(url),
                    None => r.rendering_control_control_url.as_deref().ok_or_else(|| anyhow!("no volume control")).and_then(upnp::get_volume),
                };
                if let Ok(level) = level {
                    {
                        let bound = app.session.lock().unwrap();
                        if app.session_number() == session_number {
                            if let Some(ActiveSession::Upnp(s)) = bound.as_ref() { s.samples.reported(level); }
                        }
                    }
                    app.speaker_level_on_connect(session_number, level);
                }
                let _ = app.level_read.compare_exchange(session_number, 0, Ordering::AcqRel, Ordering::Acquire);
            });
        }
        // Carry a Windows mute into the session; its samples cover the wait.
        if let Some(muted) = mute_on_bind {
            self.speaker_control.send(SpeakerCommand::Mute(muted));
        }
        Ok(())
    }

    /// Make `session` the bound one, under the session lock held in
    /// `guard`. Volume changes still queued for the old speaker are
    /// dropped rather than sent to this one, and nothing sent to the old
    /// one is taken for an echo from this one. Returns the new session's
    /// number (see [`SpeakerControl`]).
    fn bind_session(&self, guard: &mut std::sync::MutexGuard<'_, Option<ActiveSession>>, session: ActiveSession, listeners: Option<SessionListeners>) -> u64 {
        *self.push_grant.lock().unwrap() = listeners.map(|l| {
            self.allow_again(session.ip().into());
            self.issue_session_grant(l)
        });
        let evidence = session.evidence_probe().map(|probe| {
            let id = session.stable_id();
            BoundEvidence {
                own: !session.is_newcomer() && !crate::airplay::discovery::is_instance_id(&id),
                id,
                number: 0,
                firmware: session.airplay_firmware(),
                probe,
                noted: Noted::default(),
            }
        });
        *self.delay_check.lock().unwrap() = Default::default();
        **guard = Some(session);
        let number = self.speaker_control.session_bound();
        // An AirPlay session replaces the last one's evidence; any other kind
        // leaves it readable for its speaker.
        if let Some(mut evidence) = evidence {
            evidence.number = number;
            *self.airplay_evidence.lock().unwrap() = Some(evidence);
        }
        if let Some(job) = crate::engine::cancel::binding() {
            job.number.store(number, Ordering::Release);
        }
        self.vsync.speaker_bound();
        number
    }

    fn upnp_coordinator(&self, renderer: Renderer, manual: bool) -> Renderer {
        if renderer.zone_group_topology_control_url.is_none() { return renderer; }
        let discovery = self.discovery.as_ref();
        let lan = crate::discovery_net::LanTargets::current();
        let reach = discovery.filter(|_| !manual).map(|d| crate::discovery_net::Reach { lan: &lan, reported: &d.memory().reported });
        let events = discovery.and_then(|d| d.memory().topology_events());
        crate::sonos::resolve_group_coordinator(renderer, &|id| discovery.and_then(|d| d.find_by_id(id)), reach, events)
    }

    fn start_upnp(&self, id: &str) -> Result<(ActiveSession, DeviceUse), String> {
        let discovery = self
            .discovery
            .as_ref()
            .ok_or_else(|| "UPnP discovery disabled".to_string())?;
        if let Some(addrs) = discovery.identity_conflict(id) {
            let addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
            return Err(format!(
                "Several different devices on the network ({}) claim to be this speaker, so none was \
                 picked automatically. Pick the entry with the right address from the speaker list.",
                addrs.join(", ")
            ));
        }
        let Some(new_r) = discovery.find_by_id(id) else {
            return Err(format!("no UPnP speaker with id {:?}", id));
        };
        self.allow_picked_room(&new_r);
        let new_r = self.upnp_coordinator(new_r, false);
        let settings_id = new_r.stable_id();
        let (session, device) = self.start_upnp_session(new_r, &settings_id)?;
        Ok((ActiveSession::Upnp(session), device))
    }

    /// Hand `r` the stream and start it playing: offer the stream
    /// profiles chosen for it in turn (see [`Self::stream_offer`]),
    /// remember the one it took under `settings_id`, and watch for it
    /// fetching the stream.
    fn start_upnp_session(&self, r: Renderer, settings_id: &str) -> Result<(RendererSession, DeviceUse), String> {
        let device = self.wait_for_release(settings_id, Some(&r))?;
        // Grant the speaker's addresses in the stream gate (what privacy
        // mode admits) BEFORE the SOAP handshake — it HEAD/GETs the
        // stream while SetAVTransportURI and Play are answered, while
        // `self.session` still holds the old state.
        // The grant moves into the session it produces; if bring-up
        // fails it drops on the error path and the gate forgets it.
        // (`stream_peers` includes the other Sonos group members' addresses
        // resolved by the caller, so the whole group is admitted, whichever
        // unit ends up fetching.) The devices the person allowed for this
        // speaker come with it.
        let grant = self.grant_session(settings_id, r.stream_peers());
        // What was removed from or added to its delay applies from its
        // first fetch, which can come before Play is answered.
        let samples = crate::volume_sync::ReceiverAudio::new(self.volume_limit(settings_id).map(u32::from), false);
        if self.vsync.is_muted() {
            if let Err(e) = VolumeControl::upnp(&r, &samples).set_mute(true) {
                warn!("UPnP initial mute failed: {e:#}");
            }
        }
        self.hub.speaker_levels(&r.stream_peers(), &samples);
        self.delay_for_upnp(settings_id);
        // The URLs the speaker calls back on carry the address this PC
        // has on the speaker's network, not the default-route one.
        let local_ip = self.local_ip_toward(r.ip).map_err(|e| e.to_string())?;
        let (stream_base, callback_url) = local_urls(local_ip, self.stream_port());
        let offer = self.stream_offer(&r, settings_id, stream_base);
        let (name, peers) = (r.room_name().to_owned(), r.own_addresses().collect());
        struct ClearDetail<'a>(&'a Mutex<Option<String>>);
        impl Drop for ClearDetail<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = None;
            }
        }
        let _clear = ClearDetail(&self.connect_detail);
        let progress = |step: ConnectStep| *self.connect_detail.lock().unwrap() = step.text();
        if let Some(level) = crate::engine::cancel::welcome_level() {
            check_job()?;
            let level = level.min(self.volume_limit(settings_id).unwrap_or(100));
            let _ = VolumeControl::upnp(&r, &samples).set_volume_pct(level.into());
        }
        let Started { mut session, remember } = start_session(r, &offer, &callback_url, Some(grant), &progress)
            .map_err(|e| self.upnp_failure_message(&name, settings_id, &e))?;
        session.samples = samples;
        let mut settings = self.speaker_settings(settings_id);
        if settings.upnp_stream_profile != remember {
            settings.upnp_stream_profile = remember;
            self.set_speaker_settings(settings_id, settings);
        }
        self.watch_first_fetch(name, peers, session.profile, session.stream_given_at, session.played_at);
        Ok((session, device))
    }

    /// What `r` is offered (see [`stream_profile::plan`]): a Sonos the
    /// original stream only; any other renderer the profile it played last
    /// time (`settings_id`'s), if any, and the original stream, and when
    /// those are refused, the types it lists.
    fn stream_offer(&self, r: &Renderer, settings_id: &str, base_url: String) -> StreamOffer {
        let remembered = if r.is_sonos() { None } else { self.speaker_settings(settings_id).upnp_stream_profile };
        StreamOffer { base_url, remembered, initial_buffer_ms: self.config.initial_buffer_ms, budget: CONNECT_BUDGET }
    }

    /// Log when `name` comes for the stream it was given at `given_at`,
    /// or warn when it hasn't by [`FETCH_EXPECTED_WITHIN`] after it
    /// accepted Play at `played_at`: a renderer that took the URI and Play
    /// may still never ask for it.
    fn watch_first_fetch(&self, name: String, peers: Vec<IpAddr>, profile: StreamProfile, given_at: Instant, played_at: Instant) {
        let hub = self.hub.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-fetch-watch".into()).spawn(move || {
            let wait = FETCH_EXPECTED_WITHIN.saturating_sub(played_at.elapsed());
            match hub.wait_for_fetch(&peers, profile, given_at, wait) {
                Some(f) => info!(
                    "UPnP: {} started fetching the stream {:.1} s after it was given it",
                    name,
                    f.at.saturating_duration_since(given_at).as_secs_f32()
                ),
                None => warn!(
                    "UPnP: {} accepted Play but hadn't fetched the stream {} s later; it may stay silent",
                    name,
                    FETCH_EXPECTED_WITHIN.as_secs()
                ),
            }
        });
        if let Err(e) = spawned {
            debug!("not watching for {}'s stream fetch: {}", profile, e);
        }
    }

    /// A speaker added by its device-description URL, as its description
    /// says now (its service URLs used as given: the person chose this
    /// device).
    fn describe_manual(&self, m: &ManualSpeaker) -> Result<Renderer, String> {
        // Fetch from an IPv4 address: the stream and the SOAP control
        // paths are IPv4-only, and a hostname may resolve IPv6-first.
        let mut url = url::Url::parse(&m.host).map_err(|e| format!("{}: {}", m.host, e))?;
        let host = url.host_str().unwrap_or_default().to_string();
        let ip = manual_speakers::resolve_ipv4(&host, url.port().unwrap_or(80))?;
        url.set_ip_host(IpAddr::V4(ip))
            .map_err(|_| format!("{}: can't use address {}", m.host, ip))?;
        crate::ssdp::fetch_and_parse_device(url.as_str(), Duration::from_secs(3), crate::ssdp::ServiceUrls::AsGiven)
            .map_err(|e| format!("couldn't read {}: {:#}", m.host, e))
    }

    /// [`Self::describe_manual`], when it can be read.
    fn manual_renderer(&self, m: &ManualSpeaker) -> Option<Renderer> {
        self.describe_manual(m).map_err(|e| debug!("{}", e)).ok()
    }

    /// UPnP session to a speaker added by its device-description URL: the
    /// description is fetched now, as discovery would, except that its
    /// service URLs are used as given (the user chose this device), and
    /// the session keeps the manual id.
    fn start_upnp_manual(&self, m: &ManualSpeaker) -> Result<(ActiveSession, DeviceUse), String> {
        let r = self.describe_manual(m)?;
        self.allow_picked_room(&r);
        let own_udn = r.udn.clone();
        let r = self.upnp_coordinator(r, true);
        let redirected = r.udn != own_udn;
        let settings_id = if redirected { r.stable_id() } else { m.id() };
        let (mut session, device) = self.start_upnp_session(r, &settings_id)?;
        if !redirected {
            session.id_override = Some(m.id());
        }
        Ok((ActiveSession::Upnp(session), device))
    }

    /// What the person is told when starting the UPnP speaker `name` at
    /// `ip` failed with `e`: the app's own words for what the speaker said
    /// (see [`upnp::ActionError::for_person`]), or that it was too slow.
    fn upnp_failure_message(&self, name: &str, id: &str, e: &StartError) -> String {
        if let Some(budget) = e.out_of_time {
            return format!(
                "{name} was too slow to answer, so Stream To Speaker stopped trying after {}. Try again in a \
                 moment; if it keeps happening, restart {name}.",
                upnp::seconds(budget)
            );
        }
        match e.error.downcast_ref::<upnp::ActionError>() {
            Some(failure) => {
                let speakers = crate::engine::facts::speaker_list(self);
                let twin = speakers.iter().find(|s| s.id.as_str() == id).and_then(|s| s.twin.as_ref());
                let airplay = speakers.iter().any(|s| Some(&s.id) == twin && s.id.as_str().starts_with("airplay:") && s.presence == crate::model::facts::Presence::Found);
                let words = failure.for_person(name, airplay, e.formats_tried);
                if matches!(&failure.failure, upnp::Failure::Refused { .. }) {
                    if let Some(job) = crate::engine::cancel::binding() {
                        let _ = job.receiver_refusal.set(words.clone());
                    }
                }
                words
            }
            None => format!("{:#}", e.error),
        }
    }

    /// AirPlay session to a discovered receiver (`manual` None) or to one
    /// added by address, which is resolved and probed first.
    /// Prepare the grant for the identity of the path actually tried,
    /// including a sibling record. A test chime has no listeners to grant.
    fn start_airplay_from(
        &self,
        id: &str,
        manual: Option<&ManualSpeaker>,
        hub: &crate::http_server::StreamHub,
        mut prepare: impl FnMut(&str),
    ) -> Result<(ActiveSession, DeviceUse), SelectFailure> {
        let (renderer, discovery) = match manual {
            Some(m) => (self.resolve_manual_airplay(m).map_err(SelectFailure::Msg)?, None),
            None => {
                let discovery = self
                    .airplay_discovery
                    .as_deref()
                    .ok_or_else(|| SelectFailure::Msg("AirPlay discovery disabled".to_string()))?;
                let Some(renderer) = discovery.find_by_id(id) else {
                    return Err(SelectFailure::Msg(format!("no AirPlay speaker with id {:?}", id)));
                };
                (renderer, Some(discovery))
            }
        };
        debug!(
            "AirPlay select {}: transport={:?} supports_ap2={} features={:?} airplay_port={:?} raop_port={} et={:?}",
            renderer.friendly_name,
            renderer.transport(),
            renderer.supports_airplay2(),
            renderer.features,
            renderer.airplay_port,
            renderer.port,
            renderer.encryption_types,
        );

        if let Some(pair) = renderer.pair.as_ref().filter(|p| !p.is_complete()) {
            return Err(SelectFailure::Msg(format!(
                "{} is a stereo pair; waiting for the other HomePod to come online ({} of {} present).",
                renderer.friendly_name,
                pair.members.len(),
                pair.expected
            )));
        }

        // The local address to bind UDP sockets to and advertise in SDP:
        // the one on the receiver's network (or `--advertise-ip`). It must
        // be reachable by the receiver, so 0.0.0.0 would be wrong.
        let local_ip = self.local_ip_toward(renderer.ip).map_err(SelectFailure::Msg)?;

        // Build the ordered list of paths to try, best first. A device may
        // expose more than one (Sonos advertises a vestigial _raop._tcp it
        // no longer answers, plus a working _airplay._tcp); we try them in
        // order and fall back, so legacy RAOP, AirPlay 2, and HomePod
        // devices all just work.
        let attempts = self.airplay_attempts(&renderer, discovery);
        if attempts.is_empty() {
            return Err(SelectFailure::Msg(format!(
                "{} doesn't advertise an AirPlay path we can use \
                 (codecs={:?}, et={:?}, features={:?}). If it's an Apple TV, make sure \
                 AirPlay is turned on in its settings.",
                renderer.friendly_name,
                renderer.codecs,
                renderer.encryption_types,
                renderer.features,
            )));
        }

        let mut errors: Vec<String> = Vec::new();
        // If an AP2 path wants PIN pairing, surface it (typed) only after
        // every path has failed — an Apple TV that asks for a PIN over
        // AirPlay 2 may still take the AirPlay 1 attempt after it (Apple
        // TVs before tvOS 27 are reported to), and a working device must
        // never be interrupted with a pairing prompt.
        let mut pin_target: Option<(String, String, PinReason)> = None;
        for (transport, r) in attempts {
            // A newer choice superseded this connect: no further attempt.
            if crate::engine::cancel::cancelled() {
                return Err(SelectFailure::Msg(SUPERSEDED.to_string()));
            }
            let label = match transport {
                Transport::AirPlay2 => "AirPlay 2",
                Transport::RaopLegacy => "AirPlay/RAOP",
            };
            info!("AirPlay: attempting {} to {}", label, r.friendly_name);
            let name = r.friendly_name.clone();
            let id = r.stable_id();
            prepare(&id);
            let device = self.wait_for_release(&id, None).map_err(SelectFailure::Msg)?;
            match self.start_airplay_one(transport, r, local_ip, hub) {
                Ok(session) => return Ok((session, device)),
                Err(AttemptError::NeedsPin(reason)) => {
                    warn!("AirPlay {} to {} needs one-time PIN pairing ({:?})", label, name, reason);
                    pin_target = Some((id, name.clone(), reason));
                }
                Err(AttemptError::Other(e)) => {
                    warn!("AirPlay {} to {} failed: {}", label, name, e);
                    errors.push(format!("{}: {}", label, e));
                }
            }
        }
        // Surface every path's failure — otherwise the real problem (usually
        // the AirPlay 2 attempt) hides behind a fallback RAOP OPTIONS
        // timeout. The joined failures ride along with the NeedsPin outcome
        // too, so the pairing message never masks an independently fixable
        // RAOP error.
        let details = errors.join("  |  ");
        match pin_target {
            Some((id, name, reason)) => Err(SelectFailure::NeedsPin { id, name, reason, details }),
            None => Err(SelectFailure::Msg(details)),
        }
    }

    /// Build the receiver record for a manual AirPlay entry: resolve the
    /// host, then ask the receiver what it is (`GET /info`). Cached for
    /// later lookups by id (PIN pairing).
    fn resolve_manual_airplay(&self, m: &ManualSpeaker) -> Result<AirPlayRenderer, String> {
        let ip = manual_speakers::resolve_ipv4(&m.host, m.port)?;
        let addr = SocketAddr::new(IpAddr::V4(ip), m.port);
        let info = manual_speakers::probe_info(addr, Duration::from_secs(3))?;
        match &info {
            Some(i) => info!(
                "manual AirPlay {}: /info model={:?} features={:?}",
                addr, i.model, i.features
            ),
            None => info!("manual AirPlay {}: no /info answer — treating it as AirPlay 1", addr),
        }
        let r = manual_speakers::airplay_renderer(m, ip, info.as_ref());
        self.manual_resolved
            .lock()
            .unwrap()
            .insert(r.stable_id(), r.clone());
        Ok(r)
    }

    /// Ordered list of AirPlay paths to try for a selected device, best
    /// first. Receivers that require AirPlay 2, Apple TVs and HomePods that
    /// offer it, and speakers a person found silent over AirPlay 1 are
    /// tried over AirPlay 2 first (see [`Self::airplay_route`]); others over
    /// RAOP first. The other path is always appended as a fallback, and an
    /// AirPlay 2 sibling at the same IP is used when the `_raop` and
    /// `_airplay` records didn't merge into one entry.
    /// `discovery` is None for a manually added receiver, which is never
    /// paired up with a discovered one.
    fn airplay_attempts(
        &self,
        renderer: &AirPlayRenderer,
        discovery: Option<&AirPlayDiscoveryState>,
    ) -> Vec<(Transport, AirPlayRenderer)> {
        // A newcomer is played over what it announced itself and nothing
        // else: no sibling record is borrowed for it.
        if renderer.is_newcomer() {
            return renderer.transport().map(|t| vec![(t, renderer.clone())]).unwrap_or_default();
        }
        // A stereo pair plays over AirPlay 2 on every member, or not at all.
        if renderer.pair.is_some() {
            return renderer
                .transport()
                .map(|t| vec![(t, renderer.clone())])
                .unwrap_or_default();
        }
        // An AirPlay 2-capable view of this device: the record itself, or a
        // sibling _airplay._tcp entry at the same IP (covers a _raop vs
        // _airplay `deviceid` mismatch that split it into two entries).
        let ap2 = if renderer.supports_airplay2() {
            Some(renderer.clone())
        } else {
            discovery.and_then(|d| {
                d.renderers()
                    .into_iter()
                    .find(|r| r.ip == renderer.ip && r.supports_airplay2() && !r.is_newcomer())
            })
        };
        let raop = renderer.supports_legacy_raop();

        // AirPlay 2 first for receivers that require it (HomePods, AP2-only
        // devices), for Apple TVs that offer it, and where the speaker's
        // record says so; AirPlay 1 first for everything else.
        // Packet-capture verified: iTunes streams to a current-firmware
        // Sonos via classic RAOP (auth-setup opener, realtime UDP, NTP
        // timing) — advertising PTP/buffered does NOT mean the receiver
        // wants them from third-party senders.
        let ap2_centric = self.airplay_route(renderer).airplay2_first
            || ap2
                .as_ref()
                .map(|r| r.airplay2_first())
                .unwrap_or(false)
            || (ap2.is_some() && !raop);

        let mut out: Vec<(Transport, AirPlayRenderer)> = Vec::new();
        let push_ap2 = |out: &mut Vec<(Transport, AirPlayRenderer)>| {
            if let Some(r) = &ap2 {
                out.push((Transport::AirPlay2, r.clone()));
            }
        };
        if ap2_centric {
            push_ap2(&mut out);
            if raop {
                out.push((Transport::RaopLegacy, renderer.clone()));
            }
        } else {
            if raop {
                out.push((Transport::RaopLegacy, renderer.clone()));
            }
            push_ap2(&mut out);
        }
        out
    }

    pub(crate) fn homepod_clock_observer(&self, renderer: &AirPlayRenderer) -> Option<crate::airplay::evidence::ClockObserver> {
        let id = renderer.stable_id();
        if !crate::airplay::ap2_ptp::REMEMBER_HOMEPOD_CLOCK_MODE || renderer.is_newcomer() ||
            crate::airplay::discovery::is_instance_id(&id) {
            return None;
        }
        let settings = self.user_config.clone();
        Some(Arc::new(move |event| {
            let mut config = settings.lock().unwrap();
            let speaker = config.speaker_settings.entry(id.clone()).or_default();
            let changed = event.record(speaker);
            if speaker.is_default() {
                config.speaker_settings.remove(&id);
            }
            if changed {
                config.save();
            }
        }))
    }

    /// Start a single AirPlay path (one entry from [`airplay_attempts`]).
    fn start_airplay_one(
        &self,
        transport: Transport,
        renderer: AirPlayRenderer,
        local_ip: IpAddr,
        hub: &crate::http_server::StreamHub,
    ) -> Result<ActiveSession, AttemptError> {
        let (start_volume, adopt_volume_up_to) = self.airplay_start_volume(&renderer.stable_id());
        let volume_limit = self.volume_limit(&renderer.stable_id()).or_else(|| crate::engine::cancel::binding().and_then(|b| self.volume_limit(b.speaker.as_str()))).map(u32::from);
        match transport {
            Transport::RaopLegacy => {
                let samples_rx = hub.subscribe();
                let stable_id = renderer.stable_id();
                // Nothing stored for a speaker goes to a newcomer: only a
                // password typed for it, once.
                let stored = !renderer.is_newcomer();
                let (password, entered) = self.airplay_password_for(&renderer);
                let delay = self.delay_for_airplay(&renderer);
                let latency_ms = delay.latency_ms;
                let (mfi_encryption, uncompressed_alac, opener_hint) = {
                    let uc = self.user_config.lock().unwrap();
                    (
                        uc.airplay_mfi_encryption,
                        uc.airplay_uncompressed_alac,
                        uc.speaker_settings.get(&stable_id).and_then(|s| s.airplay_opener).filter(|_| stored),
                    )
                };
                // The receiver's other announced addresses, tried in turn
                // when the TCP connection can't be made.
                let lan = crate::discovery_net::LanTargets::current();
                let routes = crate::airplay::session::routes_for(
                    &renderer,
                    crate::airplay::session::Route { receiver: renderer.ip, local: local_ip },
                    |a| crate::airplay::discovery::may_contact(a, &lan),
                    |a| self.local_ip_toward(a).ok(),
                );
                // A connect that takes long says what it waits for, in
                // the notice the connecting banner clears when it ends.
                let name = renderer.friendly_name.clone();
                let notice = |detail: &str| self.record_error(format!("{}{} — {}", STILL_CONNECTING_PREFIX, name, detail));
                let session = AirPlaySession::start_with_notices(
                    AirPlaySessionConfig {
                        family: self.airplay_route(&renderer).family,
                        loss_history: self.delay.loss_history.clone(),
                        legacy_sync_depth: delay.legacy_sync_depth,
                        renderer,
                        routes,
                        samples_rx,
                        initial_volume: Some(start_volume),
                        initially_muted: self.vsync.is_muted(),
                        volume_limit,
                        adopt_volume_up_to,
                        timeouts: crate::airplay::session::RaopTimeouts::STANDARD,
                        mfi_encryption,
                        uncompressed_alac,
                        password,
                        latency_ms,
                        opener_hint,
                    },
                    &notice,
                );
                // Start with the opener that worked last time, until it fails.
                let remembered = crate::airplay::session::next_opener_memory(session.as_ref().ok().map(|s| s.opener()));
                if stored && remembered != opener_hint {
                    let mut settings = self.speaker_settings(&stable_id);
                    settings.airplay_opener = remembered;
                    self.set_speaker_settings(&stable_id, settings);
                }
                if let Some(s) = session.as_ref().err().and_then(|e| e.downcast_ref::<crate::airplay::session::SignInNeeded>()) {
                    if matches!(s.why, crate::airplay::rtsp::SignIn::PasswordNeeded | crate::airplay::rtsp::SignIn::PasswordRejected) {
                        self.airplay_asked_password.lock().unwrap().insert(stable_id.clone());
                        if let Some(job) = crate::engine::cancel::binding() {
                            let _ = job.password_rejected.set(entered);
                        }
                    }
                }
                let session = session.map_err(|e| AttemptError::Other(format!("{:#}", e)))?;
                self.delay.note_raop_minimum(&stable_id, session.receiver_min_ms());
                // Up: RECORD answered, any password accepted.
                if let Some(d) = self.airplay_discovery.as_deref() {
                    d.note_session(&session.renderer);
                }
                Ok(ActiveSession::AirPlay(session))
            }
            Transport::AirPlay2 => {
                let stable_id = renderer.stable_id();
                // Nothing stored for a speaker goes to a newcomer.
                let own = !renderer.is_newcomer();
                let delay = self.delay_for_airplay(&renderer);
                // The speaker's record keeps it off the buffered stream it
                // couldn't take (see REMEMBER_BUFFERED_REFUSAL).
                let route = self.airplay_route(&renderer);
                let buffered_refused_before = route.buffered_refused;
                let (stored, preferred_clock) = {
                    let uc = self.user_config.lock().unwrap();
                    (
                        uc.airplay_pairings.get(&stable_id).filter(|_| own).cloned(),
                        uc.speaker_settings.get(&stable_id).filter(|_| own).and_then(|s| s.airplay_clock_mode),
                    )
                };
                let preferred_clock = crate::airplay::evidence::next_homepod_clock(
                    if own { None } else { self.airplay_evidence(&stable_id) }, preferred_clock,
                );
                // Parsed before anything is dialled: a damaged entry is the
                // config's fault, not a refusal from the receiver.
                let stored_pairing = match stored.as_ref().map(StoredPairing::parse).transpose() {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("the stored pairing for {} can't be used: {:#}", stable_id, e);
                        return Err(AttemptError::NeedsPin(PinReason::Damaged(format!("{:#}", e))));
                    }
                };
                let addr = renderer.ip;
                let clock_observer = self.homepod_clock_observer(&renderer);
                let samples_rx = hub.subscribe();
                match AirPlay2Session::start(AirPlay2SessionConfig {
                    family: route.family,
                    prior_need_ms: self.delay.need(&stable_id),
                    loss_history: self.delay.loss_history.clone(),
                    legacy_sync_depth: delay.legacy_sync_depth,
                    renderer,
                    local_ip,
                    samples_rx,
                    initial_volume: Some(start_volume),
                    initially_muted: self.vsync.is_muted(),
                    volume_limit,
                    adopt_volume_up_to,
                    prefer_realtime: route.prefer_realtime,
                    latency_ms: delay.latency_ms,
                    stored_pairing,
                    homepod_realtime: delay.homepod_realtime,
                    homepod_latency_ms: delay.homepod_latency_ms,
                    buffered_refused_before,
                    preferred_clock,
                    clock_observer,
                }) {
                    Ok(session) => {
                        if let Some(d) = self.airplay_discovery.as_deref() {
                            d.note_session(&session.renderer);
                        }
                        // What the HomePods said they need sets their floor
                        // on the connects after this one.
                        if let Some(need) = session.need_for_next_session() {
                            self.delay.note_need(&stable_id, need);
                        }
                        Ok(ActiveSession::AirPlay2(session))
                    }
                    Err(e) => Err(ap2_attempt_error(e, addr)),
                }
            }
        }
    }

    fn pair_for_job(self: &Arc<Self>, id: String, name: String) -> Result<(), String> {
        check_job()?;
        let (paired, result) = std::sync::mpsc::channel();
        let job = crate::engine::cancel::binding();
        let phase = job.as_ref().and_then(|j| j.pairing.as_ref());
        if let Some(report) = phase { report(true); }
        let end = Instant::now() + Duration::from_millis(crate::engine::place::numbers::PICK_CODE_MS);
        let cancelled = self.begin_pin_pairing(id, name, Some(paired)).ok_or(CODE_WINDOW_CLOSED)?;
        loop {
            check_job()?;
            if cancelled.load(Ordering::Acquire) || self.is_shutting_down() || Instant::now() >= end {
                cancelled.store(true, Ordering::Release);
                return Err(CODE_WINDOW_CLOSED.into());
            }
            match result.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => {
                    if let Some(report) = phase { report(false); }
                    return check_job();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(CODE_WINDOW_CLOSED.into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Launch a one-time HomeKit PIN pairing ceremony for an AP2 receiver
    /// that refused transient pairing (Apple TV with access control).
    ///
    /// Sequencing mirrors OwnTone's PIN flow: one connection sends
    /// `GET /info` (the canonical opener — some receivers initialise
    /// per-connection state on it) + `/pair-pin-start`, then closes —
    /// OwnTone likewise ends the pin-start session; the PIN stays on the
    /// receiver's screen. When the user has typed the PIN (delivered by
    /// the GUI via [`submit_pin`]; 2-minute window), pair-setup M1–M6 runs
    /// on a **fresh** connection — OwnTone creates a new session at
    /// PIN-entry time too, and a socket parked idle for minutes may have
    /// been reaped by the receiver. On success the credentials are stored
    /// and we reconnect, which pair-verifies and streams.
    ///
    /// A local speaker pick or a test chime from the window can ask for the PIN.
    ///
    /// [`submit_pin`]: App::submit_pin
    fn begin_pin_pairing(self: &Arc<Self>, id: String, name: String, paired: Option<std::sync::mpsc::Sender<()>>) -> Option<Arc<AtomicBool>> {
        let picks_seen = self.user_pick_count();
        let cancelled = Arc::new(AtomicBool::new(false));
        // Reserve the single ceremony slot; holding it also blocks
        // re-selects of this device (see select_speaker_opts).
        {
            let mut slot = self.pin_ceremony.lock().unwrap();
            if crate::engine::cancel::cancelled() { return None; }
            if let Some(existing) = slot.as_ref() {
                if existing.id == id && !existing.ended() { return None; }
                existing.cancelled.store(true, Ordering::Release);
            }
            *slot = Some(PinCeremonyState {
                job: crate::engine::cancel::binding(),
                id: id.clone(),
                name: name.clone(),
                stage: PinStage::Starting,
                cancelled: cancelled.clone(),
                code_try: None,
            });
        }
        let guard = CeremonyGuard(self.clone(), cancelled.clone());

        let Some(renderer) = self.find_airplay_renderer(&id) else {
            self.record_error(format!("Can't pair {} — it's no longer discovered.", name));
            return None;
        };
        let local_ip = match self.local_ip_toward(renderer.ip) {
            Ok(ip) => ip,
            Err(e) => {
                self.record_error(format!("Can't pair {}: {}", name, e));
                return None;
            }
        };

        let cancellation = cancelled.clone();
        let job = crate::engine::cancel::binding();
        let app = self.clone();
        std::thread::Builder::new()
            .name("stream-to-speaker-ap2-pair".into())
            .spawn(move || {
                let _scope = job.as_ref().map(|j| j.enter());
                let _asking = crate::engine::cancel::asking_speaker();
                let guard = guard;
                let port = renderer.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT);

                // Connection 1: ask the receiver to display its PIN. A
                // fresh connection each time: after a wrong code, and when
                // the person asks for a new one, it is asked again.
                let check_ceremony = || {
                    if cancelled.load(Ordering::Acquire) { return Err(anyhow!(SUPERSEDED)); }
                    check_job().map_err(anyhow::Error::msg)
                };
                let show_code = || -> Result<()> {
                    check_ceremony()?;
                    let mut rtsp = Ap2Rtsp::connect(renderer.ip, port, local_ip, Duration::from_secs(5))?;
                    check_ceremony()?;
                    if let Err(e) = rtsp.get_info() {
                        debug!("pairing GET /info failed (continuing): {:#}", e);
                    }
                    check_ceremony()?;
                    rtsp.pin_start()
                };
                let mut wrong_code = None;
                loop {
                    if cancelled.load(Ordering::Acquire) || check_job().is_err() { return; }
                    // The dialog says when the TV didn't show a code, and offers to ask again.
                    let shown = show_code().map_err(|e| {
                        info!("{} didn't show a code: {:#}.{}", name, e, forget_pairing_hint(&name, app.has_airplay_pairing(&id)));
                    }).is_ok();
                    let (answers, rx) = crossbeam_channel::bounded(1);
                    let now = Instant::now();
                    {
                        let mut slot = app.pin_ceremony.lock().unwrap();
                        let Some(state) = slot.as_mut().filter(|s| Arc::ptr_eq(&s.cancelled, &cancelled)) else { return };
                        state.code_try = match wrong_code {
                            Some(true) => Some(CodeTry::Wrong { shown }),
                            None if shown => None,
                            _ => Some(CodeTry::NewCode { shown }),
                        };
                        state.stage = PinStage::AwaitingPin { answers, expires: now + Duration::from_secs(120) };
                    }
                    // The code on the TV expires before the person's request does.
                    let idle_end = now + Duration::from_secs(600);
                    let pin = loop {
                        if cancelled.load(Ordering::Acquire) || check_job().is_err() || app.is_shutting_down() { return; }
                        if job.is_none() && Instant::now() >= idle_end {
                            app.record_error(format!("PIN entry for {} timed out — select it again to retry.", name));
                            return;
                        }
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(PinAnswer::Code(pin)) => break Some(pin),
                            Ok(PinAnswer::NewCode) => break None,
                            Ok(PinAnswer::Cancel) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        }
                    };
                    let Some(pin) = pin else { wrong_code = Some(false); continue };

                    // Stage is Pairing now (submit_pin flipped it). Claim
                    // the "Connecting…" banner while pair-setup runs so
                    // competing selects are refused (best-effort — if
                    // another connect owns it, proceed without).
                    let claimed_banner = {
                        let mut c = app.connecting.lock().unwrap();
                        if c.is_none() {
                            *c = Some(format!("{} (pairing)", name));
                            true
                        } else {
                            false
                        }
                    };

                    // Connection 2 — fresh, at PIN-entry time. The pairing
                    // identity is per-install and persistent: re-pairing
                    // with the same controller id REPLACES the accessory's
                    // stored pairing record instead of leaking one of its
                    // finite pairing slots per ceremony.
                    let (ctrl_id, ctrl_seed_hex) = app.airplay_controller_identity();
                    let setup = (|| -> Result<PairingCredentials> {
                        check_ceremony()?;
                        let mut rtsp =
                            Ap2Rtsp::connect(renderer.ip, port, local_ip, Duration::from_secs(5))?;
                        check_ceremony()?;
                        if let Err(e) = rtsp.get_info() {
                            debug!("pairing GET /info failed (continuing): {:#}", e);
                        }
                        check_ceremony()?;
                        rtsp.pair_setup_pin(pin.trim(), &ctrl_id, &ctrl_seed_hex)
                    })();
                    if claimed_banner {
                        *app.connecting.lock().unwrap() = None;
                    }

                    let ended = cancelled.load(Ordering::Acquire) || check_job().is_err();
                    match setup {
                        // The code was typed: the pairing is kept even when
                        // nobody waits for it any more.
                        Ok(creds) => {
                            if !app.store_airplay_pairing(&id, creds) {
                                app.record_error(format!(
                                    "Paired with {name}, but the pairing can't be saved with the \
                                     settings: the PIN will be asked for again after the app restarts."
                                ));
                            }
                            info!("AirPlay 2: paired {}", name);
                            // Release the ceremony slot BEFORE reconnecting —
                            // the select guard refuses selects for the
                            // pairing device while the slot is held.
                            drop(guard);
                            if ended {
                                return;
                            }
                            if let Some(paired) = paired {
                                let _ = paired.send(());
                                return;
                            }
                            app.play_after_pairing(&id, picks_seen);
                            return;
                        }
                        Err(_) if ended => return,
                        // A wrong code: the device is asked for a new one,
                        // and the window waits for it.
                        Err(e) if format!("{e:#}").contains("wrong PIN") => {
                            info!("the code for {} didn't work: {:#}; asking it for a new one", name, e);
                            wrong_code = Some(true);
                            let mut slot = app.pin_ceremony.lock().unwrap();
                            let Some(s) = slot.as_mut().filter(|s| Arc::ptr_eq(&s.cancelled, &cancelled)) else { return };
                            s.stage = PinStage::Starting;
                        }
                        Err(e) => {
                            app.record_error(format!(
                                "Pairing {} failed: {:#} (check the PIN and try again).{}",
                                name,
                                e,
                                forget_pairing_hint(&name, app.has_airplay_pairing(&id))
                            ));
                            return;
                        }
                    }
                }
            })
            .ok().map(|_| cancellation)
    }

    pub(crate) fn play_after_pairing(self: &Arc<Self>, id: &str, picks_seen: u64) {
        if let Some(sink) = self.command_sink.get() {
            if self.user_pick_count() == picks_seen {
                let _ = sink(crate::model::Surface::Panel, crate::model::Command::PlayAfterPairing {
                    speaker: crate::model::SpeakerId::new(id), picks_seen,
                });
            }
            return;
        }
        // The original connect may still hold the connecting slot.
        for _ in 0..300 {
            if self.is_shutting_down() { return; }
            if self.connecting.lock().unwrap().is_none() { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.select_speaker_async_opts(id, false, false);
    }

    /// What the last code typed for the pairing in flight, or the last ask
    /// for a new code, came to; None before either.
    pub fn pin_code_try(&self) -> Option<CodeTry> {
        self.pin_ceremony.lock().unwrap().as_ref().and_then(|s| s.code_try)
    }

    /// Ask the device that is being paired to show a new code (*Show a new
    /// code on Den TV*). False when no pairing waits for a code.
    pub fn ask_for_new_code(&self, id: &str) -> bool {
        self.answer_pin(id, PinAnswer::NewCode)
    }

    /// The persistent per-install HomeKit controller identity (pairing id
    /// + Ed25519 seed, hex), generated once and reused for every PIN
    /// ceremony — pairing again with the same controller id replaces the
    /// accessory's stored record instead of consuming another of its
    /// finite pairing slots.
    fn airplay_controller_identity(&self) -> (String, String) {
        let mut uc = self.user_config.lock().unwrap();
        if let (Some(id), Some(seed)) = (
            uc.airplay_controller_id.clone(),
            uc.airplay_controller_seed_hex.clone(),
        ) {
            return (id, seed);
        }
        let (id, seed) = crate::airplay::hap_pairing::generate_controller_identity();
        uc.airplay_controller_id = Some(id.clone());
        uc.airplay_controller_seed_hex = Some(seed.clone());
        uc.save();
        (id, seed)
    }

    /// Persist HomeKit pairing credentials for a device id (never under a
    /// newcomer's id). Whether it was saved: a pairing that isn't needs
    /// the PIN again after the app restarts.
    pub fn store_airplay_pairing(&self, id: &str, creds: PairingCredentials) -> bool {
        if crate::airplay::discovery::is_instance_id(id) {
            debug!("not storing a pairing under {id}: it names a receiver announcing another speaker's identity");
            return false;
        }
        {
            let mut uc = self.user_config.lock().unwrap();
            uc.airplay_pairings.insert(id.to_string(), creds);
            uc.save();
        }
        !self.settings_unsaved()
    }

    /// Whether this PC has a stored PIN pairing with device `id`. The
    /// device's ⚙ settings then offer to forget it, whichever speaker is
    /// saved: the pairing belongs to that device, and the saved speaker
    /// may be another one (or none).
    pub fn has_airplay_pairing(&self, id: &str) -> bool {
        self.user_config.lock().unwrap().airplay_pairings.contains_key(id)
    }

    /// Forget the stored HomeKit pairing for a device id — only ever on the
    /// user's request. No answer from the network deletes a stored pairing
    /// (none is authenticated), and a new PIN pairing replaces it, so this
    /// is the way out for a device that stopped asking for one. A live
    /// session keeps its keys; the next connect pairs from scratch.
    pub fn forget_airplay_pairing(&self, id: &str) {
        info!("forgetting the stored AirPlay pairing for {} at the user's request", id);
        let mut uc = self.user_config.lock().unwrap();
        if uc.remove_airplay_pairing(id) {
            uc.save();
        }
    }

    /// The local address to give a speaker at `peer`: `--advertise-ip` when
    /// set, else a specific `--bind` address, else the address Windows
    /// would send from to reach `peer`, so a
    /// speaker on a second NIC is not handed a VPN or other-subnet address.
    pub fn local_ip_toward(&self, peer: IpAddr) -> Result<IpAddr, String> {
        if let Some(ip) = self.config.advertise_ip {
            return Ok(ip);
        }
        // `--bind` to a specific address: the HTTP server only listens
        // there, so that is the address speakers must be given.
        let bind_ip = self.config.bind.ip();
        if !bind_ip.is_unspecified() {
            return Ok(bind_ip);
        }
        route_source_ip(peer).ok_or_else(|| format!("this PC has no network route to {}", peer))
    }

    /// The address that names this PC to other devices now (it follows
    /// network changes; see [`this_pc_address_from`]).
    pub fn this_pc_address(&self) -> IpAddr {
        let adapter = match &*self.discovery_scope.lock().unwrap() {
            Resolved::Active { ip, .. } => Some(*ip),
            _ => None,
        };
        this_pc_address_from(
            self.config.advertise_ip,
            self.config.bind.ip(),
            adapter,
            || {
                let speaker = self.session.lock().unwrap().as_ref().map(|s| s.ip());
                speaker.filter(|ip| !ip.is_unspecified()).and_then(route_source_ip)
            },
            default_route_ip,
            first_local_ipv4,
        )
    }

    /// The device a PIN ceremony is currently pairing (any stage), if one
    /// is in flight.
    fn pin_pairing_device(&self) -> Option<(String, String)> {
        self.pin_ceremony
            .lock()
            .unwrap()
            .as_ref()
            .filter(|s| !s.ended())
            .map(|s| (s.id.clone(), s.name.clone()))
    }

    /// GUI: the (id, name) of a PIN pairing ceremony awaiting the user's
    /// PIN, or None. The GUI shows a modal while this is Some (only the
    /// AwaitingPin stage — while the receiver hasn't shown a PIN yet, or
    /// pair-setup is already running, there is nothing to type).
    pub fn pending_pin_pairing(&self) -> Option<(String, String)> {
        let guard = self.pin_ceremony.lock().unwrap();
        match guard.as_ref() {
            Some(s) if !s.ended() && matches!(s.stage, PinStage::AwaitingPin { .. }) => {
                Some((s.id.clone(), s.name.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn pairing_code_ask(&self) -> Option<crate::settings::port::CodeAsk> {
        use crate::settings::port::{CodeAsk, CodeStage};
        let slot = self.pin_ceremony.lock().unwrap();
        let state = slot.as_ref()?;
        if state.ended() { return None; }
        let (stage, seconds_left) = match &state.stage {
            PinStage::Starting => (CodeStage::Starting, None),
            PinStage::Pairing => (CodeStage::Checking, None),
            PinStage::AwaitingPin { expires, .. } => {
                let left = expires.saturating_duration_since(Instant::now());
                match state.code_try {
                    Some(CodeTry::Wrong { shown: false } | CodeTry::NewCode { shown: false }) => (CodeStage::NoAnswer, None),
                    _ if left.is_zero() => (CodeStage::TimedOut, None),
                    last => {
                        let stage = if matches!(last, Some(CodeTry::Wrong { .. })) { CodeStage::Wrong } else { CodeStage::Showing };
                        (stage, Some(left.as_millis().div_ceil(1000) as u32))
                    }
                }
            }
        };
        Some(CodeAsk { id: state.id.clone(), name: state.name.clone(), stage, seconds_left })
    }

    /// GUI: deliver the entered PIN (`Some`) or cancel the ceremony
    /// (`None`). Wakes the parked ceremony thread. Returns false when no
    /// ceremony was awaiting a PIN (it expired or was never started) —
    /// the caller should tell the user to re-select the speaker, since a
    /// PIN typed into a stale modal would otherwise vanish silently.
    pub fn submit_pin(&self, id: &str, pin: Option<String>) -> bool {
        self.answer_pin(id, pin.map_or(PinAnswer::Cancel, PinAnswer::Code))
    }

    /// Give the pairing waiting for its code `answer`.
    fn answer_pin(&self, id: &str, answer: PinAnswer) -> bool {
        let mut guard = self.pin_ceremony.lock().unwrap();
        let Some(state) = guard.as_mut().filter(|s| s.id == id && !s.ended()) else {
            return false;
        };
        let next = match answer {
            PinAnswer::Code(_) => Some(PinStage::Pairing),
            PinAnswer::NewCode => Some(PinStage::Starting),
            PinAnswer::Cancel => {
                info!("PIN pairing for {} cancelled by user", state.name);
                state.cancelled.store(true, Ordering::Release);
                None
            }
        };
        // The dialog offers no code to enter or renew while it asks the TV
        // or checks a code. A code or renewal arriving then changes nothing.
        let PinStage::AwaitingPin { answers, .. } = &state.stage else { return true };
        // The ceremony checks for a cancel by itself too.
        if answers.try_send(answer).is_err() {
            return next.is_none();
        }
        if let Some(stage) = next {
            state.stage = stage;
        }
        true
    }

    /// Current speaker-side volume (0-100) if known: None until a level
    /// came from the Windows slider, the window's slider or a speaker.
    pub fn current_volume(&self) -> Option<u32> {
        self.vsync.current_level()
    }

    /// The window's volume slider set `level`. Sets the window's level and
    /// the Windows slider, and queues the level for the bound speaker's
    /// volume thread (see [`SpeakerControl`]), so the caller doesn't
    /// block. Moving the slider unmutes, as the Windows volume slider
    /// does. The bound session applies the level.
    pub fn set_speaker_volume(&self, level: u32) {
        self.apply_speaker_level(level, true);
    }

    pub(crate) fn apply_speaker_level(&self, level: u32, unmute: bool) {
        if !self.speaker_volume_controllable() {
            return;
        }
        let level = (level.min(100) as u8).min(self.bound_limit().unwrap_or(100)) as u32;
        let unmute = unmute && self.vsync.is_muted();
        if unmute {
            self.vsync.note_muted(false);
        }
        // Update the level at once so the slider doesn't snap back while
        // the network call is in flight, and move the Windows slider with
        // it: the speaker's report of this level is an echo, so it won't,
        // and the next Windows key press would otherwise step from the old
        // Windows level.
        if self.vsync.window_changed(level) || unmute {
            push_windows_level(&self.windows_volume, level, self.vsync.is_muted());
        }
        // Level first: on AirPlay an unmute restores the session's level,
        // which is then already the new one.
        self.speaker_control.send(SpeakerCommand::Volume(level));
        if unmute {
            self.send_to_speaker(SpeakerCommand::Mute(false));
        }
    }

    /// The bound session can change the speaker’s level.
    pub fn speaker_volume_controllable(&self) -> bool {
        self.session.lock().unwrap().as_ref().is_some_and(ActiveSession::has_volume_control)
    }

    /// App starting level and, when there is no newer app choice, the
    /// maximum at which to adopt a level the receiver reports.
    fn airplay_start_volume(&self, id: &str) -> (u32, Option<u32>) {
        let cfg = self.user_config.lock().unwrap();
        let settings = cfg.speaker_settings.get(id);
        let job = crate::engine::cancel::binding();
        let speaker = job.as_ref()
            .filter(|_| !crate::airplay::discovery::is_instance_id(id))
            .map(|job| job.speaker.clone())
            .unwrap_or_else(|| crate::model::SpeakerId::new(id));
        let limit = settings.and_then(|s| s.volume_limit)
            .or_else(|| cfg.speaker_settings.get(speaker.as_str()).and_then(|s| s.volume_limit)).unwrap_or(100);
        if let Some(level) = crate::engine::cancel::welcome_level() {
            return (u32::from(level.min(limit)), None);
        }
        let mut level = settings.and_then(|s| s.level);
        let mut at = settings.and_then(|s| s.level_at);
        if let Some(kept) = cfg.sound_place.as_ref().and_then(|place| place.levels.get(&speaker)) {
            let kept_at = (kept.at.0.max(0) as u64) / 1000;
            if at.is_none_or(|saved_at| kept_at >= saved_at) {
                level = Some(kept.level);
                at = Some(kept_at);
            }
        }
        let now = unix_seconds();
        let recent = level.is_some() && at.is_some_and(|at| now.saturating_sub(at) <= LEVEL_KEPT_FOR.as_secs());
        (start_level(level, at, now, Some(limit)) as u32, (!recent).then_some(u32::from(limit)))
    }

    /// A fixed-volume player starts at full scale until the app has a level for it.
    pub(crate) fn sendspin_start_level(&self, id: &str) -> u8 {
        let cfg = self.user_config.lock().unwrap();
        let saved = cfg.speaker_settings.get(id);
        let limit = saved.and_then(|s| s.volume_limit);
        let kept = cfg.sound_place.as_ref().and_then(|p| p.levels.get(&crate::model::SpeakerId::new(id)));
        if let Some(kept) = kept {
            start_level(Some(kept.level), Some(kept.at.0.max(0) as u64 / 1000), unix_seconds(), limit)
        } else if let Some(s) = saved.filter(|s| s.level.is_some()) {
            start_level(s.level, s.level_at, unix_seconds(), limit)
        } else {
            limit.unwrap_or(100).min(100)
        }
    }

    /// The speaker bound as session `session_number` is at `level` as
    /// its session starts: show it in the window and on the Windows
    /// slider, unless another speaker has been bound since or a level was
    /// set for this one meanwhile. Above its *Maximum volume from this
    /// PC*, it is set to that maximum: the maximum caps every start.
    fn speaker_level_on_connect(&self, session_number: u64, level: u32) {
        if self.speaker_control.session_number() != session_number {
            return;
        }
        if let Some(limit) = self.bound_limit().filter(|l| level > *l as u32) {
            info!("the speaker started at {} above its maximum: {}", level, limit);
            self.apply_speaker_level(limit as u32, false);
            return;
        }
        if let Some(level) = self.vsync.speaker_connected(level) {
            info!("speaker -> windows: volume {} (as the session started)", level);
            push_windows_level(&self.windows_volume, level, self.vsync.is_muted());
        }
    }

    /// Register how to set the Windows slider (the driver's volume push).
    /// The first registration wins.
    pub fn set_windows_volume_push(&self, push: impl Fn(i32, bool) -> Result<()> + Send + Sync + 'static) {
        let _ = self.windows_volume.driver.set(Box::new(push));
    }

    /// The speaker reported its level or mute (a Sonos event): Windows'
    /// slider follows, by whichever way the app moves it, unless this is
    /// the echo of the app's own change.
    /// A level a speaker reported in an event: it moves Windows' slider
    /// only when it came on the bound session's own volume subscription
    /// (see [`Self::note_transport`]); a speaker played before, whose
    /// subscription ends a moment after a switch, doesn't move it.
    pub fn speaker_reported_level(&self, volume: Option<u32>, mute: Option<bool>) {
        let mute = {
            let session = self.session.lock().unwrap();
            let speaker = match session.as_ref() {
                Some(ActiveSession::Upnp(s)) => Some(s),
                _ => None,
            };
            if let Some((sid, from)) = crate::gena::delivery() {
                if speaker.and_then(|s| s.gena.sid()).as_deref() != Some(sid.as_str()) {
                    debug!("volume event from {from} on a subscription of no session bound now: ignored");
                    return;
                }
            }
            if let Some(s) = speaker {
                if let Some(level) = volume { s.samples.reported(level); }
                mute.map(|reported| s.samples.reported_mute(reported))
            } else {
                mute
            }
        };
        if let Some((mb, muted)) = self.vsync.speaker_event(volume, mute) {
            push_windows_level(&self.windows_volume, crate::volume_sync::millibels_to_sonos(mb), muted);
        }
    }

    /// Move Windows' slider for the app's output through `set` (level
    /// 0–100, muted) from now on, instead of the driver's push. The first
    /// registration wins.
    pub fn set_windows_level_through(&self, set: impl Fn(u32, bool) + Send + Sync + 'static) {
        self.try_windows_level_through(move |level, muted| { set(level, muted); true });
    }

    /// Fall back to the driver when Windows has no active endpoint for this change.
    /// `set` says whether it took the level over; one it took over and
    /// Windows then didn't take comes back through
    /// [`Self::windows_level_written`].
    pub(crate) fn try_windows_level_through(&self, set: impl Fn(u32, bool) -> bool + Send + Sync + 'static) {
        let _ = self.windows_volume.endpoint.set(Box::new(set));
    }

    /// What Windows answered to a level written through its endpoint
    /// volume: the write is done only now. A level Windows didn't take goes
    /// through the driver, as one for which Windows has no endpoint does.
    /// Whether Windows took it.
    pub(crate) fn windows_level_written(&self, level: u32, muted: bool, answer: Result<(), String>) -> bool {
        match answer {
            Ok(()) => true,
            Err(e) => {
                debug!("Windows didn't take the level of the app's output ({e}): through the driver");
                push_windows_level_by_driver(&self.windows_volume, level, muted);
                false
            }
        }
    }

    /// Mute or unmute the bound speaker from the app, as
    /// [`Self::set_speaker_volume`] sets its level.
    pub fn set_speaker_muted(&self, muted: bool) {
        let Some(control) = self.session.lock().unwrap().as_ref().and_then(ActiveSession::volume_control) else { return };
        control.samples().mute(muted);
        self.vsync.note_muted(muted);
        if let Some(level) = self.vsync.current_level() {
            push_windows_level(&self.windows_volume, level, muted);
        }
        self.speaker_control.send(SpeakerCommand::Mute(muted));
    }

    /// Queue a volume or mute change from Windows for the bound speaker.
    /// Returns at once; the send happens on the volume thread.
    pub fn send_to_speaker(&self, cmd: SpeakerCommand) {
        if let SpeakerCommand::Mute(muted) = cmd {
            if let Some(control) = self.session.lock().unwrap().as_ref().and_then(ActiveSession::volume_control) {
                control.samples().mute(muted);
            }
        }
        // Above the speaker's limit: the limit goes to the speaker, and
        // Windows' slider springs back to it.
        if let (SpeakerCommand::Volume(level), Some(limit)) = (&cmd, self.bound_limit()) {
            if *level > limit as u32 {
                push_windows_level(&self.windows_volume, limit as u32, self.vsync.is_muted());
                self.speaker_control.send(SpeakerCommand::Volume(limit as u32));
                return;
            }
        }
        self.speaker_control.send(cmd);
    }

    // -------------------------------------------------------------------
    // Discovery network (adapter selection)
    // -------------------------------------------------------------------

    /// Start SSDP (every `ssdp_interval`) and mDNS discovery on the saved
    /// adapter choice, plus the monitor that pauses / resumes them as that
    /// adapter goes down and comes back.
    pub fn start_discovery(self: &Arc<Self>, ssdp_interval: Duration) {
        self.search_restarted();
        let adapters = discovery_net::list_adapters();
        let resolved = self.resolve_scope(&adapters);
        info!("discovery: {:?}", resolved);
        *self.adapters_cache.lock().unwrap() = adapters;
        *self.discovery_scope.lock().unwrap() = resolved.clone();

        if let Some(d) = self.discovery.clone() {
            let weak = Arc::downgrade(self);
            let scope: crate::ssdp::ScopeFn = Arc::new(move || {
                weak.upgrade().map(|a| a.ssdp_scope()).unwrap_or(SearchScope::Paused)
            });
            // Each search's Sonos systems are followed until the next.
            let weak = Arc::downgrade(self);
            let after = Box::new(move || {
                if let Some(app) = weak.upgrade() {
                    app.follow_topology();
                }
            });
            crate::ssdp::spawn_discovery(d, ssdp_interval, scope, after);
        }
        if let Some(state) = self.airplay_discovery.clone() {
            let found = state.clone();
            let ctl = MdnsController::new(
                "AirPlay",
                move |d| crate::airplay::discovery::spawn_airplay_discovery_on(found.clone(), d),
                move || state.clear(),
            );
            if let Err(e) = ctl.apply(&resolved) {
                self.note_discovery_failure(&e);
            }
            *self.mdns.lock().unwrap() = Some(ctl);
        }

        let app = self.clone();
        std::thread::Builder::new()
            .name("stream-to-speaker-netwatch".into())
            .spawn(move || {
                while app.sleep_unless_shutdown(Duration::from_secs(2)) {
                    app.refresh_discovery_scope();
                }
            })
            .ok();
    }

    /// The AirPlay browse couldn't start. Said once per failure; the
    /// network check retries quietly.
    fn note_discovery_failure(&self, e: &anyhow::Error) {
        let mut error = self.discovery_error.lock().unwrap();
        if error.is_some() {
            debug!("AirPlay discovery: still failing to start: {:#}", e);
            return;
        }
        let msg = format!(
            "AirPlay speaker discovery couldn't start ({:#}). It will keep trying. AirPlay \
             speakers can still be added by address.",
            e
        );
        self.record_error(msg.clone());
        *error = Some(msg);
    }

    /// Why AirPlay speaker discovery isn't running, if it couldn't start.
    pub(crate) fn airplay_discovery_error(&self) -> Option<String> {
        self.discovery_error.lock().unwrap().clone()
    }

    /// Sets why AirPlay speaker discovery isn't running.
    #[cfg(test)]
    pub(crate) fn set_airplay_discovery_error(&self, error: Option<String>) {
        *self.discovery_error.lock().unwrap() = error;
    }

    /// Network check: try again to start an AirPlay browse that failed to
    /// start (nothing else restarts it while the adapter scope holds).
    fn retry_failed_airplay_discovery(&self, scope: &Resolved) {
        if self.discovery_error.lock().unwrap().is_none() {
            return;
        }
        if let Some(ctl) = self.mdns.lock().unwrap().as_ref() {
            match ctl.apply(scope) {
                Ok(()) => {
                    *self.discovery_error.lock().unwrap() = None;
                    if ctl.is_running() {
                        info!("AirPlay discovery: started");
                    }
                }
                Err(e) => self.note_discovery_failure(&e),
            }
        }
    }

    /// The saved adapter choice mapped onto `adapters`. A command-line pin
    /// (`--advertise-ip` / `--bind`) overrides it: SSDP then searches from
    /// that address and mDNS from every adapter, as before the choice
    /// existed.
    fn resolve_scope(&self, adapters: &[NetAdapter]) -> Resolved {
        if self.config.ssdp_iface.is_some() {
            return Resolved::All;
        }
        let selected = self.user_config.lock().unwrap().discovery_adapter.clone();
        discovery_net::resolve(selected.as_ref(), adapters)
    }

    /// Discovery's adapter scope as last applied.
    pub(crate) fn current_discovery_scope(&self) -> Resolved {
        self.discovery_scope.lock().unwrap().clone()
    }

    /// Where SSDP searches right now.
    pub fn ssdp_scope(&self) -> SearchScope {
        if let Some(ip) = self.config.ssdp_iface {
            return SearchScope::Iface(ip);
        }
        match &*self.discovery_scope.lock().unwrap() {
            Resolved::All => SearchScope::All,
            Resolved::Active { ip, .. } => SearchScope::Iface(*ip),
            Resolved::Paused { .. } => SearchScope::Paused,
        }
    }

    /// Re-check the adapters and apply any change of scope: restart mDNS
    /// (AirPlay and Sendspin) on the new interface set (or stop it while
    /// paused), forget what was found on the old network, and search again.
    /// Otherwise retry an AirPlay or Sendspin browse that failed to start.
    fn refresh_discovery_scope(self: &Arc<Self>) {
        let _serial = self.scope_apply.lock().unwrap();
        let adapters = discovery_net::list_adapters();
        let new = self.resolve_scope(&adapters);
        let active = |list: &[NetAdapter]| list.iter().filter_map(|a| Some((a.key.clone(), a.usable_ipv4()?))).collect::<Vec<_>>();
        let mut cache = self.adapters_cache.lock().unwrap();
        let networks_changed = new == Resolved::All && active(&cache) != active(&adapters);
        *cache = adapters;
        drop(cache);
        let old = std::mem::replace(&mut *self.discovery_scope.lock().unwrap(), new.clone());
        let changed_network = std::mem::take(&mut self.search_status.lock().unwrap().network_changed);
        if old == new && !networks_changed {
            if changed_network && !matches!(new, Resolved::Paused { .. }) {
                self.trigger_rescan();
            }
            self.retry_failed_airplay_discovery(&new);
            self.retry_failed_sendspin_discovery();
            return;
        }
        self.search_restarted();
        match &new {
            Resolved::All => info!("discovery: searching on every adapter"),
            Resolved::Active { name, ip } => info!("discovery: searching on {} ({})", name, ip),
            Resolved::Paused { name } => {
                warn!("discovery: paused — adapter {} is unavailable", name)
            }
        }
        if let Some(ctl) = self.mdns.lock().unwrap().as_ref() {
            match ctl.search(&new, true) {
                Ok(()) => *self.discovery_error.lock().unwrap() = None,
                Err(e) => self.note_discovery_failure(&e),
            }
        }
        self.search_sendspin(true);
        if let Some(d) = self.discovery.as_ref() {
            d.clear();
        }
        if !matches!(new, Resolved::Paused { .. }) {
            self.request_scan(false);
        }
    }

    /// Settings: the adapters to offer (as of the last check, at most a
    /// couple of seconds old).
    pub fn network_adapters(&self) -> Vec<NetAdapter> {
        self.adapters_cache.lock().unwrap().clone()
    }

    /// Sets the adapters the pages list.
    #[cfg(test)]
    pub(crate) fn set_network_adapters(&self, adapters: Vec<NetAdapter>) {
        *self.adapters_cache.lock().unwrap() = adapters;
    }

    pub fn discovery_net_status(&self) -> DiscoveryNetStatus {
        DiscoveryNetStatus {
            scope: self.discovery_scope.lock().unwrap().clone(),
            selected: self.user_config.lock().unwrap().discovery_adapter.clone(),
            pinned: self.config.ssdp_iface,
            error: {
                let airplay = self.discovery_error.lock().unwrap().clone();
                match (airplay, self.sendspin_discovery_error()) {
                    (Some(a), Some(s)) => Some(format!("{}\n{}", a, s)),
                    (a, s) => a.or(s),
                }
            },
        }
    }

    /// Persist a new adapter choice (`None` = every adapter) and apply it
    /// off the calling thread (restarting mDNS takes a moment).
    pub fn set_discovery_adapter(self: &Arc<Self>, choice: Option<SavedAdapter>) {
        {
            let mut uc = self.user_config.lock().unwrap();
            if uc.discovery_adapter == choice {
                return;
            }
            self.search_restarted();
            uc.discovery_adapter = choice;
            uc.save();
        }
        let app = self.clone();
        std::thread::Builder::new()
            .name("stream-to-speaker-netapply".into())
            .spawn(move || app.refresh_discovery_scope())
            .ok();
    }

    pub(crate) fn search_restarted(&self) -> Instant {
        self.search_status.lock().unwrap().restart()
    }

    pub(crate) fn discovery_network_changed(&self) {
        let mut status = self.search_status.lock().unwrap();
        status.restart();
        status.network_changed = true;
    }

    pub(crate) fn search_failed(&self, started: Instant, reason: String) {
        let mut status = self.search_status.lock().unwrap();
        if status.started == started {
            status.error = Some(reason);
        }
    }

    pub(crate) fn speaker_search_enabled(&self) -> bool {
        self.discovery.is_some() || self.airplay_discovery.is_some() || self.sendspin_search_enabled()
    }

    /// Refresh every enabled speaker search on the selected network.
    pub fn trigger_rescan(self: &Arc<Self>) {
        self.request_scan(true);
    }

    fn request_scan(self: &Arc<Self>, refresh_browsers: bool) {
        let discovery = self.discovery.clone();
        if discovery.is_none() && (!refresh_browsers || !self.speaker_search_enabled()) {
            return;
        }
        if refresh_browsers { self.rescan_browsers.store(true, Ordering::Release); }
        // Only one scan can publish results at a time.
        if self.rescan_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let scope = self.ssdp_scope();
        let Some(iface) = scope.iface() else {
            self.rescan_in_flight.store(false, Ordering::Release);
            if let Resolved::Paused { name } = &*self.discovery_scope.lock().unwrap() {
                self.record_error(format!(
                    "Speaker search is paused: the network adapter \"{}\" is unavailable. \
                     It resumes when the adapter is back; \"Search for speakers on\" under \
                     \"Speaker missing?\" chooses another.",
                    name
                ));
            }
            return;
        };
        let started = self.search_restarted();
        let app = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stream-to-speaker-rescan".to_string())
            .spawn(move || {
                if app.rescan_browsers.swap(false, Ordering::AcqRel) {
                    let _serial = app.scope_apply.lock().unwrap();
                    let scope = app.current_discovery_scope();
                    if let Some(ctl) = app.mdns.lock().unwrap().as_ref() {
                        match ctl.search(&scope, true) {
                            Ok(()) => *app.discovery_error.lock().unwrap() = None,
                            Err(e) => app.note_discovery_failure(&e),
                        }
                    }
                    app.search_sendspin(true);
                }
                if let Some(discovery) = discovery {
                    match crate::ssdp::discover_once(Duration::from_secs(3), iface, discovery.memory()) {
                        // Searched the old network; the scope moved meanwhile.
                        Ok(_) if app.ssdp_scope() != scope || app.search_status.lock().unwrap().started != started => {}
                        Ok(found) => {
                            let n = found.len();
                            info!("manual rescan: {} renderer(s) found", n);
                            discovery.replace(found);
                            app.follow_topology();
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            app.last_rescan_count.store(n, Ordering::Release);
                            app.last_rescan_finished_unix.store(now, Ordering::Release);
                        }
                        Err(e) => {
                            // A failed scan is not "no speakers found" —
                            // surface it as an error banner instead of the
                            // scan-complete label.
                            app.search_failed(started, e.to_string());
                        }
                    }
                }
                app.rescan_in_flight.store(false, Ordering::Release);
                let pending = app.rescan_browsers.load(Ordering::Acquire) || app.search_status.lock().unwrap().started != started;
                if pending && !app.is_shutting_down() && app.ssdp_scope().iface().is_some() {
                    app.trigger_rescan();
                }
            });
        if let Err(e) = spawned {
            // If the thread never started, nothing will clear the
            // in-flight flag — reset it here or every later rescan
            // would no-op at the swap guard above.
            self.rescan_in_flight.store(false, Ordering::Release);
            self.search_failed(started, e.to_string());
        }
    }

    /// Resync — drop the speaker's accumulated prebuffer.
    ///
    /// UPnP: Stop + Play, Sonos picks a fresh prebuffer level.
    /// AirPlay: tear down and rebuild the session, which is the only
    /// reliable way to flush RAOP's own jitter buffer (FLUSH is more
    /// surgical but receivers differ on what it actually clears).
    pub fn resync(self: &Arc<Self>) -> Result<(), String> {
        if let Some(id) = self.session.lock().unwrap().as_ref().map(|s| s.stable_id()) {
            if self.send_command(
                crate::model::Surface::Panel,
                crate::model::Command::Reconnect(crate::model::SpeakerId::new(&id)),
            ) {
                return Ok(());
            }
        }
        self.resync_now()
    }

    /// Reconnect the bound speaker now, on this thread (*Reconnect*).
    pub(crate) fn resync_now(self: &Arc<Self>) -> Result<(), String> {
        // Look at the active session under the lock briefly to figure
        // out the dispatch, but don't hold the lock during the slow
        // network calls.
        enum Kind {
            Upnp(Renderer, Arc<AtomicBool>, DeviceUse, u64),
            AirPlay(String),
        }
        let kind = {
            let guard = self.session.lock().unwrap();
            match guard.as_ref() {
                Some(session @ ActiveSession::Upnp(s)) => Kind::Upnp(s.renderer.clone(), s.member.clone(), self.stopping_device(session, None), self.session_number()),
                Some(ActiveSession::AirPlay(s)) => {
                    Kind::AirPlay(s.renderer.stable_id())
                }
                Some(ActiveSession::AirPlay2(s)) => {
                    // Same recovery as AirPlay 1: tear down + reconnect.
                    Kind::AirPlay(s.renderer.stable_id())
                }
                Some(ActiveSession::Sendspin(s)) => {
                    // A fresh session restarts the stream timeline.
                    Kind::AirPlay(s.renderer.stable_id())
                }
                // Music Assistant buffers on its side; nothing to resync here.
                Some(ActiveSession::MusicAssistant(_)) => return Ok(()),
                None => return Err("no active speaker".to_string()),
            }
        };
        match kind {
            Kind::Upnp(r, member, _device, number) => {
                if member.load(Ordering::Acquire) { return Err(SUPERSEDED.into()); }
                info!("resync: UPnP Stop + Play on {}", r.friendly_name);
                if let Err(e) = upnp::stop(&r.av_transport_control_url) {
                    debug!("resync stop ignored: {}", e);
                }
                std::thread::sleep(Duration::from_millis(100));
                if member.load(Ordering::Acquire) { return Err(SUPERSEDED.into()); }
                let played = self.play_current_upnp(&r.av_transport_control_url, number).map_err(|e| format!("play failed: {:#}", e));
                // The speaker starts over at its own delay: what was removed
                // or added applies again.
                self.delay.catch_up().restarted();
                played
            }
            Kind::AirPlay(id) => {
                info!("resync: AirPlay tear-down + reconnect for {}", id);
                self.select_speaker_now(&id)
            }
        }
    }

    // -------------------------------------------------------------------
    // Enable / disable
    // -------------------------------------------------------------------

    /// User toggle. Disabling tears down the session (freeing the speaker
    /// for other use) and closes `/stream.raw` to every device but this
    /// PC, whatever the privacy setting; enabling rebinds to the last-used
    /// speaker if one is remembered.
    pub fn set_streaming_enabled(self: &Arc<Self>, enabled: bool) -> Result<(), String> {
        if self.command_sink.get().is_some() {
            // Disable is choosing This PC; Enable plays on the speaker used
            // last.
            let last = self.last_speaker_id.lock().unwrap().clone().or_else(|| self.saved_speaker_id());
            let cmd = match (enabled, last) {
                (true, Some(id)) => {
                    // As before: Enable never plays to a receiver announcing
                    // another speaker's identity.
                    if self.is_airplay_newcomer(&id) {
                        return Err(self.newcomer_refusal(&id));
                    }
                    crate::model::Command::Switch { place: place_of(&id), way: None }
                }
                (true, None) => return Ok(()),
                (false, _) => crate::model::Command::Switch { place: crate::model::Place::ThisPc, way: None },
            };
            self.send_command(crate::model::Surface::Tray, cmd);
            return Ok(());
        }
        let was = self.streaming_enabled.swap(enabled, Ordering::AcqRel);
        if was == enabled {
            return Ok(());
        }
        if !enabled {
            let s = self.session.lock().unwrap().take().map(|s| self.releasing(s, None));
            if let Some(s) = s {
                s.stop();
            }
            self.prune_stream_clients();
            info!("streaming disabled");
        } else if let Some(name) = self.connecting_to() {
            // A connect is still in flight; with streaming enabled again
            // it binds when it's up, so starting another would only fight it.
            info!("streaming enabled; the connect to {} in progress will bind", name);
        } else {
            let last = self.last_speaker_id.lock().unwrap().clone();
            match last {
                Some(id) => self.select_speaker(&id)?,
                None => {
                    info!("streaming enabled but no speaker remembered");
                }
            }
        }
        Ok(())
    }

    pub fn is_streaming_enabled(&self) -> bool {
        self.streaming_enabled.load(Ordering::Acquire)
    }

    // -------------------------------------------------------------------
    // Web UI runtime toggle
    // -------------------------------------------------------------------

    pub fn is_web_ui_enabled(&self) -> bool {
        self.web_access.is_enabled()
    }

    /// Whether this run has the app's window: a `--headless` run has none,
    /// so nothing it says may send a person to a button there.
    pub fn has_window(&self) -> bool {
        self.config.has_window
    }

    /// What a script, the phone or the command line is told when it asks
    /// for a receiver that announces another speaker's identity: only a
    /// person's pick in the window plays to it. The receiver's name says
    /// what it is ("<speaker> — another receiver with the same ID: …"). A
    /// run without a window says that there is none, and how to get one.
    fn newcomer_refusal(&self, id: &str) -> String {
        let name = self.speaker_name(id).unwrap_or_else(|| id.to_string());
        if self.has_window() {
            format!("To play to “{name}”, pick it in the {} window.", crate::PRODUCT_NAME)
        } else {
            format!(
                "This run of {} has no window (it was started with --headless). To play to “{name}”, stop it, start it \
                 without --headless and pick it in the window.",
                crate::PRODUCT_NAME
            )
        }
    }

    /// How a run without a window, started with no speaker, can be given
    /// one: with the controls that are on in this run, or else by starting
    /// it again.
    pub fn headless_pick_hint(&self) -> &'static str {
        Self::pick_hint(self.is_web_ui_enabled(), self.web_access.api_enabled())
    }

    fn pick_hint(web_ui: bool, api: bool) -> &'static str {
        match (web_ui, api) {
            (true, true) => "pick one with the web UI or POST /api/select",
            (true, false) => "pick one with the web UI",
            (false, true) => "pick one with POST /api/select",
            (false, false) => "start again with --player <name-or-address>, or with --web to pick one in the web UI",
        }
    }

    /// Turn the phone page and its controls on or off. Enabling them needs
    /// the key in the link: the stored one, or one made now and saved.
    pub fn set_web_ui_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            self.load_or_make_web_secret()?;
        }
        if self.web_access.set_enabled(enabled) {
            info!("web UI: {}", if enabled { "enabled" } else { "disabled" });
        }
        Ok(())
    }

    /// *Control from your phone*, the person's switch: the web UI turned on
    /// or off now and the choice saved. Turning it off takes effect at
    /// once, saved or not; one that couldn't be saved is listed for saving
    /// again (see [`Self::unsaved_closures`]).
    pub fn set_phone_enabled(&self, on: bool) -> Result<(), String> {
        self.set_web_ui_enabled(on)?;
        let mut cfg = self.user_config.lock().unwrap();
        cfg.phone_enabled = on;
        let saved = cfg.try_save();
        self.note_closing(Closing::Phone, !on, saved);
        Ok(())
    }

    /// `closed`: access of the kind `what` closed just now, and whether
    /// that was saved; else it opened again, and nothing of it waits.
    pub(crate) fn note_closing(&self, what: Closing, closed: bool, saved: Result<(), String>) {
        let mut pending = self.unsaved_closures.lock().unwrap();
        match saved {
            Err(e) if closed => {
                warn!("couldn't save closing {what:?}: {e}; it opens again at the next start unless saved");
                pending.insert(what);
            }
            _ => {
                pending.remove(&what);
            }
        }
    }

    /// Access closed in this run that the settings file still holds open:
    /// until a save goes through, the next start opens it again. None once
    /// any save has gone through, which holds the settings as they are now.
    pub(crate) fn unsaved_closures(&self) -> std::collections::BTreeSet<Closing> {
        let healthy = self.user_config.lock().unwrap().save_health().problem().is_none();
        let mut pending = self.unsaved_closures.lock().unwrap();
        if healthy { pending.clear(); }
        pending.clone()
    }

    /// Save the settings as they are now, for a change that couldn't be
    /// saved before (*Save again*).
    pub fn save_settings_again(&self) -> Result<(), String> {
        let saved = self.user_config.lock().unwrap().try_save();
        if let Err(e) = &saved {
            warn!("the settings couldn't be saved again: {e}");
        }
        saved
    }

    /// The web UI's link, `http://<this PC>:<port>/r/<key>/`, while it is
    /// on. It is the credential: shown in the window and printed by a
    /// headless `--web` run, never logged.
    pub fn web_link(&self) -> Option<String> {
        if !self.web_access.is_enabled() {
            return None;
        }
        let key = self.web_access.secret_hex()?;
        Some(web_access::link(&self.this_pc_address().to_string(), self.stream_port(), &key))
    }

    /// The port the stream server listens on, which every address the app
    /// gives a speaker or shows a person names.
    pub fn stream_port(&self) -> u16 {
        self.stream_port.load(Ordering::Acquire)
    }

    /// The stream server listens on `port`.
    pub fn set_stream_port(self: &Arc<Self>, port: u16) {
        self.stream_port.store(port, Ordering::Release);
        // A discovery-only run has no HTTP listener for Sonos events.
        if let Some(d) = &self.discovery {
            let weak = Arc::downgrade(self);
            d.memory().send_topology_events_to(Arc::new(move |unit| {
                let app = weak.upgrade()?;
                app.local_ip_toward(unit).ok().map(|local| local_urls(local, app.stream_port()).1)
            }));
        }
    }

    /// The stream server started, on `listening.port`, which every address
    /// the app gives out names from now on. The phone's link and the
    /// scripts key name the port the settings recorded at the last start
    /// (with none recorded, the port the server wanted). When that isn't
    /// this one, both are made again: whatever listens on the old port now
    /// would be handed the old ones by every phone and script that still
    /// uses them. Settings then says why ([`App::link_move`]).
    pub fn stream_server_started(self: &Arc<Self>, listening: &crate::http_server::Listening) -> anyhow::Result<()> {
        let port = listening.port;
        let mut cfg = self.user_config.lock().unwrap();
        let old = cfg.stream_port.or(listening.refused.as_ref().map(|(wanted, _)| *wanted));
        let moved = old.filter(|old| *old != port);
        if cfg.stream_port != Some(port) {
            let mut notice = None;
            if let Some(old) = moved {
                let locked = |path| cfg.locked_secrets.iter().any(|n| n.pointer.as_deref() == Some(path));
                let phone = cfg.web_secret.is_some() || locked("/web_secret") || cfg.stored_web_secret().is_some();
                let scripts = cfg.scripts_key.is_some() || locked("/scripts_key");
                // Replace both slots even if an old key could not be read.
                let phone_key = WebSecret::generate().map_err(anyhow::Error::msg)?;
                let scripts_key = WebSecret::generate().map_err(anyhow::Error::msg)?;
                cfg.web_secret = Some(phone_key.to_hex());
                cfg.scripts_key = Some(scripts_key.to_hex());
                self.web_access.set_secret(phone_key);
                self.web_access.set_scripts_key(cfg.scripts_enabled.then_some(scripts_key));
                if phone || scripts {
                    let refused = listening.refused.clone().filter(|(wanted, _)| *wanted == old).map(|(_, why)| why);
                    notice = Some(LinkMove { old, new: port, refused, phone, scripts, saved: true });
                }
            }
            cfg.stream_port = Some(port);
            if let Err(e) = cfg.try_save() {
                warn!("couldn't save stream port {port} and its keys: {e}");
                if let Some(change) = &mut notice { change.saved = false; }
            }
            *self.link_move.lock().unwrap() = notice;
        }
        self.set_stream_port(port);
        Ok(())
    }

    /// What this start did to the phone's link and the scripts key because
    /// the port changed, if anything. A move that couldn't be saved counts
    /// as saved once any save has gone through since: the settings in
    /// memory hold the new port and keys, so that save wrote them too.
    pub fn link_move(&self) -> Option<LinkMove> {
        let healthy = self.user_config.lock().unwrap().save_health().problem().is_none();
        let mut moved = self.link_move.lock().unwrap();
        if let Some(m) = moved.as_mut().filter(|m| !m.saved && healthy) {
            m.saved = true;
        }
        moved.clone()
    }

    /// A separate bearer key for scripts. Rotating it never invalidates a phone link.
    pub(crate) fn set_scripts_access(&self, enabled: bool, renew: bool) -> Result<(), String> {
        let mut cfg = self.user_config.lock().unwrap();
        if !enabled {
            self.web_access.set_scripts_key(None);
            cfg.scripts_enabled = false;
            let saved = cfg.try_save();
            self.note_closing(Closing::Scripts, true, saved.clone());
            return saved;
        }
        let key = match cfg.scripts_key.as_deref().and_then(WebSecret::parse).filter(|_| !renew) {
            Some(key) => key,
            None => WebSecret::generate()?,
        };
        let was = cfg.scripts_enabled;
        let old = cfg.scripts_key.clone();
        cfg.scripts_enabled = enabled;
        cfg.scripts_key = Some(key.to_hex());
        if let Err(e) = cfg.try_save() {
            cfg.scripts_enabled = was;
            cfg.scripts_key = old;
            return Err(e.to_string());
        }
        self.web_access.set_scripts_key(Some(key));
        Ok(())
    }

    /// Replace the web UI's secret: the current phone link and its controls stop
    /// working with their next request. The new secret takes effect only
    /// once config.json holds it: one only this run knew would be undone
    /// by the next start, which brings back the link the user meant to
    /// retire. If it can't be saved, nothing changes and the error says
    /// so.
    pub fn new_web_link(&self) -> Result<(), String> {
        let secret = WebSecret::generate()?;
        let mut uc = self.user_config.lock().unwrap();
        let current = uc.web_secret.replace(secret.to_hex());
        if let Err(e) = uc.try_save() {
            // Not left for the next save of another setting to store
            // either: the link the window still shows would stop working
            // at the next start.
            uc.web_secret = current;
            return Err(format!("the settings couldn't be saved ({e}). The current link still works."));
        }
        self.web_access.set_secret(secret);
        info!("web UI: made a new link; the previous one no longer works");
        Ok(())
    }

    /// Put the web UI's secret in force: the one the settings hold; else
    /// the one config.json holds now, which `--web-link` may have stored
    /// while this run held none; else one made now and saved (first use,
    /// or a value this version can't use). `--web-link` prints the one
    /// config.json holds (see `web_access::stored_or_new_secret`).
    fn load_or_make_web_secret(&self) -> Result<(), String> {
        let mut config = self.user_config.lock().unwrap();
        let secret = web_access::stored_or_new_secret(
            &mut config,
            UserConfig::stored_web_secret,
            UserConfig::save,
        )?;
        self.web_access.set_secret(secret);
        Ok(())
    }

    // -------------------------------------------------------------------
    // Knob setters
    // -------------------------------------------------------------------

    pub fn set_rate_fudge_ppm(&self, ppm: i32) {
        self.rate_fudge_ppm.store(ppm.clamp(-10_000, 10_000), Ordering::Release);
    }

    pub fn set_silence_pace_ms(&self, ms: u64) {
        self.silence_pace_ms.store(ms.clamp(1, 1000), Ordering::Release);
    }

    pub fn set_latency_adjust_step_frames(&self, frames: u32) {
        self.latency_adjust_step_frames.store(frames.clamp(1, 4_096), Ordering::Release);
    }

    // -------------------------------------------------------------------
    // Stats
    // -------------------------------------------------------------------

    pub fn subscriber_count(&self) -> usize {
        self.hub.subscriber_count()
    }

    pub fn packets_published(&self) -> u64 {
        self.packets_published_total.load(Ordering::Relaxed)
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Audio loop: a packet came from Windows (not generated here);
    /// `audible` is whether it carried sound.
    pub fn note_source_packet(&self, audible: bool) {
        let ms = self.started_at.elapsed().as_millis() as u64 + 1;
        self.source_packet_at_ms.store(ms, Ordering::Relaxed);
        if audible {
            self.source_sound_at_ms.store(ms, Ordering::Relaxed);
        }
    }

    /// Windows is giving the audio loop a stream, with sound or silent:
    /// what the window's status and the tray call streaming. The driver's
    /// stream flag alone is set from launch until Windows first stops a
    /// stream, whether anything came or not.
    pub fn receiving_windows_audio(&self) -> bool {
        matches!(self.windows_audio(), WindowsAudio::Playing | WindowsAudio::Silent)
    }

    /// The audio thread lost its source (`why`, for the log and the
    /// diagnostics) and is trying to open it again; speakers get silence
    /// meanwhile, and the window says so.
    pub fn note_sound_input_lost(&self, why: &str) {
        warn!("lost this PC's sound ({}); trying to open the sound device again", why);
        self.record_fault(&format!("Lost this PC's sound: {}", why));
        *self.sound_input_lost.lock().unwrap() = Some(why.to_string());
    }

    /// The audio thread reads this PC's sound again.
    pub fn note_sound_input_back(&self) {
        if self.sound_input_lost.lock().unwrap().take().is_some() {
            info!("this PC's sound is back");
        }
    }

    /// The audio thread can't read this PC's sound and is trying to open
    /// the sound device again.
    pub fn sound_input_lost(&self) -> bool {
        self.sound_input_lost.lock().unwrap().is_some()
    }

    /// The driver's events (Windows volume, mute, its stream starting and
    /// stopping) can't be read any more (`why`, for the log); the consumer
    /// is trying to open them again.
    pub fn note_driver_events_lost(&self, why: &str) {
        warn!("lost the sound device's events ({}); trying to open them again", why);
        // Whether Windows' stream runs is unknown now: let the packets
        // themselves tell the status.
        self.stream_active.store(true, Ordering::Release);
        self.record_fault(&format!("Lost the sound device's events: {}", why));
        self.record_fixed_error(
            "Lost touch with the sound device: Windows volume changes won't reach the speaker until it \
             reconnects.",
        );
    }

    /// The driver's events can be read again.
    pub fn note_driver_events_back(&self) {
        info!("the sound device's events are back");
    }

    /// What Windows is giving the audio loop right now.
    pub fn windows_audio(&self) -> WindowsAudio {
        let now = self.started_at.elapsed().as_millis() as u64 + 1;
        let since = |at: &AtomicU64| {
            let at = at.load(Ordering::Relaxed);
            (at != 0).then(|| Duration::from_millis(now.saturating_sub(at)))
        };
        WindowsAudio::classify(
            self.stream_active.load(Ordering::Acquire),
            since(&self.source_packet_at_ms),
            since(&self.source_sound_at_ms),
        )
    }

    // -------------------------------------------------------------------
    // Diagnostics
    // -------------------------------------------------------------------

    /// Counters and state right now. Brief locks only.
    pub fn diagnostics_snapshot(&self) -> Snapshot {
        let (speaker, speaker_id, speaker_addr, transport, resend) = {
            let guard = self.session.lock().unwrap();
            match guard.as_ref() {
                Some(s) => (
                    Some(s.friendly_name()),
                    Some(s.stable_id()),
                    Some(s.ip().to_string()),
                    Some(s.transport_label()),
                    s.resend_stats(),
                ),
                None => (None, None, None, None, None),
            }
        };
        let session_secs = self
            .session_started
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(id, _)| speaker_id.as_deref() == Some(id.as_str()))
            .map(|(_, t)| t.elapsed().as_secs());
        let airplay_buffer_ms = speaker_id
            .as_deref()
            .filter(|id| id.starts_with("airplay:"))
            .map(|id| self.airplay_latency_ms_for(id));
        // The delay check kept for the speaker that plays and the way it plays.
        let checked_delay_ms = self.delay_status()
            .filter(|status| speaker_id.as_deref() == Some(status.id.as_str()))
            .and_then(|status| self.checked_delay_ms(&status, Self::way_of_delay(&status), true));
        let searching = self.speaker_search_enabled();
        let discovery = match &*self.discovery_scope.lock().unwrap() {
            _ if !searching => {
                "off".to_string()
            }
            Resolved::All => match self.config.ssdp_iface {
                Some(ip) => format!("SSDP from {}, mDNS on every adapter", ip),
                None => "every adapter".to_string(),
            },
            Resolved::Active { name, ip } => format!("{} ({}) only", name, ip),
            Resolved::Paused { name } => format!("paused ({} unavailable)", name),
        };
        Snapshot {
            taken_unix: now_unix(),
            app_uptime_secs: self.uptime_secs(),
            speaker,
            speaker_id,
            speaker_addr,
            transport,
            session_secs,
            reconnects: self.reconnects.load(Ordering::Relaxed),
            streaming_enabled: self.is_streaming_enabled(),
            windows_audio: self.windows_audio(),
            connecting_to: self.connecting_to(),
            packets_published: self.packets_published(),
            idle_silence_packets: self.idle_silence_packets.load(Ordering::Relaxed),
            dropped_packets: self.hub.dropped_frames(),
            hub_consumers: self.hub.subscriber_count(),
            resend,
            pending_latency_ms: self.pending_latency_ms(),
            airplay_buffer_ms,
            stream_format: "L16 PCM, 44.1 kHz, 16-bit, stereo",
            discovery,
            speakers_listed: self.speaker_view().speakers.len(),
            checked_delay_ms,
        }
    }

    /// Remember a fault together with the counters just before it.
    pub(crate) fn record_fault(&self, what: &str) {
        let before = self.diagnostics_snapshot();
        *self.last_fault.lock().unwrap() = Some(Fault {
            when_unix: now_unix(),
            what: what.to_string(),
            before,
        });
    }

    pub fn last_fault(&self) -> Option<Fault> {
        self.last_fault.lock().unwrap().clone()
    }

    /// Plain-text diagnostics for the clipboard.
    pub fn diagnostics_report(&self, speakers: bool, versions: bool) -> String {
        let now = self.diagnostics_snapshot();
        let ids: Vec<_> = now.speaker_id.iter().cloned().collect();
        self.report_snapshot(now, &ids, speakers, versions)
    }

    pub(crate) fn report_snapshot(&self, now: Snapshot, ids: &[String], speakers: bool, versions: bool) -> String {
        let last_error = self.last_error.lock().unwrap();
        let message = last_error.as_ref().map(|(text, _)| match text {
            // Without speaker details, a free-form message contributes its short reason.
            std::borrow::Cow::Borrowed(text) => *text,
            std::borrow::Cow::Owned(text) if speakers => text.as_str(),
            std::borrow::Cow::Owned(text) => crate::diagnostics::report_reason(text),
        });
        crate::diagnostics::report(PRODUCT_NAME, versions.then(crate::display_version), &now,
            message, self.last_fault().as_ref(), ids, speakers)
    }

    /// The AirPlay buffer used when connecting to `id`.
    pub fn airplay_latency_ms_for(&self, id: &str) -> u32 {
        self.user_config.lock().unwrap().airplay_latency_ms_for(id)
    }

    // -------------------------------------------------------------------
    // Per-speaker settings
    // -------------------------------------------------------------------

    pub(crate) fn song_titles_for(&self, id: &str) -> bool {
        let config = self.user_config.lock().unwrap();
        config.speaker_settings.get(id).and_then(|s| s.song_titles).unwrap_or(config.forward_now_playing)
    }

    pub fn speaker_settings(&self, id: &str) -> SpeakerSettings {
        self.user_config
            .lock()
            .unwrap()
            .speaker_settings
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// Store one speaker's settings (an all-default value drops its entry).
    /// Nothing is stored under a newcomer's id.
    pub fn set_speaker_settings(&self, id: &str, settings: SpeakerSettings) {
        if crate::airplay::discovery::is_instance_id(id) {
            debug!("not storing settings under {id}: it names a receiver announcing another speaker's identity");
            return;
        }
        let mut uc = self.user_config.lock().unwrap();
        let changed = if settings.is_default() {
            uc.speaker_settings.remove(id).is_some()
        } else if uc.speaker_settings.get(id) != Some(&settings) {
            uc.speaker_settings.insert(id.to_string(), settings);
            true
        } else {
            false
        };
        if changed {
            uc.save();
        }
    }

    /// The transport launch planner may never pick a speaker on its own.
    pub fn auto_connect_allowed_at_launch(&self, _id: &str) -> bool {
        false
    }

    /// Every listed speaker as `--player` sees it, in list order.
    pub(crate) fn player_candidates(&self) -> Vec<PlayerCandidate> {
        let rows = self.speaker_view_opts(true).speakers;
        let mut candidates: Vec<PlayerCandidate> = rows
            .iter()
            // A receiver announcing another speaker's identity plays only
            // when a person picks it in the window: `--player` never takes
            // it, nor lets it stand in for the speaker it claims to be.
            .filter(|r| !self.is_airplay_newcomer(&r.id))
            .map(|r| {
                // The names the list shows, without its labels around them
                // ("Kitchen (AirPlay)", "Den (AirPlay, added manually)").
                let mut c = PlayerCandidate {
                    id: r.id.clone(),
                    address: r.ip.clone(),
                    names: Vec::new(),
                    group_rooms: Vec::new(),
                    device_name: None,
                    kind: PlayerKind::Other,
                    manual: r.manual,
                    hidden: r.hidden,
                    used_before: r.manual,
                };
                if r.manual {
                    c.names.extend(self.find_manual_speaker(&r.id).map(|m| m.display_name()));
                } else if let Some(d) = self.discovery.as_ref().and_then(|d| d.find_by_id(&r.id)) {
                    // A Sonos speaker's room is its name too (a group is
                    // labelled by it).
                    let shown = d.display_name();
                    c.names.push(shown.clone());
                    c.names.extend(d.zone_name.clone());
                    c.group_rooms = d.group_members.clone();
                    c.device_name = (d.friendly_name != shown).then(|| d.friendly_name.clone());
                    c.kind = PlayerKind::Upnp;
                } else if let Some(a) = self.airplay_discovery.as_ref().and_then(|d| d.find_by_id(&r.id)) {
                    c.names.push(a.friendly_name);
                    c.kind = PlayerKind::AirPlay;
                } else {
                    c.names.extend(self.speaker_name(&r.id));
                }
                if c.names.is_empty() {
                    c.names.push(r.friendly_name.clone());
                }
                c
            })
            .collect();
        // What the settings already record of a speaker having been used:
        // last time, its own settings, a pairing or a password.
        let uc = self.user_config.lock().unwrap();
        for c in candidates.iter_mut() {
            let settings = uc.speaker_settings.get(&c.id);
            c.used_before |= uc.last_speaker_id.as_deref() == Some(c.id.as_str())
                || settings.is_some()
                || uc.airplay_pairings.contains_key(&c.id)
                || uc.airplay_passwords.contains_key(&c.id);
        }
        candidates
    }

    /// The listed speaker `query` names, ranked as `--player` documents it
    /// (see [`rank_player_match`]), with how it matched.
    pub fn find_listed_speaker(&self, query: &str) -> Option<PlayerMatch> {
        rank_player_match(query, &self.player_candidates())
    }

    /// Where a `--player` wait stands, while there is one.
    pub fn player_wish(&self) -> Option<PlayerWish> {
        self.player_wish.lock().unwrap().clone()
    }

    /// `--player`: connect to the speaker `query` names (see
    /// [`rank_player_match`]) once discovery has had its first look,
    /// unless the person chooses an output first. Each time it appears it is
    /// tried once, without a PIN prompt; the wait ends when a speaker plays
    /// or the person chooses where the sound plays.
    pub fn connect_when_listed(self: &Arc<Self>, query: String) {
        self.connect_when_listed_every(query, Duration::from_secs(1));
    }

    /// [`App::connect_when_listed`], looking every `poll`.
    pub(crate) fn connect_when_listed_every(self: &Arc<Self>, query: String, poll: Duration) {
        let picks_seen = self.user_pick_count();
        info!("--player {:?}: connecting when a speaker by that name or address is found", query);
        *self.player_wish.lock().unwrap() = Some(PlayerWish::Looking { query: query.clone() });
        let named = query.clone();
        let app = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stream-to-speaker-player-wish".into())
            .spawn(move || {
                let mut steps = WishSteps::new(Instant::now());
                // The connect under way: its speaker's id and name, and the
                // last fault before it, so its own failure can be told.
                let mut attempt: Option<(String, String, Option<Fault>)> = None;
                loop {
                    if app.user_pick_count() != picks_seen {
                        info!("{}", player_wait_ended(&query));
                        break;
                    }
                    let busy = app.connecting_to().is_some();
                    if !busy {
                        if let Some((id, name, fault_before)) = attempt.take() {
                            if app.is_speaker_bound() {
                                break;
                            }
                            let fault = app.last_fault().filter(|f| Some(f) != fault_before.as_ref());
                            let reason = fault.map(|f| {
                                f.what.strip_prefix(CONNECT_FAILED_PREFIX).unwrap_or(&f.what).to_string()
                            });
                            info!("--player {:?}: connecting to {:?} failed; waiting for it to come back", query, id);
                            *app.player_wish.lock().unwrap() = Some(PlayerWish::failed(&query, name, reason));
                        }
                    }
                    let rows = app.player_candidates();
                    // The UPnP list is filled once a whole sweep is done.
                    let searched = app.discovery.as_ref().map_or(true, |d| !d.renderers().is_empty());
                    match steps.next(Instant::now(), &query, &rows, searched, busy) {
                        Some(m) => {
                            let name = app.speaker_name(&m.id).unwrap_or_else(|| m.id.clone());
                            if let Some(line) = m.explain(&query, &name) {
                                info!("{}", line);
                            }
                            info!("--player {:?}: found {:?}; connecting", query, m.id);
                            *app.player_wish.lock().unwrap() = Some(PlayerWish::Looking { query: query.clone() });
                            if app.command_sink.get().is_some() {
                                match app.play_and_wait(crate::model::Surface::CommandLine, &m.id, Some(picks_seen)) {
                                    Ok(()) => break,
                                    Err(why) => {
                                        warn!("--player {:?}: {}", query, why);
                                        *app.player_wish.lock().unwrap() = Some(PlayerWish::failed(&query, name, Some(why)));
                                    }
                                }
                            } else {
                                attempt = Some((m.id.clone(), name, app.last_fault()));
                                app.select_speaker_async_full(&m.id, false, false, Some(picks_seen));
                            }
                        }
                        None if steps.tried.is_none() && attempt.is_none() => {
                            // What it tried has gone from the list: looking again.
                            *app.player_wish.lock().unwrap() = Some(PlayerWish::Looking { query: query.clone() });
                        }
                        None => {}
                    }
                    if !app.sleep_unless_shutdown(poll) {
                        break;
                    }
                }
                *app.player_wish.lock().unwrap() = None;
            });
        if let Err(e) = spawned {
            *self.player_wish.lock().unwrap() = None;
            self.record_error(format!("Couldn't start looking for the speaker \"{}\" (--player): {}", named, e));
        }
    }

    /// Keep the Windows output device's name in step with the speaker being
    /// played on: `apply(Some(name))` while one is bound, `apply(None)` (the
    /// plain name) otherwise, at start and whenever that changes, however
    /// the session ended. Looks every second.
    pub fn follow_endpoint_label(self: &Arc<Self>, apply: impl Fn(Option<&str>) + Send + 'static) {
        self.follow_endpoint_label_every(apply, Duration::from_secs(1));
    }

    /// [`App::follow_endpoint_label`], looking every `poll`.
    pub(crate) fn follow_endpoint_label_every(
        self: &Arc<Self>,
        apply: impl Fn(Option<&str>) + Send + 'static,
        poll: Duration,
    ) {
        let app = self.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-device-name".into()).spawn(move || {
            let mut applied: Option<Option<String>> = None;
            loop {
                let now = app.selected_speaker().map(|s| s.friendly_name);
                if applied.as_ref() != Some(&now) {
                    apply(now.as_deref());
                    applied = Some(now);
                }
                if !app.sleep_unless_shutdown(poll) {
                    return;
                }
            }
        });
        if spawned.is_err() {
            warn!("couldn't start keeping the Windows device name in step with the speaker");
        }
    }

    /// Look for Sendspin speakers (when Sendspin is on in the settings)
    /// without offering this PC's sound to Music Assistant: for listing
    /// the speakers while another copy of the app may be running.
    pub fn browse_sendspin_speakers(&self) {
        self.sendspin.discovery_allowed.store(true, Ordering::SeqCst);
        self.sync_sendspin_discovery();
    }

    // -------------------------------------------------------------------
    // Shutdown
    // -------------------------------------------------------------------

    /// Quit: end streaming and tear the session down, waiting only so long
    /// for the speaker. Called once the window or the headless loop has
    /// ended, after [`App::request_shutdown`].
    pub fn shut_down(self: &Arc<Self>) {
        self.shut_down_within(QUIT_TEARDOWN_WAIT);
    }

    /// Give a bound speaker at most `teardown_wait` to stop.
    pub(crate) fn shut_down_within(self: &Arc<Self>, teardown_wait: Duration) {
        self.shut_down_with(teardown_wait, |app, done_tx| {
            std::thread::Builder::new().name("stream-to-speaker-quit".into()).spawn(move || {
                app.save_airplay_loss();
                app.stop_sendspin();
                let s = app.session.lock().unwrap().take().map(|s| app.releasing(s, None));
                if let Some(s) = s { s.stop(); }
                let _ = done_tx.send(());
            })
        });
    }

    fn shut_down_with(
        self: &Arc<Self>,
        teardown_wait: Duration,
        spawn: impl FnOnce(Arc<Self>, crossbeam_channel::Sender<()>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) {
        // A connect still in flight binds only while streaming is enabled
        // (it checks under the session lock): with it off, it stops what
        // it set up instead of leaving the speaker with an abandoned
        // session. Not saved: the next start streams as usual.
        self.streaming_enabled.store(false, Ordering::Release);
        info!("shutdown: tearing down active session");
        let (done_tx, done) = crossbeam_channel::bounded::<()>(1);
        let spawned = spawn(self.clone(), done_tx);
        match spawned {
            Ok(_) => {
                // A speaker that answers is told at once; one that has gone
                // isn't waited for: this process holds the single-instance
                // lock until it ends, and a new launch waits for it.
                let end = Instant::now() + teardown_wait;
                loop {
                    let left = end.saturating_duration_since(Instant::now());
                    match done.recv_timeout(left.min(Duration::from_millis(20))) {
                        Err(crossbeam_channel::RecvTimeoutError::Timeout)
                            if Instant::now() < end && !self.quitting_now() => {}
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            warn!("shutdown: the speaker didn't answer in time; quitting without waiting for it");
                            break;
                        }
                        _ => break,
                    }
                }
            }
            Err(e) => warn!("shutdown: couldn't start speaker teardown ({e}); ending the process"),
        }
        info!("shutdown: complete");
    }

    /// A second Ctrl+C: quit without waiting for anything.
    pub fn quit_without_waiting(&self) {
        self.quit_now.store(true, Ordering::SeqCst);
    }

    fn quitting_now(&self) -> bool {
        self.quit_now.load(Ordering::SeqCst)
    }

    /// A speaker picked from the web API: refused once the app is quitting
    /// (it would bind a speaker the app is about to leave, after the quit
    /// switched streaming off for exactly that reason).
    pub fn select_speaker_from_remote(self: &Arc<Self>, id: &str) -> Result<(), String> {
        self.switch_from_remote(id).map_err(Declined::into_text)
    }

    /// [`Self::select_speaker_from_remote`], telling a switch the app
    /// refuses from one that was tried and didn't happen. `id` is a
    /// speaker's, or This PC's ([`crate::model::phone::THIS_PC_ID`]).
    pub(crate) fn switch_from_remote(self: &Arc<Self>, id: &str) -> Result<(), Declined> {
        self.switch_from_remote_surface(id, crate::model::Surface::Api)
    }

    pub(crate) fn switch_from_remote_surface(self: &Arc<Self>, id: &str, from: crate::model::Surface) -> Result<(), Declined> {
        if self.is_shutting_down() {
            return Err(Declined::Refused(format!("{} is quitting: no speaker can be chosen now.", PRODUCT_NAME)));
        }
        if id == crate::model::phone::THIS_PC_ID {
            return self.command_and_wait(
                from,
                crate::model::Command::Switch { place: crate::model::Place::ThisPc, way: None },
            );
        }
        // The stream server answers before the rules for where the sound
        // plays have started: until they have, a pick from the network
        // waits for them, so it is asked what any pick is asked (a
        // confirmation the window must give first, among others).
        if self.command_sink.get().is_none() {
            return Err(Declined::Failed(format!("{PRODUCT_NAME} is still starting. Try again in a moment.")));
        }
        if let Some(output) = id.strip_prefix(crate::model::phone::OUTPUT_PREFIX) {
            return self.command_and_wait(from,
                crate::model::Command::SwitchOutput(crate::model::PcOutputId::new(output)));
        }
        self.switch_from(from, id)
    }

    /// Send `cmd` to the engine from `from` and wait for its answer: `Ok`
    /// once it is done, else why it wasn't: the engine's refusal in its
    /// words, or that it couldn't be asked.
    pub(crate) fn command_and_wait(&self, from: crate::model::Surface, cmd: crate::model::Command) -> Result<(), Declined> {
        let Some(sink) = self.command_sink.get() else {
            return Err(Declined::Failed(format!("{PRODUCT_NAME} isn't running.")));
        };
        let Some(outcome) = sink(from, cmd).wait(Duration::from_secs(10)) else {
            return Err(Declined::Failed(format!("{} didn't answer. Try again in a moment.", PRODUCT_NAME)));
        };
        match &outcome.result {
            Ok(_) => Ok(()),
            Err(why) => {
                let view = self.engine_view().unwrap_or_else(|| outcome.snapshot.clone());
                Err(Declined::Refused(crate::model::view::refusal_text_for_run(view.lang, why, &view, self.has_window())))
            }
        }
    }

    /// Run `hook` once, when quitting begins (Quit chosen, the window closed
    /// for good, Ctrl+C).
    pub fn on_quit(&self, hook: impl Fn() + Send + Sync + 'static) {
        self.on_quit_from(move |_| hook());
    }

    pub fn on_quit_from(&self, hook: impl Fn(crate::model::Surface) + Send + Sync + 'static) {
        let _ = self.on_quit.set(Box::new(hook));
    }

    pub fn request_shutdown(&self) {
        self.request_shutdown_from(crate::model::Surface::Panel);
    }

    pub fn request_shutdown_from(&self, from: crate::model::Surface) {
        if self.update_install.begin_quit(&self.shutdown) {
            self.streaming_enabled.store(false, Ordering::Release);
            if let Some(hook) = self.on_quit.get() {
                hook(from);
            }
            self.quit_hook_finished.store(true, Ordering::Release);
        }
    }

    /// Wait for shutdown, then give the quit hook time to return Windows’ outputs.
    pub fn wait_for_headless_shutdown(&self, hook_timeout: Duration) {
        while !self.is_shutting_down() {
            std::thread::sleep(Duration::from_millis(200));
        }
        let deadline = Instant::now() + hook_timeout;
        while !self.quit_hook_finished.load(Ordering::Acquire) && !self.quitting_now() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { break; }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    // -------------------------------------------------------------------
    // The engine's hooks
    // -------------------------------------------------------------------

    /// From now on, today's entry points (the window, the tray, the web
    /// API, the terminal prompt) send their commands to `sink`.
    pub fn set_command_sink(&self, sink: CommandSink) {
        let _ = self.command_sink.set(sink);
    }

    pub(crate) fn engine_view(&self) -> Option<Arc<crate::model::Snapshot>> {
        self.engine_port.get()?.upgrade().map(|port| port.snapshot())
    }

    /// Send `cmd` from `from` to the engine, if it runs. Returns whether
    /// it was sent.
    pub(crate) fn send_command(&self, from: crate::model::Surface, cmd: crate::model::Command) -> bool {
        match self.command_sink.get() {
            Some(sink) => {
                let _ = sink(from, cmd);
                true
            }
            None => false,
        }
    }

    /// Connect to `id` and make it what plays, for the engine, on the
    /// calling thread. A local pick may ask for a secret. Only a window
    /// pick may use a receiver with a conflicting identity.
    pub(crate) fn engine_connect(self: &Arc<Self>, id: &str, interactive: bool, window: bool) -> Result<(), String> {
        *self.connecting.lock().unwrap() = Some(self.speaker_name(id).unwrap_or_else(|| id.to_string()));
        // A connect that was left behind can end after the next one's
        // password was typed: that one is not this connect's to forget.
        let typed = self.typed_passwords.load(Ordering::Acquire);
        let result = self.select_speaker_opts(id, interactive, window);
        self.forget_typed_password_before(id, typed);
        *self.connecting.lock().unwrap() = None;
        self.clear_connecting_notice();
        result
    }

    /// Whether `id` asked for an AirPlay password in this run.
    pub(crate) fn asked_for_password(&self, id: &str) -> bool {
        self.airplay_asked_password.lock().unwrap().contains(id)
    }

    /// A transport event (the NOTIFY route), with the subscription it came
    /// on: the HTTP server checked that it is one of the app's own live
    /// subscriptions, from the unit it was made with (see
    /// `gena::delivering`). The engine takes it as the bound session's only
    /// when it came on that session's own transport subscription, so that an
    /// event of the speaker played before a switch is never taken for the
    /// one played after it. Outside a NOTIFY (the app's own tests) it is the
    /// bound session's.
    pub fn note_transport(&self, change: crate::gena::TransportChange) {
        let sid = crate::gena::delivery().map(|(sid, _)| sid);
        *self.transport_change.lock().unwrap() = Some((sid, change));
    }

    /// The last transport event, with the subscription it came on.
    pub(crate) fn take_transport_change(&self) -> Option<(Option<String>, crate::gena::TransportChange)> {
        self.transport_change.lock().unwrap().take()
    }

    /// The transport subscription of the bound UPnP session, while it has one.
    pub(crate) fn bound_transport_sid(&self) -> Option<String> {
        match self.session.lock().unwrap().as_ref() {
            Some(ActiveSession::Upnp(s)) => s.transport.as_ref().and_then(|t| t.sid()),
            _ => None,
        }
    }

    /// A topology event (the NOTIFY route). It counts only as the event of
    /// one of the app's own live subscriptions, sent from the unit that
    /// subscription was made with: what the HTTP server checked before it
    /// handed the event on (see `gena::delivering`). On the playing room's
    /// own subscription it gives the engine that room's group; on any
    /// system's, a change of its groups searches again, spaced out, so the
    /// list follows the Sonos app. Groups that name another system's units
    /// count for neither.
    pub fn note_topology(self: &Arc<Self>, groups: Vec<crate::sonos::ZoneGroup>) {
        let Some((sid, from)) = crate::gena::delivery() else {
            debug!("topology event outside an admitted NOTIFY: ignored");
            return;
        };
        // The event of a subscription made to read a unit that won't give
        // its groups when asked: it is that read's.
        if crate::sonos::event_for_read(&sid, &groups) {
            return;
        }
        let playing = match self.session.lock().unwrap().as_ref() {
            Some(ActiveSession::Upnp(s)) if s.topology.as_ref().and_then(|t| t.sid()).as_deref() == Some(sid.as_str()) => {
                s.renderer.udn.as_deref().map(|u| (u.trim_start_matches("uuid:").to_string(), self.session_number()))
            }
            _ => None,
        };
        let changed = {
            let mut watch = self.topology_watch.lock().unwrap();
            match watch.system_for(&sid, playing.as_ref().map(|(uuid, _)| uuid.as_str()), &groups) {
                Ok(system) => system.is_some_and(|i| watch.heard(i, &groups)),
                Err(()) => {
                    debug!("topology event from {} for another Sonos system, or on no subscription of its own: ignored", from);
                    return;
                }
            }
        };
        if let Some((_, number)) = playing {
            self.follow_playing_group(number, &groups);
        }
        if changed {
            self.search_for_group_change();
        }
    }

    /// The playing Sonos room's group as the Sonos app changed it, from the
    /// room's own subscription: its rooms (Windows' name for the output
    /// follows) and the route its volume takes, with the volume events
    /// that follow that route. A room's stream grant lasts for this session.
    fn follow_playing_group(self: &Arc<Self>, number: u64, groups: &[crate::sonos::ZoneGroup]) {
        let (followed, resubscribe, name) = {
            let mut guard = self.session.lock().unwrap();
            let Some(ActiveSession::Upnp(s)) = guard.as_mut() else { return };
            let Some(uuid) = s.renderer.udn.as_deref().map(|u| u.trim_start_matches("uuid:").to_string()) else { return };
            if self.session_number() != number { return; }
            *self.topology.lock().unwrap() = Some(groups.to_vec());
            let Some(group) = groups.iter().find(|g| g.coordinator_uuid == uuid || g.members.iter().any(|m| m.uuid == uuid)) else { return };
            if let Some(grant) = &mut s.stream_grant {
                grant.include_rooms(&crate::sonos::room_addresses(group));
            }
            s.member.store(group.coordinator_uuid != uuid, Ordering::Release);
            if group.coordinator_uuid != uuid { return; }
            let events = s.renderer.volume_event_url().map(str::to_owned);
            let followed = crate::sonos::follow_group(&mut s.renderer, group);
            self.hub.speaker_levels(&s.renderer.stream_peers(), &s.samples);
            let now = s.renderer.volume_event_url().map(str::to_owned);
            (followed, (now != events).then(|| (s.gena.clone(), now)), s.renderer.display_name())
        };
        if !followed {
            return;
        }
        info!("Sonos: this PC's sound plays on {}", name);
        #[cfg(windows)]
        crate::endpoint_name::update_endpoint_name(Some(&name));
        let Some((old, url)) = resubscribe else { return };
        let app = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("stream-to-speaker-group-volume".into()).spawn(move || {
            let new = GenaManager::new(old.callback_url().to_string());
            if let Some(url) = url {
                match new.subscribe(&url) {
                    Ok(_) => { new.clone().spawn_renewer(); }
                    Err(e) => warn!("Sonos: no volume events from the group: {e:#}"),
                }
            }
            let replaced = match app.session.lock().unwrap().as_mut() {
                Some(ActiveSession::Upnp(s)) if app.session_number() == number => Some(std::mem::replace(&mut s.gena, new.clone())),
                _ => None,
            };
            match replaced {
                Some(before) => before.unsubscribe(),
                None => new.unsubscribe(),
            }
        });
        if let Err(e) = spawned {
            warn!("Sonos: couldn't follow the group's volume events: {e}");
        }
    }

    /// The rooms of the group that played this PC's sound go on under
    /// `leader`, a room of that group named in `groups` (the topology the
    /// playing room sent on its own subscription). Ask that room, at the
    /// address the topology gives for it, whether it plays this PC's
    /// stream: only on its own word does session `number` move there (see
    /// [`Self::move_session_to`]). The id of the room it moved to, if it
    /// did. Blocks: asked off the engine's thread.
    pub(crate) fn follow_sound_to(self: &Arc<Self>, number: u64, leader: &str, groups: &[crate::sonos::ZoneGroup]) -> Option<String> {
        let d = self.discovery.clone()?;
        let lan = crate::discovery_net::LanTargets::current();
        // The tests' fake speakers listen on loopback.
        #[cfg(test)]
        let lan = lan.with_fakes_on_loopback();
        let reach = crate::discovery_net::Reach { lan: &lan, reported: &d.memory().reported };
        let found = d.clone();
        let to = crate::sonos::group_leader(groups, leader, &move |id| found.find_by_id(id), Some(reach))?;
        let listed = to.clone();
        let id = self.move_session_to(number, to)?;
        // Until the next search the list shows the groups as the room that
        // played told them: the room the sound moved to is listed, named,
        // and that room's group is no longer the room that left.
        let mut list = d.renderers();
        for r in list.iter_mut() {
            let unit = r.udn.as_deref().map(|u| u.trim_start_matches("uuid:").to_string());
            if let Some(g) = groups.iter().find(|g| Some(&g.coordinator_uuid) == unit.as_ref()) {
                crate::sonos::name_members(r, g);
            }
        }
        if !list.iter().any(|r| r.stable_id() == id) {
            list.push(listed);
        }
        d.replace(list);
        Some(id)
    }

    /// Move session `number`, a Sonos room's, to `to`, a room that played
    /// in its group, if `to` says itself that it plays this PC's stream:
    /// its transport plays the address this PC gave the room. Nothing is
    /// sent to either room. The new session listens to `to`'s volume,
    /// transport and group events, and what may fetch the stream is
    /// the rooms already admitted plus the new group and devices allowed
    /// for its coordinator. The old room's grant and
    /// subscriptions end once the new session is bound, so the stream is
    /// never refused in between. The id of the room it moved to, if it
    /// did.
    pub(crate) fn move_session_to(self: &Arc<Self>, number: u64, to: Renderer) -> Option<String> {
        let (ours, callback) = {
            let guard = self.session.lock().unwrap();
            let Some(ActiveSession::Upnp(s)) = guard.as_ref().filter(|_| self.session_number() == number) else { return None };
            let host = s.stream_uri.strip_prefix("http://").and_then(|rest| rest.split('/').next())?;
            (format!("http://{host}/"), s.gena.callback_url().to_string())
        };
        let name = to.display_name();
        let avt = to.av_transport_control_url.clone();
        let asked = upnp::get_transport_state(&avt).and_then(|state| Ok((state, upnp::get_media_info(&avt)?.0)));
        let uri = match asked {
            Ok((state, uri)) if matches!(state.to_ascii_uppercase().as_str(), "PLAYING" | "TRANSITIONING") && uri.starts_with(&ours) => uri,
            Ok((state, _)) => {
                info!("Sonos: {} doesn't play this PC's stream ({}); the sound isn't followed there", name, state);
                return None;
            }
            Err(e) => {
                info!("Sonos: {} couldn't be asked what it plays: {:#}", name, e);
                return None;
            }
        };
        let subscribe = |url: &str| {
            let events = GenaManager::new(callback.clone());
            match events.subscribe(url) {
                Ok(_) => {
                    events.clone().spawn_renewer();
                    Some(events)
                }
                Err(e) => {
                    debug!("Sonos: no events from {} at {}: {:#}", name, crate::discovery_net::shown(url), e);
                    None
                }
            }
        };
        let gena = to.volume_event_url().and_then(subscribe).unwrap_or_else(|| GenaManager::new(callback.clone()));
        let transport = to.av_transport_event_url.as_deref().and_then(subscribe);
        let topology = to.zone_group_topology_control_url.as_deref().and_then(crate::sonos::topology_event_url).and_then(|url| subscribe(&url));
        let id = to.stable_id();
        let old = {
            let mut guard = self.session.lock().unwrap();
            match guard.take() {
                Some(ActiveSession::Upnp(mut old)) if self.session_number() == number => {
                    let mut grant = self.grant_session(&id, to.stream_peers());
                    if let Some(before) = &old.stream_grant { grant.continue_from(before); }
                    self.hub.speaker_levels(&to.stream_peers(), &old.samples);
                    let session = RendererSession {
                        member: Default::default(),
                        samples: old.samples.clone(),
                        renderer: to,
                        gena,
                        transport,
                        topology,
                        stream_uri: uri,
                        stream_grant: Some(grant),
                        id_override: None,
                        profile: old.profile,
                        stream_given_at: old.stream_given_at,
                        played_at: old.played_at,
                    };
                    self.bind_session(&mut guard, ActiveSession::Upnp(session), None);
                    // Its rooms are now covered by the replacement grant.
                    drop(old.stream_grant.take());
                    old
                }
                other => {
                    *guard = other;
                    drop(guard);
                    for events in std::iter::once(gena).chain(transport).chain(topology) {
                        events.unsubscribe();
                    }
                    return None;
                }
            }
        };
        info!("Sonos: this PC's sound plays on in {}, which leads the rooms it played in", name);
        self.delay_session_bound();
        #[cfg(windows)]
        crate::endpoint_name::update_endpoint_name(Some(&name));
        // The room that played keeps nothing of this PC's: its events end.
        let ended = std::thread::Builder::new().name("stream-to-speaker-sonos-unwatch".into()).spawn(move || {
            for events in std::iter::once(old.gena).chain(old.transport).chain(old.topology) {
                events.unsubscribe();
            }
        });
        if let Err(e) = ended {
            debug!("Sonos: the old room's events weren't ended: {}", e);
        }
        Some(id)
    }

    /// A Sonos system's groups changed: search again, at most one search
    /// waiting and [`GROUP_SEARCH_GAP`] at least between their starts.
    fn search_for_group_change(self: &Arc<Self>) {
        let Some(wait) = self.topology_watch.lock().unwrap().want_search(Instant::now()) else { return };
        info!("Sonos groups changed; searching again");
        let app = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("stream-to-speaker-sonos-search".into()).spawn(move || {
            std::thread::sleep(wait);
            // A search already under way may have read the groups before
            // they changed: this one starts once it has ended.
            let until = Instant::now() + Duration::from_secs(60);
            while app.rescan_in_flight.load(Ordering::Acquire) && Instant::now() < until && !app.is_shutting_down() {
                std::thread::sleep(Duration::from_millis(250));
            }
            app.topology_watch.lock().unwrap().search_starts(Instant::now());
            if !app.is_shutting_down() {
                app.request_scan(false);
            }
        });
        if spawned.is_err() {
            self.topology_watch.lock().unwrap().search_starts(Instant::now());
        }
    }

    /// Keep one subscription to group changes for each Sonos system the
    /// last search read, so that the list follows the Sonos app between
    /// searches, and drop those of systems no longer found.
    pub(crate) fn follow_topology(self: &Arc<Self>) {
        let Some(d) = self.discovery.as_ref() else { return };
        let Some(events_to) = d.memory().topology_events() else { return };
        let sources: Vec<(String, IpAddr, std::collections::BTreeSet<String>)> = d
            .memory()
            .topology_sources
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| Some((crate::sonos::topology_event_url(&s.control_url)?, s.addr, s.units.clone())))
            .collect();
        let (dropped, new) = {
            let mut watch = self.topology_watch.lock().unwrap();
            let (kept, dropped): (Vec<_>, Vec<_>) =
                std::mem::take(&mut watch.systems).into_iter().partition(|s| sources.iter().any(|(u, _, _)| *u == s.url));
            watch.systems = kept;
            let mut new = Vec::new();
            for (url, ip, units) in sources {
                match watch.systems.iter_mut().find(|s| s.url == url) {
                    Some(system) => system.units = units,
                    None => {
                        watch.systems.push(WatchedSystem { url: url.clone(), sub: None, units, said: None });
                        new.push((url, ip));
                    }
                }
            }
            (dropped, new)
        };
        for sub in dropped.into_iter().filter_map(|s| s.sub) {
            let _ = std::thread::Builder::new().name("stream-to-speaker-sonos-unwatch".into()).spawn(move || sub.unsubscribe());
        }
        for (url, ip) in new {
            let app = Arc::clone(self);
            let events_to = events_to.clone();
            let watched = url.clone();
            let spawned = std::thread::Builder::new().name("stream-to-speaker-sonos-watch".into()).spawn(move || {
                let url = watched;
                let sub = events_to(ip)
                    .ok_or_else(|| format!("no callback address toward {ip}"))
                    .map(GenaManager::new)
                    .and_then(|sub| sub.subscribe(&url).map(|_| sub).map_err(|e| format!("{e:#}")));
                let unwanted = {
                    let mut watch = app.topology_watch.lock().unwrap();
                    let slot = watch.systems.iter().position(|s| s.url == url);
                    match (sub, slot) {
                        (Ok(sub), Some(i)) => {
                            sub.clone().spawn_renewer();
                            watch.systems[i].sub = Some(sub);
                            None
                        }
                        // Dropped meanwhile.
                        (Ok(sub), None) => Some(sub),
                        (Err(e), slot) => {
                            debug!("Sonos group changes from {}: no subscription: {}", crate::discovery_net::shown(&url), e);
                            // The next search tries again.
                            if let Some(i) = slot {
                                watch.systems.remove(i);
                            }
                            None
                        }
                    }
                };
                if let Some(sub) = unwanted {
                    sub.unsubscribe();
                }
            });
            if spawned.is_err() {
                self.topology_watch.lock().unwrap().systems.retain(|s| s.url != url);
            }
        }
    }

    /// A stop can arrive without a group event. Ask the same room whose
    /// transport stopped, applying the same household check as for its events.
    pub(crate) fn groups_after_stop(&self, number: u64) -> Option<Vec<crate::sonos::ZoneGroup>> {
        let (url, callback, uuid) = {
            let bound = self.session.lock().unwrap();
            let Some(ActiveSession::Upnp(s)) = bound.as_ref().filter(|_| self.session_number() == number) else { return None };
            (s.renderer.zone_group_topology_control_url.clone()?, s.gena.callback_url().to_owned(), s.renderer.udn.clone()?)
        };
        let groups = crate::sonos::groups_after_stop(&url, &callback).ok()?;
        self.topology_watch.lock().unwrap().system_for("", Some(uuid.trim_start_matches("uuid:")), &groups).ok()?;
        Some(groups)
    }

    pub(crate) fn take_topology(&self) -> Option<Vec<crate::sonos::ZoneGroup>> {
        self.topology.lock().unwrap().take()
    }

    /// The playing room's topology, as its own event brings it.
    #[cfg(test)]
    pub(crate) fn heard_own_topology(&self, groups: Vec<crate::sonos::ZoneGroup>) {
        *self.topology.lock().unwrap() = Some(groups);
    }

    /// Look at speaker `id` before sound plays on it: whether it answers,
    /// and whether it plays something else where it shows that. A UPnP
    /// speaker is asked for its transport and what it plays (one added by
    /// its address once its description is read, as a connect reads it).
    /// An AirPlay receiver's announcement says whether another device
    /// sends to it. Where nothing shows what plays, a connection to the
    /// port a connect would use (with nothing sent on it) says whether
    /// the speaker answers: an AirPlay receiver's control port, a Sendspin
    /// speaker's port. Anything else (Music Assistant, a speaker no search
    /// lists now) shows nothing: free.
    pub fn look_at_speaker(&self, id: &str) -> crate::engine::signals::SpeakerSignal {
        use crate::engine::signals::{answers_on, SpeakerSignal, STILL_THERE_WAIT};
        let _asking = crate::engine::cancel::asking_speaker();
        let by_address = self.find_manual_speaker(id);
        let upnp = match self.discovery.as_ref().and_then(|d| d.find_by_id(id)) {
            Some(r) => Some(r),
            None => match by_address.as_ref().filter(|m| m.kind == ManualKind::Upnp) {
                Some(m) => match self.manual_renderer(m) {
                    Some(r) => Some(r),
                    None => return SpeakerSignal::NotResponding,
                },
                None => None,
            },
        };
        if let Some(r) = upnp {
            let Ok(local) = self.local_ip_toward(r.ip) else { return SpeakerSignal::NotResponding };
            let ours = format!("http://{}/", SocketAddr::new(local, self.stream_port()));
            let Ok(state) = upnp::get_transport_state(&r.av_transport_control_url) else {
                return SpeakerSignal::NotResponding;
            };
            if crate::engine::cancel::cancelled() { return SpeakerSignal::NotResponding; }
            let Ok((uri, title)) = upnp::get_media_info(&r.av_transport_control_url) else {
                return SpeakerSignal::NotResponding;
            };
            return if upnp::is_busy(&state, &uri, &ours) {
                SpeakerSignal::PlayingElse { who: title.as_deref().and_then(upnp::other_pc_in_title) }
            } else {
                SpeakerSignal::Free
            };
        }
        if let Some(r) = self.find_airplay_renderer(id) {
            if self.another_device_sends_to(&r) {
                return SpeakerSignal::PlayingElse { who: None };
            }
            let port = if r.port != 0 { r.port } else { r.airplay_port.unwrap_or(DEFAULT_AIRPLAY_PORT) };
            return if answers_on(SocketAddr::new(r.ip, port), STILL_THERE_WAIT) {
                crate::engine::cancel::speaker_answered();
                SpeakerSignal::Free
            } else {
                SpeakerSignal::NotResponding
            };
        }
        let sendspin = self.sendspin.discovery.lock().unwrap().as_ref().and_then(|d| d.find_by_id(id));
        let addr = match (sendspin, by_address) {
            (Some(r), _) => SocketAddr::new(r.ip, r.port),
            // An AirPlay speaker added by its address that the app hasn't
            // connected to since it started.
            (None, Some(m)) => match manual_speakers::resolve_ipv4(&m.host, m.port) {
                Ok(ip) => SocketAddr::new(IpAddr::V4(ip), m.port),
                Err(_) => return SpeakerSignal::NotResponding,
            },
            (None, None) => return SpeakerSignal::Free,
        };
        if answers_on(addr, STILL_THERE_WAIT) {
            crate::engine::cancel::speaker_answered();
            SpeakerSignal::Free
        } else {
            SpeakerSignal::NotResponding
        }
    }

    /// Whether speaker `id` can be asked what it plays: a UPnP speaker,
    /// found on the network or added by its address.
    pub(crate) fn says_what_it_plays(&self, id: &str) -> bool {
        self.discovery.as_ref().is_some_and(|d| d.find_by_id(id).is_some())
            || self.find_manual_speaker(id).is_some_and(|m| m.kind == ManualKind::Upnp)
    }

    /// Whether `r`'s announcement says another device sends to it, unless
    /// this PC played there within the last minute (its own session may
    /// still be announced for a moment after it ended).
    pub(crate) fn another_device_sends_to(&self, r: &crate::airplay::AirPlayRenderer) -> bool {
        const OWN_SESSION_ANNOUNCED_FOR: Duration = Duration::from_secs(60);
        let ours_lately = self
            .last_ended
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(id, at)| *id == r.stable_id() && at.elapsed() < OWN_SESSION_ANNOUNCED_FOR);
        let ours_now = self.session.lock().unwrap().as_ref().is_some_and(|s| s.stable_id() == r.stable_id());
        !ours_lately && !ours_now && r.another_device_sending()
    }

    /// Take the stream off the bound speaker after a long quiet, where the
    /// speaker lets that happen, so that it is free to others meanwhile:
    /// a UPnP speaker is told `Stop` and its session kept for
    /// [`Self::restart_upnp_stream_number`]; an AirPlay receiver is made silent
    /// and let go (connected again when sound starts). Others keep their
    /// stream. What was done; None for nothing.
    pub(crate) fn take_stream_off_number(self: &Arc<Self>, number: Option<u64>) -> Option<TakenOff> {
        let (avt, name, member, _device) = {
            let guard = self.session.lock().unwrap();
            if number.is_some_and(|n| n != self.session_number()) {
                return None;
            }
            let session = guard.as_ref()?;
            match session {
                ActiveSession::Upnp(r) => (r.renderer.av_transport_control_url.clone(), r.renderer.friendly_name.clone(), r.member.clone(), self.stopping_device(session, None)),
                ActiveSession::AirPlay(_) | ActiveSession::AirPlay2(_) => {
                    let id = guard.as_ref()?.stable_id();
                    let number = self.session_number();
                    drop(guard);
                    if let Some(h) = self.release_number_then(Some(number), true, Box::new(|| {}), None) {
                        let _ = h.join();
                    }
                    info!("took the stream off {} after a long quiet", id);
                    return Some(TakenOff::LetGo(id));
                }
                ActiveSession::Sendspin(_) | ActiveSession::MusicAssistant(_) => return None,
            }
        };
        if member.load(Ordering::Acquire) { return None; }
        if let Err(e) = upnp::stop(&avt) {
            warn!("UPnP Stop on {} failed: {}", name, e);
            return None;
        }
        info!("took the stream off {} after a long quiet", name);
        Some(TakenOff::Stopped)
    }

    /// Play the current transport only if this binding still owns its URI.
    /// A speaker that holds another source now (someone started something
    /// else there while this PC's stream was paused) is left as it is.
    pub(crate) fn play_held_stream(&self, number: u64) -> HeldStream {
        let (avt, uri, member) = {
            let guard = self.session.lock().unwrap();
            let Some(ActiveSession::Upnp(r)) = guard.as_ref().filter(|_| self.session_number() == number) else { return HeldStream::NotPlayed };
            (r.renderer.av_transport_control_url.clone(), r.stream_uri.clone(), r.member.clone())
        };
        let _asking = crate::engine::cancel::asking_speaker();
        let Ok((current, title)) = upnp::get_media_info(&avt) else { return HeldStream::NotPlayed };
        if current != uri && !current.trim().is_empty() && !same_origin(&current, &uri) {
            return HeldStream::OtherSource { who: title.as_deref().and_then(upnp::other_pc_in_title) };
        }
        if member.load(Ordering::Acquire) || current != uri || crate::engine::cancel::cancelled() || self.session_number() != number {
            return HeldStream::NotPlayed;
        }
        if self.play_current_upnp(&avt, number).is_ok() { HeldStream::Played } else { HeldStream::NotPlayed }
    }

    fn play_current_upnp(&self, avt: &str, number: u64) -> Result<()> {
        upnp::play(avt)?;
        if let Some(ActiveSession::Upnp(room)) = self.session.lock().unwrap().as_mut().filter(|_| self.session_number() == number) {
            room.played_at = Instant::now();
        }
        Ok(())
    }

    /// Give the bound UPnP speaker its stream again from the start: the
    /// same address with its metadata, then Play, so that nothing it held
    /// from before (a long pause, the stream taken off) plays first.
    pub(crate) fn restart_upnp_stream_number(&self, expected: Option<u64>) -> Result<(), String> {
        let (avt, uri, profile, number, member) = {
            let guard = self.session.lock().unwrap();
            let Some(ActiveSession::Upnp(r)) = guard.as_ref() else {
                return Err("not playing on a UPnP speaker".into());
            };
            let number = self.session_number();
            if expected.is_some_and(|n| n != number) || crate::engine::cancel::cancelled() {
                return Err(SUPERSEDED.into());
            }
            if let Some(job) = crate::engine::cancel::binding() {
                job.number.store(number, Ordering::Release);
            }
            (r.renderer.av_transport_control_url.clone(), r.stream_uri.clone(), r.profile, number, r.member.clone())
        };
        let didl = upnp::didl_lite_metadata(&uri, PRODUCT_NAME, self.config.initial_buffer_ms, profile);
        let given_at = Instant::now();
        let _asking = crate::engine::cancel::asking_speaker();
        if member.load(Ordering::Acquire) { return Err(SUPERSEDED.into()); }
        upnp::set_av_transport_uri(&avt, &uri, &didl, &upnp::TRANSPORT).map_err(|e| format!("{e:#}"))?;
        if member.load(Ordering::Acquire) || crate::engine::cancel::cancelled() || self.session_number() != number {
            return Err(SUPERSEDED.into());
        }
        upnp::play(&avt).map_err(|e| format!("{e:#}"))?;
        let mut guard = self.session.lock().unwrap();
        if let Some(ActiveSession::Upnp(r)) = guard.as_mut().filter(|_| self.session_number() == number) {
            r.stream_given_at = given_at;
            r.played_at = Instant::now();
        }
        Ok(())
    }

    /// Read under the session lock when identifying a particular binding.
    pub(crate) fn session_number(&self) -> u64 {
        self.speaker_control.session_number()
    }

    /// Reserve the device before Play so another connect waits through a cancelled start's Stop.
    fn wait_for_release(&self, id: &str, renderer: Option<&Renderer>) -> Result<DeviceUse, String> {
        let speaker = crate::engine::cancel::binding().map(|j| j.speaker.clone());
        let devices = self.device_uses.devices.lock().unwrap();
        let (mut devices, timeout) = self.device_uses.ended.wait_timeout_while(devices, Duration::from_secs(8), |devices| {
            devices.iter().any(|d| d.id == id
                || speaker.is_some() && d.speaker == speaker
                || d.renderer.as_ref().zip(renderer).is_some_and(|(a, b)| a.same_device_as(b)))
        }).unwrap();
        if timeout.timed_out() { return Err(format!("Timed out waiting for the previous session on {id} to stop.")); }
        check_job()?;
        Ok(self.device_uses.register(&mut devices, SessionDevice { id: id.to_string(), speaker, renderer: renderer.cloned() }))
    }

    fn stopping_device(&self, session: &ActiveSession, speaker: Option<crate::model::SpeakerId>) -> DeviceUse {
        let renderer = match session { ActiveSession::Upnp(s) => Some(s.renderer.clone()), _ => None };
        let device = SessionDevice { id: session.stable_id(), speaker, renderer };
        self.device_uses.register(&mut self.device_uses.devices.lock().unwrap(), device)
    }

    /// Record the release while the session lock still identifies the binding.
    pub(crate) fn releasing(&self, mut session: ActiveSession, speaker: Option<crate::model::SpeakerId>) -> ReleasingSession {
        *self.delay_check.lock().unwrap() = Default::default();
        match &mut session {
            ActiveSession::Upnp(s) => { s.stream_grant.take(); }
            _ => { self.push_grant.lock().unwrap().take(); }
        }
        let device = self.stopping_device(&session, speaker);
        ReleasingSession { session, device }
    }

    /// Cancel the connect under the same lock it uses to bind. Report whether it
    /// owned the session we took, even if its stop has to run on this thread.
    pub(crate) fn release_job(self: &Arc<Self>, job: &crate::engine::cancel::Binding) -> (bool, Option<std::thread::JoinHandle<()>>) {
        let session = {
            let mut guard = self.session.lock().unwrap();
            job.cancelled.store(true, Ordering::SeqCst);
            let number = job.number.load(Ordering::Acquire);
            if number != 0 && number == self.session_number() { guard.take().map(|s| self.releasing(s, Some(job.speaker.clone()))) } else { None }
        };
        self.stream_gate.revoke_cancelled_setups();
        self.prune_stream_clients();
        match session {
            Some(session) => (true, self.release_taken(session, true, Box::new(|| {}))),
            None => (false, None),
        }
    }

    /// A later session, even to the same speaker, belongs to another job.
    pub(crate) fn release_number_then(
        self: &Arc<Self>, number: Option<u64>, tell_speaker: bool, then: Box<dyn FnOnce() + Send>, job: Option<&crate::engine::cancel::Binding>,
    ) -> Option<std::thread::JoinHandle<()>> {
        self.release_speaker_number_then(number, tell_speaker, then, job, job.map(|j| j.speaker.clone()))
    }

    /// [`Self::release_number_then`] for the session of `speaker`: while the
    /// release tells the speaker to stop (a UPnP Stop, an AirPlay TEARDOWN),
    /// a connect to that speaker by its other way waits for it too.
    pub(crate) fn release_speaker_number_then(
        self: &Arc<Self>, number: Option<u64>, tell_speaker: bool, then: Box<dyn FnOnce() + Send>,
        job: Option<&crate::engine::cancel::Binding>, speaker: Option<crate::model::SpeakerId>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let session = {
            let mut guard = self.session.lock().unwrap();
            if number.is_none_or(|n| n == self.session_number()) && !job.is_some_and(|j| j.cancelled.load(Ordering::SeqCst)) {
                take_for_connect(&mut guard, self.session_number(), job).map(|s| {
                    // A UPnP session let go without telling the speaker is only unsubscribed.
                    let told = tell_speaker || !matches!(s, ActiveSession::Upnp(_));
                    self.releasing(s, speaker.filter(|_| told))
                })
            } else { None }
        };
        let Some(session) = session else {
            then();
            return None;
        };
        self.release_taken(session, tell_speaker, then)
    }

    fn release_taken(self: &Arc<Self>, session: ReleasingSession, tell_speaker: bool, then: Box<dyn FnOnce() + Send>) -> Option<std::thread::JoinHandle<()>> {
        *self.last_ended.lock().unwrap() = Some((session.session.stable_id(), Instant::now()));
        self.prune_stream_clients();
        let cell = Arc::new(Mutex::new(Some((session, then))));
        let app = self.clone();
        let stop = move |cell: &Mutex<Option<(ReleasingSession, Box<dyn FnOnce() + Send>)>>| {
            let Some((ReleasingSession { session, device }, then)) = cell.lock().unwrap().take() else { return };
            let airplay = matches!(&session, ActiveSession::AirPlay(_) | ActiveSession::AirPlay2(_));
            match session {
                ActiveSession::Upnp(s) if !tell_speaker => unsubscribe_all(&s),
                other if tell_speaker => {
                    let (name, id) = (other.friendly_name(), other.stable_id());
                    if other.silence() {
                        debug!("{} took the stop", name);
                        app.signals.push(&id, crate::engine::signals::SpeakerSignal::Silenced);
                    } else {
                        info!("{} didn't answer the stop; it plays out what it holds", name);
                    }
                }
                other => other.stop(),
            }
            if airplay { app.save_airplay_loss(); }
            drop(device);
            then();
        };
        let stop = Arc::new(stop);
        let (worker_cell, worker_stop) = (cell.clone(), stop.clone());
        match std::thread::Builder::new()
            .name("stream-to-speaker-release".into())
            .spawn(move || worker_stop(&worker_cell))
        {
            Ok(handle) => Some(handle),
            Err(e) => {
                // No thread to spare: let it go here instead.
                warn!("couldn't start the thread that lets the speaker go ({}); letting it go now", e);
                stop(&cell);
                None
            }
        }
    }

    // -------------------------------------------------------------------
    // Test sound, refused devices, advanced settings, Music Assistant's level, limits
    // -------------------------------------------------------------------

    pub(crate) fn start_delay_check(&self, connection: u64, way: crate::model::situation::WayChoice, shown_ms: u32) -> Option<crate::delay::check::Check> {
        use crate::delay::check::{Check, Setting};
        let status = self.delay_status()?;
        if status.progress != crate::delay::Progress::Done || way != Self::way_of_delay(&status) { return None; }
        let guard = self.session.lock().unwrap();
        let session = guard.as_ref().filter(|s| self.session_number() == connection && s.stable_id() == status.id)?;
        let setting = Setting { route: session.delay_route(), own_ms: status.figure.own_ms,
            floor_ms: status.figure.floor_ms, change_ms: status.change_ms };
        let check = Check::new(status.id, connection, way, setting, shown_ms);
        self.delay_check.lock().unwrap().active = Arc::downgrade(&check.audio);
        Some(check)
    }

    /// The way of playing a delay belongs to: the one a delay check of it is
    /// kept under.
    fn way_of_delay(status: &crate::delay::DelayStatus) -> crate::model::situation::WayChoice {
        use crate::model::situation::WayChoice;
        match status.kind {
            crate::delay::Kind::Upnp | crate::delay::Kind::Sendspin | crate::delay::Kind::MusicAssistant => WayChoice::Native,
            _ if status.choice == Some(crate::delay::DelayChoice::Steady) => WayChoice::AirPlaySteady,
            _ => WayChoice::AirPlayShort,
        }
    }

    pub(crate) fn finish_delay_check(&self, check: &crate::delay::check::Check, heard: crate::airplay::record::Heard) -> bool {
        use crate::delay::check::{Measurement, Route};
        {
            let mut slot = self.delay_check.lock().unwrap();
            if !slot.active.ptr_eq(&Arc::downgrade(&check.audio)) { return false; }
            slot.active = Default::default();
            if !check.audio.lock().unwrap().playing(Instant::now()) { return false; }
        }
        let Some(status) = self.delay_status().filter(|s| s.id == check.id && s.change_ms == check.setting.change_ms
            && s.progress == crate::delay::Progress::Done) else { return false };
        let measured = (heard == crate::airplay::record::Heard::Plays)
            .then(|| Measurement { setting: check.setting, ms: check.delay_ms() });
        {
            let guard = self.session.lock().unwrap();
            let Some(session) = guard.as_ref() else { return false };
            if self.session_number() != check.connection || session.delay_route() != check.setting.route { return false; }
            if let Some(m) = measured {
                if m.adjusted(None, status.figure.own_ms, status.figure.floor_ms, status.change_ms).is_none() { return false; }
                if crate::airplay::discovery::is_instance_id(&check.id) {
                    self.delay_check.lock().unwrap().temporary = Some((check.way, m));
                }
            }
        }
        let realtime = check.way == crate::model::situation::WayChoice::AirPlayShort;
        if let Route::AirPlay(way) = check.setting.route {
            if heard == crate::airplay::record::Heard::Plays || realtime {
                self.record_airplay_answer(&check.id, Some(way), realtime, heard);
            }
        }
        if let Some(m) = measured.filter(|_| !crate::airplay::discovery::is_instance_id(&check.id)) {
            let mut cfg = self.user_config.lock().unwrap();
            cfg.speaker_settings.entry(check.id.clone()).or_default().checked_delay.insert(check.way, m);
            cfg.save();
        }
        true
    }

    pub(crate) fn checked_delay_ms(&self, status: &crate::delay::DelayStatus, way: crate::model::situation::WayChoice, selected: bool) -> Option<u32> {
        let measurement = if crate::airplay::discovery::is_instance_id(&status.id) {
            self.delay_check.lock().unwrap().temporary.filter(|(w, _)| *w == way).map(|(_, m)| m)
        } else {
            self.user_config.lock().unwrap().speaker_settings.get(&status.id)?.checked_delay.get(&way).copied()
        }?;
        let route = if selected {
            self.session.lock().unwrap().as_ref().filter(|s| s.stable_id() == status.id).map(|s| s.delay_route())
        } else { None };
        if crate::airplay::discovery::is_instance_id(&status.id) && route.is_none() { return None; }
        measurement.adjusted(route, status.figure.own_ms, status.figure.floor_ms, status.change_ms)
    }

    pub(crate) fn ticks_playing(&self) -> bool {
        self.delay_check.lock().unwrap().active.upgrade()
            .is_some_and(|audio| audio.lock().unwrap().playing(Instant::now()))
    }

    /// Replace just this packet. Return whether the original PC sound was
    /// audible so the normal playback indicator still describes its source.
    pub(crate) fn replace_with_ticks(&self, samples: &mut [i16], ingress: Instant) -> Option<bool> {
        let slot = self.delay_check.lock().unwrap();
        let audio = slot.active.upgrade()?;
        let mut audio = audio.lock().unwrap();
        let source_heard = crate::silence::has_sound(samples);
        audio.replace(samples, ingress, Instant::now()).then_some(source_heard)
    }

    /// Play the test sound on whatever plays now: two short notes mixed
    /// into the stream.
    pub fn play_test_sound(&self) {
        let number = self.session.lock().unwrap().as_ref().map(|_| self.session_number());
        if let Some(number) = number { self.play_test_sound_on(number); }
    }

    pub(crate) fn play_test_sound_on(&self, number: u64) {
        *self.test_sound.lock().unwrap() = Some((number, 0));
    }

    pub(crate) fn stop_test_sound_on(&self, number: u64) {
        self.test_sound.lock().unwrap().take_if(|(session, _)| *session == number);
    }

    /// Whether the test sound is still playing.
    pub fn test_sound_playing(&self) -> bool {
        self.test_sound.lock().unwrap().is_some()
    }

    /// Mix the test sound into `samples` (interleaved, `channels` per
    /// frame), if one is playing.
    pub(crate) fn mix_test_sound(&self, samples: &mut [i16], channels: u16) {
        let mut guard = self.test_sound.lock().unwrap();
        let Some((number, pos)) = guard.as_mut() else { return };
        // Keep the session while mixing. If it is changing, leave the chime
        // at this frame for the next packet.
        let session = match self.session.try_lock() {
            Ok(session) => session,
            Err(std::sync::TryLockError::WouldBlock) => return,
            Err(std::sync::TryLockError::Poisoned(_)) => { *guard = None; return; }
        };
        if session.is_none() || self.session_number() != *number {
            *guard = None;
            return;
        }
        let ch = channels.max(1) as usize;
        for frame in samples.chunks_mut(ch) {
            if *pos >= CHIME_FRAMES {
                break;
            }
            let v = chime_at(*pos);
            for s in frame.iter_mut() {
                *s = (*s as i32 + v as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
            *pos += 1;
        }
        if *pos >= CHIME_FRAMES {
            *guard = None;
        }
    }

    fn set_chime_level(&self, id: &str, asked: Option<u8>, control: &VolumeControl, current: impl FnOnce() -> Result<u32>) -> Result<(), String> {
        let limit = self.volume_limit(id);
        let level = match (asked, limit) {
            (Some(level), _) => level.min(limit.unwrap_or(100)),
            (None, Some(limit)) => match current() {
                Ok(level) => {
                    control.samples().reported(level);
                    if level <= u32::from(limit) { return Ok(()); }
                    limit
                }
                // The chime's samples already enforce the ceiling.
                Err(_) => return Ok(()),
            },
            _ => return Ok(()),
        };
        check_job()?;
        if let Err(e) = control.set_volume_pct(u32::from(level)) {
            warn!("test chime: speaker refused level {level}: {e:#}");
        }
        Ok(())
    }

    /// The UPnP speaker a test chime on `id` goes to, and the id its
    /// settings are kept under: for a Sonos room, the room that leads its
    /// group.
    fn upnp_for_chime(&self, id: &str) -> Option<(String, Renderer)> {
        let (speaker, r) = self.discovery.as_ref().and_then(|d| d.find_by_id(id)).map(|r| (r.stable_id(), r)).or_else(|| {
            self.find_manual_speaker(id).filter(|m| m.kind == ManualKind::Upnp)
                .and_then(|m| self.manual_renderer(&m).map(|r| (m.id(), r)))
        })?;
        let own_udn = r.udn.clone();
        let r = self.upnp_coordinator(r, self.find_manual_speaker(id).is_some());
        let speaker = if own_udn == r.udn { speaker } else { r.stable_id() };
        Some((speaker, r))
    }

    /// *Unmute* in Help for the welcome's test speaker, which isn't where
    /// the sound plays: the speaker its chime went to is asked to unmute,
    /// and what it said about its mute follows its answer.
    pub(crate) fn unmute_chimed(&self, speaker: &crate::model::SpeakerId) {
        let Some((_, r)) = self.upnp_for_chime(speaker.as_str()) else { return };
        let result = match (r.group_volume_control_url(), r.rendering_control_control_url.as_deref()) {
            (Some(url), _) => upnp::set_group_mute(url, false),
            (None, Some(url)) => upnp::set_mute(url, false),
            (None, None) => return,
        };
        match result {
            Ok(()) => {
                if let Some(a) = self.hub.chime.lock().unwrap().as_mut().filter(|a| &a.speaker == speaker) {
                    a.muted = Some(false);
                }
            }
            Err(e) => warn!("test speaker refused the unmute: {e:#}"),
        }
    }

    /// Play the test chime on speaker `id`, which isn't the place, while
    /// the place's sound goes on: a second, short session of its own,
    /// ended after the chime. A UPnP speaker is given the chime's file at
    /// a path of the stream server of its own ([`CHIME_PATH`]) and Play;
    /// an AirPlay receiver gets a session of its own that sends the chime
    /// and then lets go. A speaker that plays something else is left
    /// alone (it gets the chime only once a person confirmed that it may
    /// stop what plays there). Runs on the caller's thread: network I/O.
    pub(crate) fn chime_beside(self: &Arc<Self>, id: &str, confirmed: bool, level: Option<u8>, in_window: bool, gen: u64, ask_own: bool) -> Result<(), String> {
        check_job()?;
        let _asking = crate::engine::cancel::asking_speaker();
        let name = self.speaker_name(id).unwrap_or_else(|| id.to_string());
        if !confirmed && matches!(self.look_at_speaker(id), crate::engine::signals::SpeakerSignal::PlayingElse { .. }) {
            return Err(format!("{name} is playing something else"));
        }
        check_job()?;
        if let Some((speaker, r)) = self.upnp_for_chime(id) {
            let _device = self.wait_for_release(&speaker, Some(&r))?;
            let local = self.local_ip_toward(r.ip)?;
            let uri = format!("http://{}{}?play={gen}", SocketAddr::new(local, self.stream_port()), CHIME_PATH);
            let didl = chime_didl(&uri);
            let avt = &r.av_transport_control_url;
            let samples = crate::volume_sync::ReceiverAudio::new(self.volume_limit(&speaker).map(u32::from), false);
            if let Some(a) = self.hub.chime.lock().unwrap().as_mut().filter(|a| a.gen == gen) {
                a.samples = samples.clone();
            }
            self.set_chime_level(&speaker, level, &VolumeControl::upnp(&r, &samples), || match r.group_volume_control_url() {
                Some(url) => upnp::get_group_volume(url),
                None => r.rendering_control_control_url.as_deref().ok_or_else(|| anyhow!("no volume control")).and_then(upnp::get_volume),
            })?;
            check_job()?;
            let refused = |error| self.upnp_failure_message(&name, &speaker, &StartError { error, formats_tried: 1, out_of_time: None });
            upnp::set_av_transport_uri(avt, &uri, &didl, &upnp::TRANSPORT).map_err(&refused)?;
            check_job()?;
            upnp::play(avt).map_err(refused)?;
            self.hub.chime_evidence(gen, crate::http_server::ChimeEvidence::Play { accepted: Instant::now(), ip: r.ip });
            info!("test chime on {name} beside the place");
            if !ask_own { return Ok(()); }
            // The welcome's chime plays. What the speaker says about its own
            // level and mute is asked now, so that the chime never waits for
            // it: the welcome's slider starts at that level, and Help knows
            // a mute. One that doesn't give its level isn't asked a second
            // time.
            let group = r.group_volume_control_url();
            let own = r.rendering_control_control_url.as_deref();
            let level = match (group, own) {
                (Some(url), _) => upnp::get_group_volume(url).ok(),
                (None, Some(url)) => upnp::get_volume(url).ok(),
                (None, None) => None,
            };
            let muted = level.and_then(|_| match (group, own) {
                (Some(url), _) => upnp::get_group_mute(url).ok(),
                (None, Some(url)) => upnp::get_mute(url).ok(),
                (None, None) => None,
            });
            if let Some(a) = self.hub.chime.lock().unwrap().as_mut().filter(|a| a.gen == gen) {
                a.level = level.map(|v| v.min(100) as u8);
                a.muted = muted;
            }
            return Ok(());
        }
        let manual = self.find_manual_speaker(id).filter(|m| m.kind == ManualKind::AirPlay);
        if self.find_airplay_renderer(id).is_none() && manual.is_none() {
            return Err(format!("{name} can't play a test chime"));
        }
        let hub = crate::http_server::StreamHub::new();
        let realtime_choice = self.delay_status_of(id).choice != Some(crate::delay::DelayChoice::Steady);
        let (session, _device) = chime_airplay(in_window, || self.start_airplay_from(id, manual.as_ref(), &hub, |_| {}),
            |id, name| self.pair_for_job(id, name))?;
        if let Err(e) = check_job() {
            session.silence();
            return Err(e);
        }
        if let Some(control) = session.volume_control() {
            let result = self.set_chime_level(&session.stable_id(), level, &control, || {
                session.level_on_connect().ok_or_else(|| anyhow!("the speaker didn't give its volume"))
            });
            if let Err(e) = result {
                if crate::engine::cancel::cancelled() { session.silence(); } else { session.stop(); }
                return Err(e);
            }
        }
        // The welcome's chime: the level this session started the speaker
        // at (its own where it gave one, else the one the app wrote) is
        // where the welcome's slider starts. Nothing is asked for it.
        if ask_own {
            if let Some(level) = session.level_on_connect() {
                if let Some(a) = self.hub.chime.lock().unwrap().as_mut().filter(|a| a.gen == gen) {
                    a.level = Some(level.min(100) as u8);
                }
            }
        }
        // The chime in the frames the audio loop sends, at their pace,
        // then silence while the receiver plays out what it holds.
        // What a receiver holds before it plays (its usual AirPlay buffer),
        // and a little more.
        let hold = Duration::from_millis(crate::user_config::AIRPLAY_LATENCY_MS_DEFAULT as u64 + 500);
        let frames_per_packet = WIRE_SAMPLE_RATE as usize / 100;
        let chime = chime_pcm(crate::WIRE_CHANNELS);
        let packets = chime.chunks(frames_per_packet * crate::WIRE_CHANNELS as usize);
        let silence = vec![0i16; frames_per_packet * crate::WIRE_CHANNELS as usize];
        let tail = hold.as_millis() as usize / 10;
        let start = Instant::now();
        for (n, samples) in packets.chain(std::iter::repeat(silence.as_slice()).take(tail)).enumerate() {
            if let Err(e) = check_job() {
                session.silence();
                return Err(e);
            }
            hub.publish(crate::http_server::PcmFrame(Arc::new(crate::http_server::samples_to_wav_le_bytes(samples))));
            let due = start + Duration::from_millis(10 * (n as u64 + 1));
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        if let Err(e) = check_job() {
            session.silence();
            return Err(e);
        }
        if let Some(probe) = session.evidence_probe() {
            self.hub.chime_evidence(gen, crate::http_server::ChimeEvidence::AirPlay {
                reached: session.reached(), ip: session.ip(), way: probe.read().way,
                realtime_choice: realtime_choice && probe.read().way.stream == crate::airplay::record::Stream::Realtime,
            });
        }
        session.stop();
        check_job()?;
        info!("test chime on {name} beside the place");
        Ok(())
    }

    /// A discovery report can name a possible group member in a refusal.
    /// Only the playing room’s own subscription can extend its live grant.
    pub(crate) fn reported_member(&self, key: &str, address: Peer) -> bool {
        if address.scope != 0 { return false; }
        let listed = self.discovery.as_ref().and_then(|d| d.find_by_id(key));
        let session = self.session.lock().unwrap();
        let playing = match session.as_ref() {
            Some(s @ ActiveSession::Upnp(room)) if s.stable_id() == key => Some(&room.renderer),
            _ => None,
        };
        listed.as_ref().into_iter().chain(playing).filter_map(|r| r.reported_members.as_ref())
            .max_by_key(|(at, _)| at).is_some_and(|(_, members)| members.iter().any(|ip| canonical_ip(*ip) == address.ip))
    }

    /// Note a refused request beside the connection whose stream it asked
    /// for. One that asked while no speaker played is offered the sound for
    /// this run; one that can't be put beside any speaker (an address no
    /// connection is known to have given, or none while two connections
    /// were live) is offered nothing: allowing it beside every speaker on
    /// a guess would give it more than it asked for.
    fn note_listener(&self, address: Peer, offer: Option<u64>, playing: bool) {
        let (speaker, session) = match self.stream_gate.offered_by(offer) {
            crate::stream_gate::Offer::By(s, n) => (Some(s), n),
            crate::stream_gate::Offer::NoSpeaker => (None, 0),
            crate::stream_gate::Offer::Unknown => {
                debug!("stream: refused {address}, which asked beside no connection this app knows");
                return;
            }
        };
        if playing && self.hidden_listeners.lock().unwrap().contains(&address) { return; }
        let name = (address.scope == 0).then(|| self.speaker_name_at(address.ip)).flatten().unwrap_or_else(|| address.to_string());
        let identity = self.device_identity(address);
        let mut list = self.listeners.lock().unwrap();
        let at = std::time::SystemTime::now();
        list.retain(|r| r.address != address || r.speaker != speaker || r.session == session);
        if let Some(row) = list.iter_mut().find(|r| r.address == address && r.session == session && r.speaker == speaker) {
            if row.identity.known() && identity.known() && row.identity != identity { row.hidden = false; }
            // A retry under Always block it must preserve the note that
            // offers to undo that choice, including where Undo returns.
            if row.previous_choice.is_none() { row.playing = playing; }
            row.at = at;
            row.name = name;
            row.identity = identity;
        } else {
            // Room for a new row comes from an earlier connection's rows,
            // oldest first; when this connection's own rows fill the list,
            // the ones that asked first stay.
            if list.len() >= REFUSALS_KEPT {
                if let Some(old) = list.iter().position(|r| r.session != session) {
                    list.remove(old);
                }
            }
            if list.len() < REFUSALS_KEPT {
                list.push(ListeningRequest { speaker, session, address, name, at, identity, hidden: false, playing, previous_choice: None, stopped: false });
            }
        }
    }

    pub fn listening_requests(&self) -> Vec<ListeningRequest> {
        self.listeners.lock().unwrap().clone()
    }

    pub(crate) fn listening_connection(&self) -> Option<(String, u64)> {
        let bound = self.session.lock().unwrap();
        let s = bound.as_ref()?;
        let number = match s {
            ActiveSession::Upnp(room) => room.stream_grant.as_ref()?.id(),
            _ => self.push_grant.lock().unwrap().as_ref()?.id(),
        };
        Some((s.stable_id(), number))
    }

    /// Make the refusal of `address` `by` older, for tests of what the
    /// pages say of a refusal of an earlier day.
    #[cfg(test)]
    pub(crate) fn backdate_refusal(&self, address: IpAddr, by: Duration) {
        let address = canonical_ip(address);
        for r in self.listeners.lock().unwrap().iter_mut().filter(|r| r.address == address.into()) {
            r.at -= by;
        }
    }

    fn device_identity(&self, address: Peer) -> crate::user_config::DeviceIdentity {
        let mut ids = Vec::new();
        if address.scope == 0 {
            if let Some(d) = &self.discovery {
                for r in d.renderers() {
                    if r.ip == address.ip && !r.udn_conflict {
                        ids.extend(r.udn);
                    }
                    ids.extend(r.confirmed_members.into_iter().filter(|(ip, _)| *ip == address.ip).map(|(_, id)| id));
                }
            }
            if ids.is_empty() {
                if let Some(d) = &self.airplay_discovery {
                    ids.extend(d.renderers().iter().filter(|r| r.ip == address.ip).map(|r| r.stable_id()));
                }
            }
            if ids.is_empty() {
                if let Some(d) = self.sendspin_discovery() {
                    ids.extend(d.renderers().iter().filter(|r| r.ip == address.ip).map(|r| r.stable_id()));
                }
            }
        }
        ids.sort();
        ids.dedup();
        crate::user_config::DeviceIdentity {
            discovery_id: (ids.len() == 1).then(|| ids.remove(0)),
            hardware: (self.neighbour)(address),
        }
    }

    /// Recheck remembered identities on admission (`new_request`) and on
    /// the open stream's regular gate check. A new request is let in only
    /// once the device is seen again at the address (see
    /// [`DeviceIdentity::confirmed_by`]); a stream that is open goes on
    /// until something shows another device there. A new owner of the same
    /// address must ask again.
    ///
    /// [`DeviceIdentity::confirmed_by`]: crate::user_config::DeviceIdentity::confirmed_by
    fn refresh_listener(&self, peer: Peer, new_request: bool) {
        let saved = |uc: &UserConfig| uc.allowed_devices.values().any(|list| list.iter().any(|d| d.address == peer));
        if !saved(&self.user_config.lock().unwrap()) {
            return;
        }
        // Who is at the address is asked of the searches and of Windows
        // without the settings locked. The gate is then changed with them
        // locked, from the entries as they are now: one taken back in the
        // meantime is not let in again.
        let now = self.device_identity(peer);
        let uc = self.user_config.lock().unwrap();
        for (speaker, list) in &uc.allowed_devices {
            if let Some(device) = list.iter().find(|d| d.address == peer) {
                if device.identity.confirmed_by(&now) {
                    self.stream_gate.allow_beside(speaker, peer);
                } else if new_request || !device.identity.matches(&now) {
                    self.stream_gate.stop_allowing_beside(speaker, peer);
                }
            }
        }
    }

    pub fn allow_for(&self, speaker: &str, address: impl Into<Peer>, name: Option<String>) {
        let address = address.into();
        let identity = self.device_identity(address);
        let remember = !speaker.is_empty() && identity.known();
        self.allow_identified(speaker, address, name, identity, remember);
    }

    /// Allow the device a refusal line offered it for, for as long as that
    /// line said (`until_close`: until this app closes; else whenever its
    /// speaker plays). When what is known about the device changed since,
    /// so that the line would offer something else now, nothing is allowed
    /// and the line is offered again as it reads now; one where another
    /// device has the address now allows nothing. Whether it was allowed.
    pub(crate) fn allow_refused(&self, row: &ListeningRequest, until_close: bool) -> bool {
        let now = self.device_identity(row.address);
        let Some(identity) = row.identity.merged(&now) else { return false };
        let speaker = row.speaker.as_deref().unwrap_or_default();
        if !speaker.is_empty() && until_close == identity.known() {
            let mut list = self.listeners.lock().unwrap();
            if let Some(r) = list.iter_mut().find(|r| r.address == row.address && r.speaker == row.speaker && r.session == row.session) {
                r.identity = identity;
                r.hidden = false;
            }
            return false;
        }
        let name = (row.name != row.address.to_string()).then(|| row.name.clone());
        self.allow_identified(speaker, row.address, name, identity, !speaker.is_empty() && !until_close);
        true
    }

    /// Allow `address` beside `speaker`: saved when `remember`, else for
    /// this run.
    fn allow_identified(&self, speaker: &str, address: Peer, name: Option<String>, identity: crate::user_config::DeviceIdentity, remember: bool) {
        let device = crate::user_config::AllowedDevice { address, name, identity };
        let key = (speaker.to_owned(), address);
        let mut uc = self.user_config.lock().unwrap();
        let remove = |map: &mut std::collections::HashMap<String, Vec<crate::user_config::AllowedDevice>>| {
            let devices = map.get_mut(speaker)?;
            let old = devices.iter().position(|d| d.address == address).map(|i| devices.remove(i));
            if devices.is_empty() { map.remove(speaker); }
            old
        };
        remove(&mut uc.temporary_devices);
        let previous = remove(&mut uc.allowed_devices);
        if remember {
            uc.allowed_devices.entry(speaker.into()).or_default().push(device.clone());
        }
        let mut pending = self.unsaved_revocations.lock().unwrap();
        let save_needed = remember || previous.is_some() || pending.contains_key(&key);
        let saved = !save_needed || uc.try_save().is_ok();
        if saved {
            pending.remove(&key);
        } else if let Some(previous) = previous {
            pending.insert(key, previous.name);
        }
        if !remember || !saved {
            remove(&mut uc.allowed_devices);
            uc.temporary_devices.entry(speaker.into()).or_default().push(device);
        }
        if speaker.is_empty() {
            let mut allowed = self.allowed.lock().unwrap();
            if !allowed.iter().any(|(a, _)| *a == address) {
                allowed.push((address, self.stream_gate.issue(None, [], [address])));
            }
        } else {
            self.stream_gate.allow_beside(speaker, address);
        }
    }

    pub fn stop_allowing(&self, speaker: &str, address: impl Into<Peer>) {
        let address = address.into();
        let mut uc = self.user_config.lock().unwrap();
        let remove = |map: &mut std::collections::HashMap<String, Vec<crate::user_config::AllowedDevice>>| {
            let list = map.get_mut(speaker)?;
            let index = list.iter().position(|d| d.address == address)?;
            let removed = list.remove(index);
            if list.is_empty() { map.remove(speaker); }
            Some(removed)
        };
        remove(&mut uc.temporary_devices);
        let saved = remove(&mut uc.allowed_devices);
        self.stream_gate.stop_allowing_beside(speaker, address);
        if speaker.is_empty() { self.allowed.lock().unwrap().retain(|(a, _)| *a != address); }
        self.prune_stream_clients();
        let key = (speaker.to_owned(), address);
        let mut failures = self.unsaved_revocations.lock().unwrap();
        if saved.is_some() || failures.contains_key(&key) {
            if uc.try_save().is_ok() { failures.remove(&key); }
            else { failures.entry(key).or_insert_with(|| saved.and_then(|d| d.name)); }
        }
    }

    pub(crate) fn unsaved_revocations(&self) -> std::collections::BTreeMap<(String, Peer), Option<String>> {
        let cfg = self.user_config.lock().unwrap();
        let mut pending = self.unsaved_revocations.lock().unwrap();
        if cfg.save_health().problem().is_none() { pending.clear(); }
        pending.clone()
    }

    pub fn forget_allowed(&self, speaker: &str) {
        let addresses: Vec<_> = {
            let uc = self.user_config.lock().unwrap();
            uc.allowed_devices.get(speaker).into_iter().chain(uc.temporary_devices.get(speaker)).flatten().map(|d| d.address).collect()
        };
        for a in addresses { self.stop_allowing(speaker, a); }
    }

    pub(crate) fn allowances(&self) -> Vec<(String, crate::user_config::AllowedDevice, crate::user_config::ListeningScope)> {
        use crate::user_config::ListeningScope::*;
        // Copies first: who is at an address is asked of the searches and
        // of Windows without the settings locked.
        let (saved, temporary) = {
            let uc = self.user_config.lock().unwrap();
            (uc.allowed_devices.clone(), uc.temporary_devices.clone())
        };
        let mut devices = Vec::new();
        for (s, list) in saved {
            for d in list.into_iter().filter(|d| d.identity.known()) {
                let scope = if d.identity.confirmed_by(&self.device_identity(d.address)) { Remembered } else { AwaitingIdentity };
                devices.push((s.clone(), d, scope));
            }
        }
        for (s, list) in temporary {
            devices.extend(list.into_iter().map(|d| (s.clone(), d, UntilClose)));
        }
        devices.sort_by(|a,b| a.0.cmp(&b.0));
        devices
    }

    pub fn allowed_for(&self, speaker: &str) -> Vec<crate::user_config::AllowedDevice> {
        self.allowances().into_iter().filter(|(s, _, scope)| s == speaker && *scope != crate::user_config::ListeningScope::AwaitingIdentity).map(|(_,d,_)| d).collect()
    }

    /// The grant for a session of `speaker` (its id): its own addresses
    /// `peers`, and the devices allowed for that speaker by any way of
    /// reaching it that Settings lists with it (its UPnP and its AirPlay
    /// entry), a remembered one only once it is seen again at its address.
    fn grant_session(&self, speaker: &str, peers: Vec<IpAddr>) -> Grant {
        self.issue_session_grant(self.session_listeners(speaker, peers))
    }

    #[cfg(test)]
    fn push_listeners(&self, session: &ActiveSession) -> Option<SessionListeners> {
        if matches!(session, ActiveSession::Upnp(_)) { return None; }
        let ip = session.ip();
        let peers = if ip.is_unspecified() { Vec::new() } else { vec![ip] };
        Some(self.session_listeners(&session.stable_id(), peers))
    }

    fn session_listeners(&self, speaker: &str, peers: Vec<IpAddr>) -> SessionListeners {
        let ways = crate::engine::facts::ways_of(self, speaker);
        let (saved, temporary): (Vec<_>, Vec<_>) = {
            let uc = self.user_config.lock().unwrap();
            let of = |map: &std::collections::HashMap<String, Vec<crate::user_config::AllowedDevice>>| {
                ways.iter().flat_map(|w| map.get(w).into_iter().flatten().cloned()).collect::<Vec<_>>()
            };
            (of(&uc.allowed_devices), of(&uc.temporary_devices))
        };
        // Who is at an address is asked without the settings locked.
        let saved = saved.into_iter().filter(|d| d.identity.confirmed_by(&self.device_identity(d.address)));
        let allowed: Vec<Peer> = saved.chain(temporary).map(|d| d.address).collect();
        SessionListeners { ways, peers, allowed }
    }

    fn issue_session_grant(&self, listeners: SessionListeners) -> Grant {
        let SessionListeners { ways, peers, allowed } = listeners;
        // Taken back meanwhile: not let in.
        let uc = self.user_config.lock().unwrap();
        let still = |a: &Peer| ways.iter().any(|w| {
            uc.allowed_devices.get(w).into_iter().chain(uc.temporary_devices.get(w)).flatten().any(|d| d.address == *a)
        });
        let allowed: Vec<Peer> = allowed.into_iter().filter(still).collect();
        let cancelled = crate::engine::cancel::binding().map(|job| job.cancelled.clone());
        self.stream_gate.issue_for(Some(ways[0].clone()), ways[1..].to_vec(), peers, allowed, cancelled)
    }

    pub fn allow_device(&self, address: IpAddr) { self.allow_for("", address, self.speaker_name_at(address)); }

    /// Give a speaker time to start fetching after Play, including on resume.
    pub(crate) fn playback_starting(&self, connection: u64) -> bool {
        const STARTING: Duration = Duration::from_secs(5);
        let session = self.session.lock().unwrap();
        if self.session_number() != connection { return false; }
        match session.as_ref() {
            Some(ActiveSession::Upnp(room)) => room.played_at.elapsed() < STARTING,
            Some(s) => self.session_started.lock().unwrap().as_ref()
                .is_some_and(|(id, at)| *id == s.stable_id() && at.elapsed() < STARTING),
            None => false,
        }
    }

    /// One observation of the bound renderer and the HTTP readers. A changed
    /// session cannot provide evidence for the connection shown in the panel.
    pub(crate) fn upnp_reception(&self, connection: u64) -> Option<UpnpReception> {
        let bound = self.session.lock().unwrap();
        let ActiveSession::Upnp(room) = bound.as_ref()? else { return None };
        if self.session_number() != connection { return None; }
        let listeners = self.hub.listeners();
        if listeners.iter().any(|p| p.scope == 0 && room.renderer.own_addresses().any(|ip| canonical_ip(ip) == p.ip)) {
            let coordinator = room.renderer.is_group().then(|| room.renderer.room_name().to_owned());
            return Some(UpnpReception::Renderer { coordinator });
        }
        drop(bound);
        Some(match listeners.into_iter().find(|p| !p.ip.is_loopback()) {
            Some(peer) => {
                let name = (peer.scope == 0).then(|| self.speaker_name_at(peer.ip)).flatten().unwrap_or_else(|| peer.to_string());
                UpnpReception::Other(name)
            }
            None => UpnpReception::NoReader,
        })
    }

    /// The reconnect policy keeps an admitted companion's existing stream alive.
    pub(crate) fn session_has_reader(&self, speaker: &str) -> bool {
        self.hub.listeners().into_iter().any(|peer| self.stream_gate.peer_allowed_for(speaker, peer))
    }

    pub(crate) fn listening_notice(&self, place: &crate::model::SpeakerId, key: &str, session: u64) -> Option<crate::model::facts::ListeningNotice> {
        self.listening_notices(place, key, session).into_iter().next()
    }

    pub(crate) fn listening_notices(&self, place: &crate::model::SpeakerId, key: &str, session: u64) -> Vec<crate::model::facts::ListeningNotice> {
        use crate::user_config::ListeningScope;
        use crate::model::facts::{ListeningNotice, ListeningState::*};
        let rows = self.listening_requests();
        if rows.is_empty() { return Vec::new(); }
        let mode = self.listening_mode();
        let allowed = self.allowances();
        let mut notices = Vec::new();
        let readers = self.hub.listeners();
        for row in rows.iter().filter(|r| r.session == session && !r.hidden && r.speaker.as_deref() == Some(key)) {
            let permission = allowed.iter().find(|(s, d, scope)| s == key && d.address == row.address && *scope != ListeningScope::AwaitingIdentity);
            let state = if row.stopped { Blocked }
                else if row.previous_choice.is_some() && mode == ListeningMode::AlwaysAllow { AllAllowed }
                else if row.previous_choice.is_some() && mode == ListeningMode::AlwaysBlock { OthersBlocked }
                else if mode == ListeningMode::AlwaysAllow { continue }
                else if permission.is_some() { if row.playing { AllowedWhilePlaying } else { Allowed } }
                else if self.stream_gate.grants_peer(row.address) { continue }
                else if row.playing && mode == ListeningMode::TellMe { Playing }
                else if !row.playing && mode == ListeningMode::AlwaysBlock { Refused }
                else { continue };
            notices.push(ListeningNotice {
                reading: readers.contains(&row.address),
                part_of: self.reported_member(key, row.address), speaker: place.clone(), session, address: row.address,
                name: (row.name != row.address.to_string()).then(|| row.name.clone()), state,
                temporary: permission.map_or(!row.identity.known(), |(_,_,scope)| *scope == ListeningScope::UntilClose),
                more: 0, ambiguous: rows.iter().any(|other| other.address != row.address && other.name == row.name),
            });
        }
        let more = notices.iter().skip(1).filter(|n| matches!(n.state, Playing | Refused)).count();
        if let Some(first) = notices.first_mut() { first.more = more; }
        notices
    }

    pub(crate) fn listening_action(&self, session: u64, address: Peer, action: crate::model::command::ListeningAction) -> bool {
        use crate::model::command::ListeningAction::*;
        let Some((speaker, current)) = self.listening_connection() else { return false };
        if current != session { return false; }
        let Some(row) = self.listening_requests().into_iter().find(|r| r.session == session && r.address == address && !r.hidden) else { return false };
        let mode = self.listening_mode();
        let mut previous = None;
        match action {
            Hide => {
                if row.playing { self.hidden_listeners.lock().unwrap().insert(address); }
            }
            Stop if row.playing && mode == ListeningMode::TellMe && !self.stream_gate.grants_peer(address) => self.stop_listener(&row),
            UndoStop if row.stopped => self.allow_again(address),
            Allow { until_close } if mode != ListeningMode::AlwaysAllow && !row.stopped => {
                if !self.allow_refused(&row, until_close) { return false; }
            }
            UndoAllow => self.stop_allowing(&speaker, address),
            AllowAny | BlockOthers => {
                previous = Some(PreviousChoice(self.user_config.lock().unwrap().listening_choice()));
                self.set_listening_mode(if action == AllowAny { ListeningMode::AlwaysAllow } else { ListeningMode::AlwaysBlock });
            }
            UndoAny => {
                let Some(previous) = row.previous_choice else { return false };
                self.apply_listening_choice(previous.0);
            }
            _ => return false,
        }
        if let Some(r) = self.listeners.lock().unwrap().iter_mut().find(|r| r.session == session && r.address == address) {
            match action {
                Hide => r.hidden = true,
                Stop => r.stopped = true,
                AllowAny | BlockOthers => r.previous_choice = previous,
                _ => {}
            }
        }
        true
    }

    /// A speaker's name by its address, when discovery knows it.
    fn speaker_name_at(&self, peer: IpAddr) -> Option<String> {
        let upnp = self.discovery.as_ref().and_then(|d| {
            let rooms = d.renderers();
            rooms.iter()
                .find(|r| r.own_addresses().any(|ip| canonical_ip(ip) == peer))
                .map(|r| r.room_name().to_owned())
                .or_else(|| rooms.iter().flat_map(|r| &r.hidden_devices).find(|(ip, _)| canonical_ip(*ip) == peer).map(|(_, name)| name.clone()))
        });
        upnp.or_else(|| {
            self.airplay_discovery
                .as_ref()
                .and_then(|d| d.renderers().into_iter().find(|r| canonical_ip(r.ip) == peer).map(|r| r.friendly_name))
        }).or_else(|| self.sendspin_discovery()?.renderers().into_iter().find(|r| r.ip == peer).map(|r| r.friendly_name))
    }

    /// The level this PC sends to Music Assistant (0–100).
    pub fn ma_level(&self) -> u8 {
        self.sendspin.ma_level.load(Ordering::Relaxed)
    }

    /// Set the level this PC sends to Music Assistant; remembered.
    pub fn set_ma_level(&self, level: u8) {
        let level = level.min(self.volume_limit(crate::sendspin_app::MA_OUTPUT_ID).unwrap_or(100));
        self.sendspin.ma_level.store(level, Ordering::Relaxed);
        let mut uc = self.user_config.lock().unwrap();
        if uc.ma_level != Some(level) {
            uc.ma_level = Some(level);
            uc.save();
        }
    }

    /// A speaker's *Never louder than*, if set below 100.
    pub fn volume_limit(&self, id: &str) -> Option<u8> {
        self.speaker_settings(id).volume_limit.filter(|l| *l < 100)
    }

    /// Apply a newly saved maximum to the session that owns it.
    pub(crate) fn apply_bound_volume_limit(&self, edited: &[String]) {
        let bound = self.session.lock().unwrap();
        let Some(session) = bound.as_ref() else { return };
        let id = session.stable_id();
        if !edited.contains(&id) { return; }
        let limit = self.volume_limit(&id);
        if let Some(control) = session.volume_control() { control.samples().limit(limit.map(u32::from)); }
        let Some(limit) = limit else { return };
        if matches!(session, ActiveSession::MusicAssistant(_)) {
            if self.ma_level() > limit { self.set_ma_level(limit); }
        } else if self.current_volume().is_some_and(|v| v > u32::from(limit)) {
            let level = u32::from(limit);
            self.speaker_control.send(SpeakerCommand::Volume(level));
            if self.vsync.window_changed(level) {
                drop(bound);
                push_windows_level(&self.windows_volume, level, self.vsync.is_muted());
            }
        }
    }

    /// The bound speaker's limit.
    fn bound_limit(&self) -> Option<u8> {
        let id = self.session.lock().unwrap().as_ref().map(|s| s.stable_id())?;
        self.volume_limit(&id)
    }


}

// -----------------------------------------------------------------------------
// Session lifecycle helpers
// -----------------------------------------------------------------------------

/// How long after Play a renderer may take to come for the stream before
/// that is worth a warning.
const FETCH_EXPECTED_WITHIN: Duration = Duration::from_secs(10);

/// How long a connect may take: every offer, retry and question to the
/// speaker together. Each action's own limit (30 s for SetAVTransportURI
/// and Play) still applies; the budget only takes the smaller.
const CONNECT_BUDGET: Duration = Duration::from_secs(45);

/// Budget a new offer needs to start. A speaker that turns an offer down
/// at once does so in well under a second, so this only stops an offer
/// after slow ones: with less left, a speaker that answers in a few
/// seconds per action would be cut off by the budget anyway, and the
/// person would be told nothing new.
const MIN_LEFT_FOR_OFFER: Duration = Duration::from_secs(10);

/// Budget the second Play after a 701 needs: half a second's pause, then
/// a Play that a renderer which has finished taking the URI answers at
/// once.
const MIN_LEFT_FOR_RETRY: Duration = Duration::from_secs(5);

/// An action with less budget than this is not sent: no answer could
/// arrive in time.
const MIN_LEFT_FOR_ACTION: Duration = Duration::from_millis(500);

/// How long the speaker may keep the person waiting before the banner
/// says it is waiting for the speaker.
const WAITING_NOTICE_AFTER: Duration = Duration::from_secs(3);

/// What a renderer is offered: this PC's stream address on its network
/// (`http://<ip>:<port>`), the stream profile it played last time, if
/// any, and how long the connect may take ([`CONNECT_BUDGET`] in the
/// app). `initial_buffer_ms` (`--initial-buffer-ms`) reaches the metadata
/// builder, which leaves it out: no renderer is sent a buffer hint.
pub struct StreamOffer {
    pub base_url: String,
    pub remembered: Option<StreamProfile>,
    pub initial_buffer_ms: u32,
    pub budget: Duration,
}

/// Why a renderer didn't start: its last answer, after this many stream
/// profiles were offered. `out_of_time`: the connect's budget (this long)
/// ran out before the speaker had answered.
#[derive(Debug)]
pub struct StartError {
    pub error: anyhow::Error,
    pub formats_tried: usize,
    pub out_of_time: Option<Duration>,
}

/// Where a connect is, for the banner: which offer (0 is the first), and
/// whether it has been waiting more than [`WAITING_NOTICE_AFTER`] for the
/// speaker's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectStep {
    pub offer: usize,
    pub waiting: bool,
}

impl ConnectStep {
    /// The banner's line under "Connecting to …", or None for the usual
    /// one.
    pub fn text(self) -> Option<String> {
        let way = if self.offer >= 2 { "a third way" } else { "another way" };
        match (self.offer, self.waiting) {
            (0, false) => None,
            (0, true) => Some("Waiting for the speaker to answer…".into()),
            (1, false) => Some("The speaker didn't take the stream. Offering it another way…".into()),
            (_, false) => Some("The speaker didn't take that either. Offering the stream a third way…".into()),
            (_, true) => Some(format!("Offering the stream {way}. Waiting for the speaker to answer…")),
        }
    }
}

/// The time a connect has left.
struct Budget {
    until: Instant,
}

impl Budget {
    /// Time left for the connect: none once a newer choice superseded it,
    /// so it stops before its next request.
    fn left(&self) -> Duration {
        if crate::engine::cancel::cancelled() {
            return Duration::ZERO;
        }
        self.until.saturating_duration_since(Instant::now())
    }

    /// `own`, shortened to what is left; None when too little is left to
    /// send the action at all.
    fn limits(&self, own: &crate::device_http::Limits) -> Option<crate::device_http::Limits> {
        let left = self.left();
        (left >= MIN_LEFT_FOR_ACTION).then(|| own.within(left))
    }
}

/// The connect's budget ran out before an action could be sent.
#[derive(Debug)]
struct OutOfTime(&'static str);

impl std::fmt::Display for OutOfTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: no time left to send it", self.0)
    }
}

impl std::error::Error for OutOfTime {}

/// Run one action of a connect. If the speaker keeps it waiting longer
/// than [`WAITING_NOTICE_AFTER`], `progress` hears so, and hears again
/// once the answer is in.
fn waiting_on<T>(progress: &(dyn Fn(ConnectStep) + Sync), offer: usize, action: impl FnOnce() -> T) -> T {
    let (done, finished) = crossbeam_channel::bounded::<()>(0);
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new().name("stream-to-speaker-connect-notice".into()).spawn_scoped(scope, move || {
            let late = finished.recv_timeout(WAITING_NOTICE_AFTER) == Err(crossbeam_channel::RecvTimeoutError::Timeout);
            if late {
                progress(ConnectStep { offer, waiting: true });
            }
            late
        });
        let result = action();
        drop(done);
        if watcher.ok().and_then(|w| w.join().ok()).unwrap_or(false) {
            progress(ConnectStep { offer, waiting: false });
        }
        result
    })
}

/// A started session, and what the speaker's settings should remember
/// from now on (see [`stream_profile::to_remember`]).
pub struct Started {
    pub session: RendererSession,
    pub remember: Option<StreamProfile>,
}

/// What a failed offer says about the profile offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Refused for its content: SetAVTransportURI with 714 (Illegal
    /// MIME-type) or 716 (Resource not found); Play with 702 (No
    /// contents), 703 (Read error), 704 (Format not supported for
    /// playback), 714 or 716. Another profile may be taken.
    Content,
    /// Play refused without saying why (no UPnP code, or the generic
    /// 501): another profile may be taken, but this says too little to
    /// move the speaker off the original stream for good.
    Unclear,
    /// Anything else ends the connect: no answer (another profile won't
    /// change that), the transport's state (701 after its retry, 705,
    /// 715, 718: busy, locked, not ready), other codes.
    End,
}

fn verdict(e: &anyhow::Error, at_play: bool) -> Verdict {
    let Some(a) = e.downcast_ref::<upnp::ActionError>() else { return Verdict::End };
    if !matches!(a.failure, upnp::Failure::Refused { .. }) {
        return Verdict::End;
    }
    match (at_play, a.fault_code()) {
        (false, Some(714 | 716)) => Verdict::Content,
        (true, Some(702 | 703 | 704 | 714 | 716)) => Verdict::Content,
        (true, None | Some(501)) => Verdict::Unclear,
        _ => Verdict::End,
    }
}

/// Start `renderer` playing the stream: each profile in turn (see
/// [`stream_profile::Offers`]) gets a clean Stop, SetAVTransportURI and
/// Play, until one is taken; a refusal of the profile moves on to the
/// next, anything else ends the attempt. The renderer is asked which types
/// it plays only when an offer depends on that. Then subscribe to its
/// volume events.
pub fn start_session(
    renderer: Renderer,
    offer: &StreamOffer,
    callback_url: &str,
    stream_grant: Option<Grant>,
    progress: &(dyn Fn(ConnectStep) + Sync),
) -> Result<Started, StartError> {
    let name = renderer.display_name();
    info!("targeting speaker: {} ({})", name, renderer.ip);
    let budget = Budget { until: Instant::now() + offer.budget };
    let avt = renderer.av_transport_control_url.as_str();
    let ask = || match (&renderer.connection_manager_control_url, budget.limits(&upnp::PROTOCOL_LIST)) {
        (Some(url), Some(limits)) => match upnp::get_protocol_info(url, &limits) {
            Ok(list) => Sinks::Listed(list),
            Err(e) => {
                debug!("UPnP: {}: no list of the types it plays: {:#}", name, e);
                Sinks::Unknown
            }
        },
        _ => Sinks::Unknown,
    };
    let mut offers = stream_profile::Offers::new(renderer.is_sonos(), offer.remembered);
    let mut current = offers.get(0, &ask);
    if let Some((profile, why)) = current {
        info!("UPnP: {}: offering {}, because {}", name, profile, why);
    }
    let mut taken = None;
    // The original stream refused for its content in this connect: the
    // only reason to remember another profile.
    let mut original_refused = false;
    let mut i = 0;
    while let Some((profile, _)) = current {
        let mut uri = format!("{}{}", offer.base_url, profile.path());
        if let Some(grant) = &stream_grant { uri.push_str(&format!("?connection={}", grant.id())); }
        let didl = upnp::didl_lite_metadata(&uri, PRODUCT_NAME, offer.initial_buffer_ms, profile);
        // Stop first to clear any "Transport Locked" (Sonos 705)
        // carry-over, and what an offer before this one left.
        if let Some(limits) = budget.limits(&upnp::SHORT) {
            let _ = waiting_on(progress, i, || upnp::stop_within(avt, &limits));
        }
        std::thread::sleep(Duration::from_millis(100));
        let given_at = Instant::now();
        let mut at_play = false;
        let started = (|| {
            let limits = budget.limits(&upnp::TRANSPORT).ok_or(OutOfTime("SetAVTransportURI"))?;
            waiting_on(progress, i, || upnp::set_av_transport_uri(avt, &uri, &didl, &limits))?;
            at_play = true;
            std::thread::sleep(Duration::from_millis(100));
            play_taken_uri(avt, &budget, progress, i)
        })();
        let e = match started {
            Ok(()) => {
                info!("UPnP: {} took {}", name, profile);
                taken = Some((profile, uri, given_at, Instant::now()));
                break;
            }
            Err(e) => e,
        };
        let out_of_time = (e.downcast_ref::<OutOfTime>().is_some()
            || (budget.left() < MIN_LEFT_FOR_ACTION && no_answer_in_time(&e)))
        .then_some(offer.budget);
        let verdict = verdict(&e, at_play);
        if profile == StreamProfile::Legacy && verdict == Verdict::Content {
            original_refused = true;
        }
        let moving_on = verdict != Verdict::End && offers.has(i + 1) && budget.left() >= MIN_LEFT_FOR_OFFER;
        let next = if moving_on {
            progress(ConnectStep { offer: i + 1, waiting: false });
            waiting_on(progress, i + 1, || offers.get(i + 1, &ask))
        } else {
            None
        };
        match next {
            Some((next, why)) => {
                info!("UPnP: {} didn't take {}: {:#}; offering {}, because {}", name, profile, e, next, why);
                current = Some((next, why));
                i += 1;
            }
            None => {
                // The renderer may hold our URI and still start on it:
                // tell it to let go, so a failure reported here is not a
                // speaker playing. Best-effort, with Stop's own limit:
                // this is cleaning up, not a step of the connect.
                if at_play {
                    let _ = upnp::stop(avt);
                }
                // The speaker's own answer, in full, for whoever reads the
                // log.
                warn!("UPnP: {} ({}): {:#}", name, renderer.ip, e);
                return Err(StartError { error: e, formats_tried: i + 1, out_of_time });
            }
        }
    }
    let Some((profile, stream_uri, stream_given_at, played_at)) = taken else {
        return Err(StartError { error: anyhow!("no stream profile to offer"), formats_tried: 0, out_of_time: None });
    };

    // Volume events, with SUBSCRIBE's own limit: the speaker is playing,
    // and a subscription cut short by the budget would leave the whole
    // session without volume sync.
    let gena = GenaManager::new(callback_url.to_string());
    // Groups subscribe to GroupRenderingControl (GroupVolume events —
    // the group slider), standalone speakers to RenderingControl.
    if let Some(url) = renderer.volume_event_url() {
        match gena.subscribe(url) {
            Ok(_) => { gena.clone().spawn_renewer(); }
            Err(e) => warn!("GENA subscribe failed (continuing without volume sync): {}", e),
        }
    }

    // Transport events: whether the speaker re-buffers, or plays something
    // else now that someone else has taken it.
    let transport = renderer.av_transport_event_url.clone().and_then(|url| {
        let t = GenaManager::new(callback_url.to_string());
        match t.subscribe(&url) {
            Ok(_) => {
                t.clone().spawn_renewer();
                Some(t)
            }
            Err(e) => {
                debug!("transport events unavailable from {}: {}", renderer.friendly_name, e);
                None
            }
        }
    });

    // A Sonos room's topology events: rooms that join its group, or the
    // room taken into another room's group.
    let topology = renderer
        .zone_group_topology_control_url
        .as_deref()
        .filter(|_| renderer.is_sonos())
        .and_then(crate::sonos::topology_event_url)
        .and_then(|url| {
            let t = GenaManager::new(callback_url.to_string());
            match t.subscribe(&url) {
                Ok(_) => {
                    t.clone().spawn_renewer();
                    Some(t)
                }
                Err(e) => {
                    debug!("topology events unavailable from {}: {}", renderer.friendly_name, e);
                    None
                }
            }
        });

    let session = RendererSession {
        member: Default::default(),
        samples: Default::default(),
        renderer,
        gena,
        transport,
        topology,
        stream_uri,
        stream_grant,
        id_override: None,
        profile,
        stream_given_at,
        played_at,
    };
    Ok(Started { session, remember: stream_profile::to_remember(offer.remembered, profile, original_refused) })
}

/// How long a renderer that is still taking the URI gets before Play is
/// sent again.
const PLAY_RETRY_WAIT: Duration = Duration::from_millis(500);

/// Play, right after the renderer accepted our URI, within the connect's
/// budget. A renderer still busy taking it answers 701 ("Transition not
/// available"), so that answer gets Play once more after a moment, when
/// the budget leaves room for it.
fn play_taken_uri(avt: &str, budget: &Budget, progress: &(dyn Fn(ConnectStep) + Sync), offer: usize) -> Result<()> {
    let limits = budget.limits(&upnp::TRANSPORT).ok_or(OutOfTime("Play"))?;
    let mut result = waiting_on(progress, offer, || upnp::play_within(avt, &limits));
    if result.as_ref().err().and_then(upnp::fault_code) == Some(701) && budget.left() >= MIN_LEFT_FOR_RETRY {
        std::thread::sleep(PLAY_RETRY_WAIT);
        if let Some(limits) = budget.limits(&upnp::TRANSPORT) {
            result = waiting_on(progress, offer, || upnp::play_within(avt, &limits));
        }
    }
    result
}

/// Whether `e` is an action the speaker didn't answer in time.
fn no_answer_in_time(e: &anyhow::Error) -> bool {
    e.downcast_ref::<upnp::ActionError>()
        .is_some_and(|a| matches!(a.failure, upnp::Failure::NoAnswer(crate::device_http::HttpError::NoAnswer(_))))
}

/// End every event subscription of `session`.
fn unsubscribe_all(session: &RendererSession) {
    session.gena.unsubscribe();
    for t in [&session.transport, &session.topology].into_iter().flatten() {
        t.unsubscribe();
    }
}

pub fn stop_session(session: &RendererSession) {
    unsubscribe_all(session);
    if session.member.load(Ordering::Acquire) { return; }
    if let Err(e) = upnp::stop(&session.renderer.av_transport_control_url) {
        debug!("UPnP Stop on {} failed: {}", session.renderer.friendly_name, e);
    }
}

// -----------------------------------------------------------------------------
// IP / bind helpers (moved from main.rs to keep main.rs lean)
// -----------------------------------------------------------------------------

/// How a speaker is reached, where `--player` cares: a Sonos is listed
/// twice, as UPnP and as AirPlay, and its UPnP entry is the one to take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayerKind {
    Upnp,
    AirPlay,
    Other,
}

/// A listed speaker as `--player` sees it.
#[derive(Clone, Debug)]
pub(crate) struct PlayerCandidate {
    pub id: String,
    /// As the list shows it (a speaker added by address carries its port).
    pub address: String,
    /// The names the list shows for it, and a Sonos speaker's room.
    pub names: Vec<String>,
    /// The other rooms of the Sonos group it plays to.
    pub group_rooms: Vec<String>,
    /// The device's own description name (a UPnP friendlyName with its
    /// model), where the list shows another.
    pub device_name: Option<String>,
    pub kind: PlayerKind,
    /// Added by address: it needs no search to be found.
    pub manual: bool,
    pub hidden: bool,
    /// The settings record it being used before: the last speaker, its own
    /// settings, a pairing or password, or added by address.
    pub used_before: bool,
}

/// How `--player`'s text matched the speaker taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerMatchKind {
    Address,
    FullName,
    PartOfName,
    /// A room inside a Sonos group.
    GroupRoom,
    /// Part of the device's own description name.
    DeviceName,
}

impl PlayerMatchKind {
    pub fn describe(self) -> &'static str {
        match self {
            PlayerMatchKind::Address => "its address",
            PlayerMatchKind::FullName => "its full name",
            PlayerMatchKind::PartOfName => "part of its name",
            PlayerMatchKind::GroupRoom => "a room in its Sonos group",
            PlayerMatchKind::DeviceName => "part of its device name",
        }
    }
}

/// The speaker `--player` takes, how it matched, and how many others
/// matched the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerMatch {
    pub id: String,
    pub how: PlayerMatchKind,
    pub also_fitted: usize,
}

impl PlayerMatch {
    /// The log line that says which speaker (`name`) `query` took, when
    /// that wasn't plain: a partial match, or one of several. So a wrong
    /// pick can be understood from the log.
    pub fn explain(&self, query: &str, name: &str) -> Option<String> {
        let plain = matches!(self.how, PlayerMatchKind::Address | PlayerMatchKind::FullName);
        if plain && self.also_fitted == 0 {
            return None;
        }
        Some(format!(
            "--player {:?}: taking {:?}, matched by {}; {} other speaker(s) matched the same way",
            query,
            name,
            self.how.describe(),
            self.also_fitted
        ))
    }
}

/// The address in `text` (an IP, with or without a port or brackets), if
/// it is one.
fn parse_address(text: &str) -> Option<(IpAddr, Option<u16>)> {
    if let Ok(sa) = text.parse::<SocketAddr>() {
        return Some((sa.ip(), Some(sa.port())));
    }
    text.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().ok().map(|ip| (ip, None))
}

/// Which listed speaker (`rows`, in list order) `query` names. An address
/// (with or without a port) matches addresses only. Otherwise the first
/// step with any match decides: the full name (any letter case,
/// surrounding spaces ignored); else part of a name, among the speakers
/// shown (a part is a search, and a search finds only what the list shows;
/// hidden ones are reached by full name or address); else part of a room
/// inside a Sonos group; else part of the device's own description name,
/// both also among those shown. Among several matches: shown before
/// hidden, a speaker's UPnP entry before its AirPlay one, then ones used
/// before, then list order. Nothing is refused for being ambiguous.
pub(crate) fn rank_player_match(query: &str, rows: &[PlayerCandidate]) -> Option<PlayerMatch> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let lower = q.to_lowercase();
    let contains = |names: &[String]| names.iter().any(|n| n.to_lowercase().contains(&lower));
    let steps: Vec<(PlayerMatchKind, Box<dyn Fn(&PlayerCandidate) -> bool + '_>)> = match parse_address(q) {
        Some((ip, port)) => vec![(
            PlayerMatchKind::Address,
            Box::new(move |c: &PlayerCandidate| match parse_address(&c.address) {
                Some((at, at_port)) => at == ip && (port.is_none() || at_port.is_none() || port == at_port),
                // A speaker added by a host name: its listed text.
                None => c.address == q || c.address.strip_prefix(q).is_some_and(|rest| rest.starts_with(':')),
            }),
        )],
        None => vec![
            (
                PlayerMatchKind::FullName,
                Box::new(|c: &PlayerCandidate| c.names.iter().any(|n| n.trim().to_lowercase() == lower)),
            ),
            (PlayerMatchKind::PartOfName, Box::new(|c: &PlayerCandidate| !c.hidden && contains(&c.names))),
            (PlayerMatchKind::GroupRoom, Box::new(|c: &PlayerCandidate| !c.hidden && contains(&c.group_rooms))),
            (
                PlayerMatchKind::DeviceName,
                Box::new(|c: &PlayerCandidate| !c.hidden && c.device_name.iter().any(|n| n.to_lowercase().contains(&lower))),
            ),
        ],
    };
    steps.iter().find_map(|(how, fits)| {
        let found: Vec<(usize, &PlayerCandidate)> = rows.iter().enumerate().filter(|(_, c)| fits(c)).collect();
        let upnp_at: Vec<IpAddr> = found
            .iter()
            .filter(|(_, c)| c.kind == PlayerKind::Upnp)
            .filter_map(|(_, c)| parse_address(&c.address).map(|(ip, _)| ip))
            .collect();
        // An AirPlay entry whose speaker also has a UPnP entry among these.
        let twin = |c: &PlayerCandidate| {
            c.kind == PlayerKind::AirPlay
                && parse_address(&c.address).is_some_and(|(ip, _)| upnp_at.contains(&ip))
        };
        let best = found
            .iter()
            .min_by_key(|(i, c)| (c.hidden, twin(c), !c.used_before, *i))?;
        Some(PlayerMatch { id: best.1.id.clone(), how: *how, also_fitted: found.len() - 1 })
    })
}

fn player_wait_ended(query: &str) -> String {
    format!("--player {query:?}: where the sound plays changed meanwhile; no longer waiting")
}

/// How long `--player` waits for discovery's first look before taking a
/// match from what is listed (as long as the start-up wait for the first
/// UPnP sweep was).
const PLAYER_FIRST_LOOK: Duration = Duration::from_secs(5);

/// The `--player` wait's decisions, apart from its thread and its clock.
pub(crate) struct WishSteps {
    started: Instant,
    /// The speaker tried during its current appearance in the list.
    pub tried: Option<String>,
}

impl WishSteps {
    pub fn new(started: Instant) -> Self {
        Self { started, tried: None }
    }

    /// The speaker to connect to now, given the listed `rows`; `searched`:
    /// the first UPnP sweep has been published (or there is no UPnP
    /// discovery); `busy`: a connect is under way. Nothing is chosen from
    /// discovery's results before its first look is done: a Sonos's AirPlay
    /// entry, or a near match, usually answers before the UPnP entry of the
    /// speaker meant. A speaker added by address needs no search.
    pub fn next(
        &mut self,
        now: Instant,
        query: &str,
        rows: &[PlayerCandidate],
        searched: bool,
        busy: bool,
    ) -> Option<PlayerMatch> {
        let looked = searched || now >= self.started + PLAYER_FIRST_LOOK;
        let found = if looked {
            rank_player_match(query, rows)
        } else {
            let manual: Vec<PlayerCandidate> = rows.iter().filter(|c| c.manual).cloned().collect();
            rank_player_match(query, &manual)
        };
        match found {
            None => {
                if looked {
                    self.tried = None;
                }
                None
            }
            Some(m) if busy || self.tried.as_deref() == Some(m.id.as_str()) => None,
            Some(m) => {
                self.tried = Some(m.id.clone());
                Some(m)
            }
        }
    }
}

/// Where a `--player` wait stands, for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerWish {
    /// Looking for a speaker `query` names.
    Looking { query: String },
    /// Found `speaker` and connecting to it failed, for `reason` (as the
    /// connect told it, if it did); it is tried again when it comes back
    /// to the list. `needs_person`: it can't work without someone at the
    /// speaker (PIN pairing), and the reason says what to do.
    Failed { query: String, speaker: String, reason: Option<String>, needs_person: bool },
}

impl PlayerWish {
    fn failed(query: &str, speaker: String, reason: Option<String>) -> Self {
        let needs_person = reason.as_deref().is_some_and(needs_the_person);
        PlayerWish::Failed { query: query.to_string(), speaker, reason, needs_person }
    }
}

/// Whether a connect's failure is one only the person can get past: the
/// speaker wants PIN pairing, which a connect nobody clicked can't start
/// (see [`pin_pairing_message`]); trying again would only fail again.
pub(crate) fn needs_the_person(reason: &str) -> bool {
    reason.contains("click it in the speaker list") || reason.ends_with(" — follow the prompt.")
}

/// How often the window tries a failed settings save again.
pub const SETTINGS_RETRY: Duration = Duration::from_secs(5);

/// The words a failed background connect's fault begins with.
const CONNECT_FAILED_PREFIX: &str = "Couldn't connect to speaker: ";

/// The address that names this PC to other devices, the first of: the one
/// given with `--advertise-ip`; a specific `--bind` address (the server
/// answers there only); the address of the adapter chosen for discovery;
/// the one Windows uses toward the speaker being played on; the default
/// route's; any local IPv4; else loopback, while the PC has no network
/// (a link then still opens on this PC). Each lookup runs only if the ones
/// before it found nothing.
pub fn this_pc_address_from(
    explicit: Option<IpAddr>,
    bind: IpAddr,
    adapter: Option<Ipv4Addr>,
    toward_speaker: impl FnOnce() -> Option<IpAddr>,
    default_route: impl FnOnce() -> Option<IpAddr>,
    any_local: impl FnOnce() -> Option<Ipv4Addr>,
) -> IpAddr {
    explicit
        .or_else(|| (!bind.is_unspecified()).then_some(bind))
        .or_else(|| adapter.map(IpAddr::V4))
        .or_else(toward_speaker)
        .or_else(default_route)
        .or_else(|| any_local().map(IpAddr::V4))
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// This PC's address on its default route right now, if it has one.
pub fn default_route_ip() -> Option<IpAddr> {
    route_source_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
}

/// The first usable IPv4 address on any adapter (loopback and link-local
/// left out), if there is one.
pub fn first_local_ipv4() -> Option<Ipv4Addr> {
    crate::ssdp::local_ipv4_interfaces().first().copied()
}

/// The source address the OS routing table picks for packets to `peer`
/// (a connected UDP socket sends nothing). None if there is no route or
/// the answer is unusable.
pub fn route_source_ip(peer: IpAddr) -> Option<IpAddr> {
    use std::net::UdpSocket;
    let any: SocketAddr = if peer.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = UdpSocket::bind(any).ok()?;
    s.connect((peer, 9)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// The stream server's base URL (a stream profile's path goes after it)
/// and the `/gena` callback URL, on `ip`.
fn local_urls(ip: IpAddr, port: u16) -> (String, String) {
    let host = match ip {
        IpAddr::V6(v6) => format!("[{}]", v6),
        IpAddr::V4(v4) => v4.to_string(),
    };
    (
        format!("http://{}:{}", host, port),
        format!("http://{}:{}/gena", host, port),
    )
}

/// The one interface SSDP should search from, if the user pinned one
/// (`--advertise-ip`, or `--bind` to a specific address). None = search
/// from every interface.
pub fn pick_ssdp_iface(advertise_ip: Option<IpAddr>, bind: &str) -> Option<std::net::Ipv4Addr> {
    if let Some(IpAddr::V4(v4)) = advertise_ip {
        return Some(v4);
    }
    if let Ok(IpAddr::V4(v4)) = bind.parse::<IpAddr>() {
        if !v4.is_unspecified() {
            return Some(v4);
        }
    }
    None
}

#[allow(dead_code)]
const _: u32 = DEFAULT_QUIESCENT_AFTER_PACKETS;

/// The boot clock also spans app restarts on Windows.
#[cfg(windows)]
fn uptime_secs() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() / 1000 }
}

#[cfg(not(windows))]
fn uptime_secs() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
}

/// Seconds since the Unix epoch, saturating to 0 if the system clock is
/// before 1970 (which would only happen on a badly misconfigured box).
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn the_line_about_a_newer_version_hides_for_a_week_and_for_that_version() {
        let app = App::for_tests();
        app.user_config.lock().unwrap().update_latest_tag = Some("v2.2.0".into());
        app.snooze_update_banner("2.1.0");
        let mut uc = app.user_config.lock().unwrap();
        let tag = uc.update_banner_hidden_tag.as_deref().unwrap();
        assert!(update_check::same_version(tag, "V2.1.0"));
        assert!(!update_check::same_version(tag, "2.2.0"));
        let week = 7 * 86400;
        let wait = crate::user_config::ReminderWait { seconds: week, uptime: 40 };
        assert_eq!(wait.remaining(1000 + week, 100, 40 + week), 0);
        assert_eq!(wait.remaining(1000 + week, 2000, 45), week - 1000);
        assert_eq!(wait.remaining(1000 + week, 100, 10), 0);
        uc.update_banner_hidden_until = Some(1000 + week);
        uc.update_banner_wait = Some(wait);
        assert!(!App::update_line_hidden(&mut uc, "2.2.0", 1000, 40));
        assert!(App::update_line_hidden(&mut uc, "V2.1.0", 1000 + week - 30, 41));
        // Restart with the shorter wait, then correct the wall clock backwards.
        let persisted: UserConfig = serde_json::from_slice(&serde_json::to_vec(&*uc).unwrap()).unwrap();
        let mut saved = UserConfig::in_memory();
        saved.update_banner_hidden_until = persisted.update_banner_hidden_until;
        saved.update_banner_hidden_tag = persisted.update_banner_hidden_tag;
        saved.update_banner_wait = persisted.update_banner_wait;
        assert!(App::update_line_hidden(&mut saved, "2.1.0", 500, 50));
        assert!(!App::update_line_hidden(&mut saved, "2.1.0", 500, 71));
        assert!(!App::update_line_hidden(&mut saved, "2.1.0", 1, 1));
        saved.update_banner_hidden_until = Some(1000 + week);
        saved.update_banner_hidden_tag = None;
        assert!(!App::update_line_hidden(&mut saved, "2.2.0", 1000, 50));
    }

    #[test]
    fn the_donation_line_waits_two_weeks_from_the_first_play_on_a_speaker() {
        let app = App::for_tests();
        {
            let mut uc = app.user_config.lock().unwrap();
            assert!(App::start_donation_wait(&mut uc, now_unix()));
            let until = uc.donation_prompt_hidden_until.unwrap();
            assert!(until.abs_diff(now_unix() + 14 * 24 * 60 * 60) < 60);
            // Only the first time: a later play doesn't move it.
            assert!(!App::start_donation_wait(&mut uc, now_unix()));
            uc.last_speaker_id = Some("uuid:RINCON_TEST".into());
        }
        assert!(!app.should_show_donation_prompt());
        app.user_config.lock().unwrap().donation_prompt_hidden_until = Some(now_unix() - 1);
        assert!(app.should_show_donation_prompt());
        app.dismiss_donation_prompt();
        assert!(!app.should_show_donation_prompt());
        for days in [14, 30, 365] {
            let length = days * 86400;
            let mut wait = Some(crate::user_config::ReminderWait { seconds: length, uptime: 200 });
            let mut until = 1000 + length;
            assert!(crate::user_config::ReminderWait::advance(&mut wait, &mut until, 500, 201, length));
            let mut reloaded = serde_json::from_str(&serde_json::to_string(&wait).unwrap()).unwrap();
            assert!(!crate::user_config::ReminderWait::advance(&mut reloaded, &mut until, 500 + length - 2, 200 + length - 1, length));
            assert!(crate::user_config::ReminderWait::advance(&mut reloaded, &mut until, 500 + length - 1, 200 + length, length));
            assert_eq!(until, 0);
        }
    }

    #[test]
    fn finishing_pairing_without_a_waiting_request_respects_later_picks() {
        use crate::model::{Command, SpeakerId, Surface};
        let app = App::for_tests();
        let (sent, commands) = crossbeam_channel::unbounded();
        app.set_command_sink(Box::new(move |from, cmd| {
            sent.send((from, cmd)).unwrap();
            crate::model::command::ticket().1
        }));
        let picks_seen = app.user_pick_count();
        app.play_after_pairing(KITCHEN, picks_seen);
        assert_eq!(commands.try_recv().unwrap(), (Surface::Panel, Command::PlayAfterPairing {
            speaker: SpeakerId::new(KITCHEN), picks_seen,
        }));
        app.note_user_pick();
        app.play_after_pairing(KITCHEN, picks_seen);
        assert!(commands.is_empty());
        assert!(!app.is_speaker_bound());
    }

    #[test]
    fn the_api_switches_back_to_this_pc_and_says_why_when_it_cant() {
        use crate::model::{command::{ticket, Effect, Outcome, Refusal}, phone::THIS_PC_ID, Command, Place, Surface};
        let app = App::for_tests();
        let (sent, commands) = crossbeam_channel::unbounded();
        let refuse = Arc::new(AtomicBool::new(false));
        let refusing = refuse.clone();
        app.set_command_sink(Box::new(move |from, cmd| {
            sent.send((from, cmd)).unwrap();
            let (reply, ticket) = ticket();
            let snapshot = Arc::new(crate::model::view::view(crate::model::samples::named("kitchen-playing"), None, false, 1));
            let result = if refusing.load(Ordering::SeqCst) { Err(Refusal::NoDelayHere) } else { Ok(Effect::Done) };
            reply.send(Outcome { result, snapshot });
            ticket
        }));
        assert_eq!(app.select_speaker_from_remote(THIS_PC_ID), Ok(()));
        assert_eq!(commands.try_recv().unwrap(), (Surface::Api, Command::Switch { place: Place::ThisPc, way: None }));
        assert_eq!(app.select_speaker_from_remote("pc-output:Headphones"), Ok(()));
        assert_eq!(commands.try_recv().unwrap(), (Surface::Api, Command::SwitchOutput(crate::model::PcOutputId::new("Headphones"))));
        refuse.store(true, Ordering::SeqCst);
        let refused = app.select_speaker_from_remote(THIS_PC_ID).unwrap_err();
        assert!(refused.contains("no speaker delay to change"), "{refused}");
        assert_eq!(place_of(THIS_PC_ID), Place::ThisPc);
        // The API tells the app's refusal from a switch that couldn't be
        // asked for: an app with no engine to ask.
        assert!(matches!(app.switch_from_remote(THIS_PC_ID), Err(crate::http_server::Declined::Refused(_))));
        let not_running = App::for_tests().switch_from_remote(THIS_PC_ID);
        assert!(matches!(not_running, Err(crate::http_server::Declined::Failed(_))), "{not_running:?}");
    }

    #[test]
    fn an_airplay_chime_retries_after_pairing_in_the_window() {
        for (window, close) in [(false, false), (true, true), (true, false)] {
            let mut attempts = 0;
            let mut prompted = false;
            let result = chime_airplay(window, || {
                attempts += 1;
                if attempts == 1 {
                    Err(SelectFailure::NeedsPin { id: "ap".into(), name: "Office".into(), reason: PinReason::Required, details: String::new() })
                } else { Ok(()) }
            }, |id, name| {
                assert_eq!((id.as_str(), name.as_str()), ("ap", "Office"));
                prompted = true;
                if close { Err(CODE_WINDOW_CLOSED.into()) } else { Ok(()) }
            });
            assert_eq!(prompted, window);
            assert_eq!(attempts, if window && !close { 2 } else { 1 });
            assert_eq!(result, if !window { Err("Office needs its code".into()) } else if close { Err(CODE_WINDOW_CLOSED.into()) } else { Ok(()) });
        }
    }

    #[test]
    fn a_tray_or_panel_pick_can_open_and_leave_while_the_tv_shows_a_code() {
        use crate::airplay::{discovery::AIRPLAY_SERVICE, fake_raop::{Answer, FakeRaop, Reply}};
        use crate::model::{command::Open, Command, Place, Port, SpeakerId, Surface};
        use crate::settings::{port::CodeStage, real::AppSettings, Act, SettingsPort};

        for from in [Surface::Tray, Surface::Panel] {
            let receiver = FakeRaop::start(|_| Answer::Reply(Reply::ok()));
            let lan = crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
            let (app, discovery) = airplay_test_app_with(Arc::new(AirPlayDiscoveryState::with_lan(lan.with_fakes_on_loopback())));
            let txt = &[("deviceid", "B8:E9:37:35:AC:11"), ("model", "AppleTV6,2"), ("features", "0x445F8A00,0x1C340")][..];
            discovery.ingest_for_tests(AIRPLAY_SERVICE, &mdns_sd::ServiceInfo::new(
                AIRPLAY_SERVICE, "TV", "tv.local.", "127.0.0.1", receiver.port(), txt).unwrap());
            // A pairing that needs replacing goes through the same PIN ceremony as
            // a first pairing. The scripted receiver answers /pair-pin-start.
            let mut old = some_pairing("tv");
            old.controller_seed_hex = "invalid".into();
            app.user_config.lock().unwrap().airplay_pairings.insert(KITCHEN.into(), old);
            let engine = crate::engine::Engine::start(app.clone(), crate::platform::fake::FakePlatform::new().platform()).unwrap();
            let port = AppSettings::new(app.clone());
            let (opened, pages) = crossbeam_channel::unbounded();
            engine.on_open(Box::new(move |page| { opened.send(page).unwrap(); }));
            for leave in [Command::CancelSwitch, Command::StayOnThisPc, Command::Quit] {
                engine.send(from, Command::Switch { place: Place::Speaker(SpeakerId::new(KITCHEN)), way: None });
                assert!(eventually(|| app.pairing_code_ask().is_some_and(|ask| ask.stage == CodeStage::Showing)),
                    "{from:?} did not show the TV's code: {:?}", engine.snapshot().scene.situation.pick_failed);
                assert!(receiver.requests().iter().any(|q| q.uri == "/pair-pin-start"));
                engine.send(from, Command::Open(Open::Panel));
                assert_eq!(pages.recv_timeout(Duration::from_secs(1)), Ok(Open::Panel));
                if leave == Command::CancelSwitch {
                    port.act(Act::CancelPairing(KITCHEN.into()));
                } else {
                    engine.send(from, leave).wait(Duration::from_secs(1)).unwrap().result.unwrap();
                }
                assert!(eventually(|| engine.snapshot().scene.situation.picking.is_none() && app.pairing_code_ask().is_none()));
                assert!(!app.is_speaker_bound());
            }
        }
    }

    #[test]
    fn asking_after_a_code_expires_shows_another_code_for_the_same_request() {
        use crate::airplay::discovery::AIRPLAY_SERVICE;
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        use crate::settings::{Act, SettingsPort, port::{CodeStage, Wanted}, real::AppSettings};
        let failed_show = AtomicBool::new(true);
        let receiver = FakeRaop::start(move |req| {
            if req.uri == "/pair-pin-start" && failed_show.swap(false, Ordering::SeqCst) {
                Answer::Reply(Reply::status(503, "Unavailable"))
            } else { Answer::Reply(Reply::ok()) }
        });
        let lan = crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
        let (app, discovery) = airplay_test_app_with(Arc::new(AirPlayDiscoveryState::with_lan(lan.with_fakes_on_loopback())));
        let txt = &[("deviceid", "B8:E9:37:35:AC:11"), ("features", "0x445F8A00,0x1C340")][..];
        discovery.ingest_for_tests(AIRPLAY_SERVICE, &mdns_sd::ServiceInfo::new(
            AIRPLAY_SERVICE, "Kitchen", "k.local.", "127.0.0.1", receiver.port(), txt).unwrap());
        let port = AppSettings::new(app.clone());
        let at = |stage| matches!(port.wanted_dialog(), Some(Wanted::PairingCode(a)) if a.stage == stage);
        let (sent, commands) = crossbeam_channel::unbounded();
        app.set_command_sink(Box::new(move |_, cmd| {
            sent.send(cmd).unwrap();
            crate::model::command::ticket().1
        }));
        let (paired, request) = std::sync::mpsc::channel();
        let job = Arc::new(crate::engine::cancel::Binding::new(crate::model::SpeakerId::new(KITCHEN), Some(40), app.user_pick_count(), || {}));
        let scope = job.enter();
        app.begin_pin_pairing(KITCHEN.into(), "Kitchen".into(), Some(paired));
        drop(scope);
        assert!(eventually(|| at(CodeStage::NoAnswer)));
        // A second click while the TV is asked again changes nothing.
        port.act(Act::NewCode(KITCHEN.into()));
        port.act(Act::NewCode(KITCHEN.into()));
        assert_eq!(app.current_error(), None);
        assert!(eventually(|| at(CodeStage::Showing)));
        {
            let mut slot = app.pin_ceremony.lock().unwrap();
            let PinStage::AwaitingPin { expires, .. } = &mut slot.as_mut().unwrap().stage else { panic!("expected the code") };
            *expires = Instant::now();
        }
        assert!(at(CodeStage::TimedOut));
        port.act(Act::NewCode(KITCHEN.into()));
        assert!(eventually(|| at(CodeStage::Showing)));
        // A slow test machine can take the second click as a third ask.
        assert!(receiver.requests().iter().filter(|r| r.uri == "/pair-pin-start").count() >= 3);
        assert!(matches!(request.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
        port.act(Act::CancelPairing(KITCHEN.into()));
        assert!(eventually(|| app.pin_pairing_device().is_none()));
        port.act(Act::NewCode(KITCHEN.into()));
        assert_eq!(app.current_error().as_deref(), Some("That pairing had already ended. Pick the speaker again to pair it."));
        assert!(commands.is_empty());
    }

    #[test]
    fn picking_another_tv_ends_the_old_ceremony_and_shows_the_new_code() {
        use crate::airplay::discovery::AIRPLAY_SERVICE;
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        let (showing, asked) = crossbeam_channel::bounded(1);
        let (finish, resume) = crossbeam_channel::bounded(1);
        let kitchen = FakeRaop::start(move |req| {
            if req.uri == "/pair-pin-start" {
                showing.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Answer::Reply(Reply::ok())
        });
        let den_tv = FakeRaop::start(|_| Answer::Reply(Reply::ok()));
        let lan = crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
        let (app, discovery) = airplay_test_app_with(Arc::new(AirPlayDiscoveryState::with_lan(lan.with_fakes_on_loopback())));
        for (name, device, tv) in [("Kitchen", "B8:E9:37:35:AC:11", &kitchen), ("Den", "B8:E9:37:35:AC:12", &den_tv)] {
            let txt = &[("deviceid", device), ("features", "0x445F8A00,0x1C340")][..];
            discovery.ingest_for_tests(AIRPLAY_SERVICE, &mdns_sd::ServiceInfo::new(
                AIRPLAY_SERVICE, name, &format!("{name}.local."), "127.0.0.1", tv.port(), txt).unwrap());
        }
        let (paired, old_ended) = std::sync::mpsc::channel();
        app.begin_pin_pairing(KITCHEN.into(), "Kitchen".into(), Some(paired));
        asked.recv_timeout(Duration::from_secs(5)).unwrap();
        let old = app.pin_ceremony.lock().unwrap().as_ref().unwrap().cancelled.clone();
        let den = "airplay:B8E93735AC12";
        app.begin_pin_pairing(den.into(), "Den".into(), None);
        assert!(old.load(Ordering::Acquire));
        assert!(eventually(|| app.pending_pin_pairing().is_some_and(|(id, _)| id == den)));
        finish.send(()).unwrap();
        assert_eq!(old_ended.recv_timeout(Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        // The first TV finally answered. The second TV still owns the prompt and its answers.
        assert!(app.ask_for_new_code(den));
        assert!(eventually(|| den_tv.requests().iter().filter(|q| q.uri == "/pair-pin-start").count() == 2));
        assert!(eventually(|| app.pending_pin_pairing().is_some_and(|(id, _)| id == den)));
        app.submit_pin(den, None);
        assert!(eventually(|| app.pin_pairing_device().is_none()));
    }

    #[test]
    fn a_dialog_for_another_tv_cannot_answer_the_waiting_ceremony() {
        use crate::settings::{Act, SettingsPort, real::AppSettings};
        let app = test_app();
        let (answers, rx) = crossbeam_channel::bounded(1);
        *app.pin_ceremony.lock().unwrap() = Some(PinCeremonyState {
            job: None,
            id: "kitchen".into(), name: "Kitchen".into(), code_try: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            stage: PinStage::AwaitingPin { answers, expires: Instant::now() + Duration::from_secs(90) },
        });
        let port = AppSettings::new(app.clone());
        for act in [Act::NewCode("den".into()), Act::SubmitCode { id: "den".into(), code: "1234".into() }] {
            port.act(act);
            assert_eq!(app.current_error().as_deref(), Some("That pairing had already ended. Pick the speaker again to pair it."));
            app.dismiss_error();
        }
        port.act(Act::CancelPairing("den".into()));
        assert!(app.pairing_code_ask().is_some_and(|a| a.id == "kitchen"));
        assert!(rx.try_recv().is_err());
        port.act(Act::SubmitCode { id: "kitchen".into(), code: "5678".into() });
        assert!(matches!(rx.try_recv(), Ok(PinAnswer::Code(code)) if code == "5678"));
    }

    #[test]
    fn the_chime_keeps_its_position_while_the_session_lock_is_held() {
        let app = test_app();
        bind(&app, upnp_session(""));
        app.play_test_sound();
        let session = app.session.lock().unwrap();
        let mut samples = [0; 128];
        app.mix_test_sound(&mut samples, 2);
        assert_eq!(samples, [0; 128]);
        assert_eq!(*app.test_sound.lock().unwrap(), Some((app.session_number(), 0)));
        drop(session);
        app.mix_test_sound(&mut samples, 2);
        assert!(samples.iter().any(|s| *s != 0));
    }

    #[test]
    fn delay_check_replaces_pc_audio_at_the_hub_until_the_page_closes() {
        use crate::model::situation::WayChoice;
        let app = test_app();
        bind(&app, upnp_session(""));
        let run = app.start_delay_check(app.session_number(), WayChoice::Native, 200).unwrap();
        let receiver = app.hub.subscribe();
        let audio = app.clone();
        let worker = std::thread::spawn(move || {
            let source = || -> anyhow::Result<Box<dyn crate::audio_source::AudioSource>> {
                Ok(Box::new(crate::sine_source::SineSource::new()))
            };
            crate::audio_loop::run(audio, source().unwrap(), Box::new(source)).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(6);
        let peak = || {
            let frame = receiver.recv_deadline(deadline).unwrap();
            frame.0.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs()).max().unwrap()
        };
        // A full-level tick after quiet. The 440 Hz test source peaks at 8191.
        loop {
            let n = peak();
            if n == 10000 { break; }
            assert!(n <= 4, "captured sound in the quiet lead-in: {n}");
        }
        drop(run);
        while peak() <= 4 {}
        assert!((8100..=8192).contains(&peak()), "the speaker gets the source again");
        app.request_shutdown();
        worker.join().unwrap();
    }

    #[test]
    fn the_problem_report_recognizes_the_current_speakers_completed_delay_check() {
        use crate::{airplay::record::Heard, model::situation::WayChoice};
        let app = test_app();
        bind(&app, upnp_session(""));
        let mut check = app.start_delay_check(app.session_number(), WayChoice::Native, 200).unwrap();
        check.set_delay(260, Instant::now());
        assert!(app.finish_delay_check(&check, Heard::Plays));
        assert_eq!(app.checked_delay_ms(&app.delay_status().unwrap(), WayChoice::Native, true), Some(260));
        let report = app.diagnostics_report(true, true);
        assert!(!report.contains("End-to-end latency: not measured"),
            "report says End-to-end latency: not measured after Kitchen's 260 ms check");
    }

    /// The report's delay field is the delay check kept for the speaker that
    /// plays and its way of playing: nothing else fills it.
    #[test]
    fn the_reports_delay_field_holds_the_check_kept_for_the_speaker_and_way_that_play() {
        use crate::{airplay::record::Heard, model::situation::WayChoice};
        let app = test_app();
        bind(&app, upnp_session(""));
        let field = |app: &App| app.diagnostics_report(true, true).lines()
            .find_map(|line| line.strip_prefix("End-to-end latency: ").map(str::to_owned));
        assert_eq!(field(&app).as_deref(), Some("not measured"), "before any check");
        let mut check = app.start_delay_check(app.session_number(), WayChoice::Native, 200).unwrap();
        check.set_delay(260, Instant::now());
        assert!(app.finish_delay_check(&check, Heard::Plays));
        assert_eq!(field(&app).as_deref(), Some("260 ms (delay check)"), "the check just made");
        assert_eq!(app.diagnostics_snapshot().checked_delay_ms, Some(260));
        // The same check kept under another way of playing is not this way's.
        let id = app.delay_status().unwrap().id;
        {
            let mut cfg = app.user_config.lock().unwrap();
            let kept = &mut cfg.speaker_settings.get_mut(&id).unwrap().checked_delay;
            let check = kept.remove(&WayChoice::Native).unwrap();
            kept.insert(WayChoice::AirPlaySteady, check);
        }
        assert_eq!(field(&app).as_deref(), Some("not measured"), "a check of another way of playing");
    }

    #[test]
    fn delay_check_belongs_to_one_live_connection_and_adjustment() {
        use crate::model::situation::WayChoice;
        let app = test_app();
        bind(&app, upnp_session(""));
        let begin = || app.start_delay_check(app.session_number(), WayChoice::Native, 200).unwrap();
        let next_packet = || {
            let mut pc = [1000; 4];
            let replaced = app.replace_with_ticks(&mut pc, Instant::now()).is_some();
            assert_eq!(pc, if replaced { [0; 4] } else { [1000; 4] });
            replaced
        };
        let closed = begin();
        assert!(next_packet());
        drop(closed);
        assert!(!next_packet());

        let mut expired = begin();
        // Date the last change three minutes ago, without waiting in the test.
        expired.set_delay(210, Instant::now() - crate::delay::check::IDLE_LIMIT);
        assert!(!next_packet());
        assert!(!app.finish_delay_check(&expired, crate::airplay::record::Heard::Plays));

        let stale = begin();
        bind(&app, upnp_session(""));
        assert!(!next_packet());
        let silent = begin();
        assert!(app.finish_delay_check(&silent, crate::airplay::record::Heard::Silent));
        assert!(!next_packet());
        assert!(app.speaker_settings(&silent.id).checked_delay.is_empty());
        let mut current = begin();
        current.set_delay(260, Instant::now());
        assert!(!app.finish_delay_check(&stale, crate::airplay::record::Heard::Plays));
        assert!(next_packet());
        assert!(app.finish_delay_check(&current, crate::airplay::record::Heard::Plays));
        assert!(!next_packet());
        let saved = app.speaker_settings(&current.id).checked_delay;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[&WayChoice::Native].ms, 260);
        assert_eq!(saved[&WayChoice::Native].setting, current.setting);

        assert_eq!(app.checked_delay_ms(&app.delay_status().unwrap(), WayChoice::Native, true), Some(260));
        assert!(app.start_delay_check(app.session_number(), WayChoice::AirPlayShort, 300).is_none());
        let changed = begin();
        app.change_delay(Some(&current.id), crate::delay::Request::Add(25)).unwrap();
        assert!(!app.finish_delay_check(&changed, crate::airplay::record::Heard::Plays));
        assert_eq!(app.speaker_settings(&current.id).checked_delay, saved);
        assert_eq!(app.checked_delay_ms(&app.delay_status().unwrap(), WayChoice::Native, true), Some(285));
        let mut other = upnp_session("");
        if let ActiveSession::Upnp(s) = &mut other { s.profile = StreamProfile::L16; }
        bind(&app, other);
        assert_eq!(app.checked_delay_ms(&app.delay_status().unwrap(), WayChoice::Native, true), None);
    }

    #[test]
    fn the_shared_chime_stops_when_its_session_is_replaced_or_released() {
        for replace in [false, true] {
            let app = test_app();
            bind(&app, upnp_session(""));
            app.play_test_sound();
            let mut samples = [0; 128];
            app.mix_test_sound(&mut samples, 2);
            assert!(samples.iter().any(|s| *s != 0));
            if replace {
                bind(&app, upnp_session(""));
            } else {
                app.session.lock().unwrap().take();
            }
            samples.fill(10);
            app.mix_test_sound(&mut samples, 2);
            assert_eq!(samples, [10; 128]);
            assert!(!app.test_sound_playing());
        }
    }

    #[test]
    fn local_urls_bracket_ipv6_hosts() {
        let (s, c) = local_urls("192.168.2.100".parse().unwrap(), 8080);
        assert_eq!(s, "http://192.168.2.100:8080");
        assert_eq!(c, "http://192.168.2.100:8080/gena");
        let (s, _) = local_urls("fe80::1".parse().unwrap(), 8080);
        assert_eq!(format!("{s}{}", StreamProfile::Legacy.path()), "http://[fe80::1]:8080/stream.raw");
    }

    #[test]
    fn route_source_ip_uses_the_route_to_the_peer() {
        assert_eq!(route_source_ip("127.0.0.1".parse().unwrap()), Some("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn ssdp_searches_every_interface_unless_pinned() {
        assert_eq!(pick_ssdp_iface(None, "0.0.0.0"), None);
        assert_eq!(pick_ssdp_iface(Some(ip("192.168.2.100")), "0.0.0.0"), Some("192.168.2.100".parse().unwrap()));
        assert_eq!(pick_ssdp_iface(None, "10.0.0.5"), Some("10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn a_default_problem_report_omits_the_pcs_adapter_name_and_address() {
        use crate::settings::{real::AppSettings, SettingsPort};
        let app = App::with_settings(App::test_config(), UserConfig::in_memory(), Some(DiscoveryState::new()), None);
        *app.discovery_scope.lock().unwrap() = Resolved::Active {
            name: "Office Ethernet".into(), ip: Ipv4Addr::new(192, 0, 2, 42),
        };
        let report = AppSettings::new(app).report(Default::default());
        assert!(!report.contains("Office Ethernet") && !report.contains("192.0.2.42"),
            "the default report contains the PC's discovery adapter");
    }

    #[test]
    fn a_different_network_on_the_same_address_starts_one_new_search() {
        let config = AppConfig { ssdp_iface: Some(Ipv4Addr::LOCALHOST), ..App::test_config() };
        let app = App::with_settings(config, UserConfig::in_memory(), Some(DiscoveryState::new()), None);
        *app.adapters_cache.lock().unwrap() = discovery_net::list_adapters();
        app.discovery_network_changed();
        let requested = {
            let mut status = app.search_status.lock().unwrap();
            status.started -= Duration::from_secs(1);
            status.started
        };
        app.refresh_discovery_scope();
        let searching = app.search_status.lock().unwrap().started;
        assert!(searching > requested);
        app.refresh_discovery_scope();
        assert_eq!(app.search_status.lock().unwrap().started, searching);
    }

    /// [`App::for_tests`] with privacy mode on.
    fn test_app() -> Arc<App> {
        let app = App::for_tests();
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        app
    }

    /// Run only by [`test_app_never_reads_the_settings_file`], in a child
    /// process whose settings file turns reconnect-on-drop off.
    #[test]
    #[ignore = "run in a child process by test_app_never_reads_the_settings_file"]
    fn test_app_settings_probe() {
        assert!(test_app().user_config.lock().unwrap().auto_reconnect_on_drop, "test_app() used the settings file");
    }

    #[test]
    fn test_app_never_reads_the_settings_file() {
        // The settings folder comes from APPDATA, which a test can't change
        // for itself without racing every other test: run the probe in a
        // process of its own.
        let dir = std::env::temp_dir().join(format!("sts-test-app-settings-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("StreamToSpeaker")).unwrap();
        std::fs::write(
            dir.join("StreamToSpeaker").join("config.json"),
            r#"{"auto_reconnect_on_drop": false}"#,
        )
        .unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "app::tests::test_app_settings_probe", "--test-threads=1"])
            .env("APPDATA", &dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("1 passed"), "the probe didn't run, or failed:\n{text}");
        assert!(out.status.success(), "{text}");
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn windows_audio_starts_unknown_and_follows_the_packets() {
        let app = test_app();
        // The app starts out reading from Windows before anything came.
        assert_eq!(app.diagnostics_snapshot().windows_audio, WindowsAudio::NothingYet);
        app.note_source_packet(false);
        assert_eq!(app.windows_audio(), WindowsAudio::Silent);
        app.note_source_packet(true);
        assert_eq!(app.windows_audio(), WindowsAudio::Playing);
        // A silent packet right after sound is a pause, not silence yet.
        app.note_source_packet(false);
        assert_eq!(app.windows_audio(), WindowsAudio::Playing);
        app.stream_active.store(false, Ordering::Release);
        assert_eq!(app.windows_audio(), WindowsAudio::Stopped);
    }

    #[test]
    fn streaming_status_needs_packets_from_windows() {
        let app = test_app();
        // At launch the stream flag is set but nothing has come.
        assert!(app.stream_active.load(Ordering::Acquire));
        assert!(!app.receiving_windows_audio());
        // A silent stream still counts, as before.
        app.note_source_packet(false);
        assert!(app.receiving_windows_audio());
        app.note_source_packet(true);
        assert!(app.receiving_windows_audio());
        app.stream_active.store(false, Ordering::Release);
        assert!(!app.receiving_windows_audio());
    }

    /// What the fake UPnP speaker was asked to do.
    #[derive(Debug, PartialEq)]
    enum Soap {
        Volume(u32),
        Mute(bool),
    }

    /// A UPnP speaker on loopback that reports each SetVolume and SetMute
    /// and answers only when the test releases it, like a slow speaker.
    fn slow_soap_speaker() -> (
        String,
        crossbeam_channel::Receiver<Soap>,
        crossbeam_channel::Sender<()>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/RenderingControl/Control", listener.local_addr().unwrap());
        let (got_tx, got_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded::<()>();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !String::from_utf8_lossy(&req).contains("</s:Envelope>") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&req).into_owned();
                let field = |name: &str| {
                    req.split(&format!("<{}>", name))
                        .nth(1)
                        .and_then(|r| r.split('<').next())
                        .and_then(|v| v.parse::<u32>().ok())
                };
                let what = match (field("DesiredVolume"), field("DesiredMute")) {
                    (Some(level), _) => Soap::Volume(level),
                    (None, Some(m)) => Soap::Mute(m != 0),
                    (None, None) => return,
                };
                if got_tx.send(what).is_err() || release_rx.recv().is_err() {
                    return;
                }
                let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        (url, got_rx, release_tx)
    }

    /// Bind `session` the way selecting a speaker does.
    fn bind(app: &App, session: ActiveSession) {
        let listeners = app.push_listeners(&session);
        let mut guard = app.session.lock().unwrap();
        app.bind_session(&mut guard, session, listeners);
    }

    #[test]
    fn the_panel_does_not_report_playing_when_the_connected_speaker_is_not_fetching() {
        use crate::engine::{place::{io::{AppKey, Event, OutputRef}, sound::Level},
            place_driver::{PlaceDriver, PlaceInput}};
        use crate::model::{panel::panel, Command, Place, SpeakerId};
        use crate::settings::{port::{SettingsPort, Taking}, real::AppSettings};
        let session = upnp_session("");
        let speaker = SpeakerId::new(&session.stable_id());
        let found = DiscoveryState::new();
        if let ActiveSession::Upnp(room) = &session { found.replace(vec![room.renderer.clone()]); }
        let app = App::with_settings(App::test_config(), UserConfig::in_memory(), Some(found), None);
        bind(&app, session);
        let windows = crate::platform::fake::FakePlatform::new();
        let mut driver = PlaceDriver::new(app.clone(), windows.platform(), Default::default(), Instant::now());
        driver.connect_in_memory(Command::Switch { place: Place::Speaker(speaker), way: None });
        driver.input(PlaceInput::Event(Event::Sound(vec![Level {
            app: AppKey::new("Music"), output: OutputRef::Ours, peak: 0.5, system: false,
        }])));
        let after_play = |seconds| {
            let mut session = app.session.lock().unwrap();
            let Some(ActiveSession::Upnp(room)) = session.as_mut() else { unreachable!() };
            room.played_at = Instant::now() - Duration::from_secs(seconds);
        };
        assert_eq!(panel(&driver.scene()).place.state.text, "Playing");
        after_play(2);
        assert_eq!(panel(&driver.scene()).place.state.text, "Playing");
        after_play(5);
        let scene = driver.scene();
        let settings = AppSettings::new(app.clone());
        let check = settings.playback_check(&scene);
        assert!(matches!(check.taking, Some(Taking::NotAsking { .. })), "{check:?}");
        assert_ne!(panel(&scene).place.state.text, "Playing", "the connected speaker has no stream reader");
        let _other = app.hub.subscribe_from(IpAddr::from([192, 0, 2, 17]));
        let scene = driver.scene();
        assert!(matches!(settings.playback_check(&scene).taking, Some(Taking::OtherReader(_))));
        assert_ne!(panel(&scene).place.state.text, "Playing");
        // A fresh Play grants a new window to fetch, even on the same connection.
        after_play(0);
        assert_eq!(panel(&driver.scene()).place.state.text, "Playing");
        after_play(2);
        assert_eq!(panel(&driver.scene()).place.state.text, "Playing");
        let _renderer = app.hub.subscribe_from(app.current_renderer().unwrap().ip);
        assert_eq!(panel(&driver.scene()).place.state.text, "Playing");
        after_play(6);
        let scene = driver.scene();
        assert_eq!(settings.playback_check(&scene).taking, Some(Taking::Yes));
        assert_eq!(panel(&scene).place.state.text, "Playing");
    }

    #[test]
    fn truth_only_the_bound_renderers_addresses_confirm_its_reception() {
        for (octet, own) in [(1, true), (2, true), (3, false), (4, false), (5, false)] {
            let app = App::for_tests();
            let addr = |n| IpAddr::from([192, 0, 2, n]);
            let ActiveSession::Upnp(mut room) = upnp_session("") else { unreachable!() };
            room.renderer.ip = addr(1);
            room.renderer.host_addrs = vec![addr(2)];
            if octet == 2 { room.renderer.group_members.push("Den".into()); }
            room.renderer.group_member_addrs = vec![addr(3)];
            room.stream_grant = Some(app.grant_session("uuid:kitchen", room.renderer.stream_peers()));
            app.stream_gate.allow_beside("uuid:kitchen", addr(4));
            bind(&app, ActiveSession::Upnp(room));
            let _reader = app.hub.subscribe_from(addr(octet));
            let connection = app.session_number();
            let reception = app.upnp_reception(connection);
            assert_eq!(matches!(reception, Some(UpnpReception::Renderer { .. })), own, "reader {octet}");
            assert_eq!(matches!(&reception, Some(UpnpReception::Renderer { coordinator: Some(name) }) if name == "Kitchen"), octet == 2);
            assert_eq!(matches!(reception, Some(UpnpReception::Other(_))), !own);
            assert_eq!(app.upnp_reception(connection + 1), None);
        }
    }

    fn upnp_session(control_url: &str) -> ActiveSession {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        ActiveSession::Upnp(RendererSession {
            member: Default::default(),
            samples: Default::default(),
            renderer: Renderer {
                friendly_name: "Kitchen".into(),
                ip,
                base_url: String::new(),
                av_transport_control_url: String::new(),
                rendering_control_control_url: Some(control_url.into()),
                rendering_control_event_url: None,
                av_transport_event_url: None,
                connection_manager_control_url: None,
                udn: Some("uuid:kitchen".into()),
                zone_group_topology_control_url: None,
                group_rendering_control_control_url: None,
                group_rendering_control_event_url: None,
                zone_name: None,
                stereo_pair: false,
                group_members: Vec::new(),
                group_member_addrs: Vec::new(),
                group_member_ids: Vec::new(),
                confirmed_members: Vec::new(),
                reported_members: None,
                hidden_devices: Vec::new(),
                host_addrs: vec![ip],
                model_name: None,
                udn_conflict: false,
            },
            gena: GenaManager::new("http://127.0.0.1:1/gena".into()),
            transport: None,
            topology: None,
            stream_uri: String::new(),
            stream_grant: None,
            id_override: None,
            profile: StreamProfile::Legacy,
            stream_given_at: Instant::now(),
            played_at: Instant::now(),
        })
    }

    const APART: &str = r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_K"><ZoneGroupMember UUID="RINCON_K" ZoneName="Kitchen"/></ZoneGroup>
<ZoneGroup Coordinator="RINCON_L"><ZoneGroupMember UUID="RINCON_L" ZoneName="Living Room"/></ZoneGroup></ZoneGroups>"#;
    const TOGETHER: &str = r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_L"><ZoneGroupMember UUID="RINCON_L" ZoneName="Living Room"/>
<ZoneGroupMember UUID="RINCON_K" ZoneName="Kitchen"/></ZoneGroup></ZoneGroups>"#;
    const OTHER: &str = r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_O"><ZoneGroupMember UUID="RINCON_O" ZoneName="Office"/></ZoneGroup></ZoneGroups>"#;

    /// A system the list follows, with its subscription.
    fn watched(url: &str, sub: Option<Arc<GenaManager>>, units: &[&str]) -> WatchedSystem {
        WatchedSystem { url: url.into(), sub, units: units.iter().map(|u| u.to_string()).collect(), said: None }
    }

    /// A Sonos system's first word is the list as it was read; a change of
    /// its groups after that is news. A system's word about another
    /// system's units counts for neither.
    #[test]
    fn sonos_group_changes_are_told_per_system() {
        let groups = crate::sonos::parse_zone_group_state;
        let mut watch = TopologyWatch::default();
        watch.systems.push(watched("http://192.0.2.10:1400/ZoneGroupTopology/Event", None, &["RINCON_K", "RINCON_L"]));
        watch.systems.push(watched("http://192.0.2.20:1400/ZoneGroupTopology/Event", None, &["RINCON_O"]));
        assert!(!watch.heard(0, &groups(APART)), "the first word is the list as read");
        assert!(!watch.heard(0, &groups(APART)));
        assert!(!watch.heard(1, &groups(OTHER)), "the other system's first word");
        assert!(watch.heard(0, &groups(TOGETHER)), "Kitchen joined Living Room");
        assert!(!watch.heard(1, &groups(OTHER)));
        assert!(watch.heard(0, &groups(APART)), "and left again");
        // The playing room's own subscription speaks for its own system;
        // groups that name another system's units count for none.
        assert_eq!(watch.system_for("uuid:session", Some("RINCON_K"), &groups(TOGETHER)), Ok(Some(0)));
        assert_eq!(watch.system_for("uuid:session", Some("RINCON_O"), &groups(TOGETHER)), Err(()));
        assert_eq!(watch.system_for("uuid:session", Some("RINCON_X"), &groups(OTHER)), Err(()));
        // A subscription that is none of the systems' speaks for none.
        assert_eq!(watch.system_for("uuid:unknown", None, &groups(APART)), Err(()));
    }

    /// A burst of group changes starts one search at once and leaves at
    /// most one waiting, never closer than the gap to the one before.
    #[test]
    fn a_burst_of_group_changes_waits_for_one_search() {
        let mut watch = TopologyWatch::default();
        let t0 = Instant::now();
        assert_eq!(watch.want_search(t0), Some(Duration::ZERO));
        for _ in 0..20 {
            assert_eq!(watch.want_search(t0), None, "one waits already");
        }
        watch.search_starts(t0);
        let soon = t0 + Duration::from_secs(3);
        assert_eq!(watch.want_search(soon), Some(GROUP_SEARCH_GAP - Duration::from_secs(3)));
        assert_eq!(watch.want_search(soon), None);
        watch.search_starts(t0 + GROUP_SEARCH_GAP);
        assert_eq!(watch.want_search(t0 + GROUP_SEARCH_GAP * 3), Some(Duration::ZERO));
    }

    /// Group-change events reach the list only on a subscription the app
    /// holds, from the unit it was made with; the HTTP server turns the
    /// others away before anything reads them.
    #[test]
    fn group_change_events_count_only_on_the_apps_own_subscriptions() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        use std::io::{Read as _, Write as _};
        // A Sonos on this PC's loopback that accepts the subscription.
        let fake = FakeRenderer::start(|_| {
            Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:watched-1\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n".to_string())
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap();
        let discovery = crate::ssdp::DiscoveryState::new();
        let config = AppConfig { bind: SocketAddr::new(bind.ip(), 0), advertise_ip: Some(bind.ip()), ..App::test_config() };
        let app = App::with_settings(config, UserConfig::in_memory(), Some(discovery.clone()), None);
        let mut config = crate::http_server::HttpServerConfig::minimal(bind, app.hub.clone());
        let heard = app.clone();
        config.gena_callback = Some(Arc::new(move |_path: &str, body: &str| {
            if let Some(groups) = crate::sonos::parse_topology_notify(body) {
                heard.note_topology(groups);
            }
        }));
        let stopped = app.clone();
        let server = crate::http_server::serve_on(listener, config, move || stopped.is_shutting_down()).unwrap();
        app.set_stream_port(bind.port());
        discovery.memory().topology_sources.lock().unwrap().push(crate::sonos::TopologySource {
            control_url: fake.url("/ZoneGroupTopology/Control"),
            addr: fake.addr().ip(),
            units: ["RINCON_K".into(), "RINCON_L".into()].into(),
        });
        app.follow_topology();
        let req = fake.next_request(Duration::from_secs(5)).expect("group-change subscription");
        assert_eq!((req.method.as_str(), req.target.as_str()), ("SUBSCRIBE", "/ZoneGroupTopology/Event"));
        assert_eq!(req.header("CALLBACK"), Some(format!("<http://{bind}/gena>").as_str()));
        let until = Instant::now() + Duration::from_secs(5);
        while !app.topology_watch.lock().unwrap().systems.iter().any(|s| s.sub.is_some()) {
            assert!(Instant::now() < until, "subscription was not registered");
            std::thread::yield_now();
        }
        // Another Sonos system on the network, with Office.
        app.topology_watch.lock().unwrap().systems.push(watched("http://192.0.2.20:1400/ZoneGroupTopology/Event", None, &["RINCON_O"]));
        // A live subscription of the app's, made with another address.
        let elsewhere = crate::gena::registry().begin_subscribe(vec!["192.0.2.7".parse().unwrap()]);
        crate::gena::registry().finish_subscribe(elsewhere, Some(("uuid:elsewhere", std::time::Instant::now() + std::time::Duration::from_secs(60))));
        let notify = |sid: &str, topology: &str| {
            let escaped = topology.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
            let body = format!(
                "<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\"><e:property><ZoneGroupState>{escaped}</ZoneGroupState></e:property></e:propertyset>"
            );
            let mut conn = std::net::TcpStream::connect(bind).unwrap();
            write!(
                conn,
                "NOTIFY /gena HTTP/1.1\r\nHOST: {bind}\r\nCONTENT-TYPE: text/xml\r\nNT: upnp:event\r\nNTS: upnp:propchange\r\nSID: {sid}\r\nSEQ: 0\r\nCONTENT-LENGTH: {}\r\nCONNECTION: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut answer = String::new();
            let _ = conn.read_to_string(&mut answer);
            answer.lines().next().unwrap_or_default().to_string()
        };
        let said = |app: &App| app.topology_watch.lock().unwrap().systems[0].said;
        assert!(notify("uuid:unknown", TOGETHER).contains(" 412"), "an id that is none of the app's");
        assert!(notify("uuid:elsewhere", TOGETHER).contains(" 412"), "one of the app's ids, from another address");
        assert_eq!(said(&app), None);
        assert!(notify("uuid:watched-1", APART).contains(" 200"));
        let first = said(&app);
        assert!(first.is_some(), "the system's first word");
        assert!(!app.topology_watch.lock().unwrap().search_pending);
        // Its word about another system's units counts for nothing.
        assert!(notify("uuid:watched-1", OTHER).contains(" 200"));
        assert_eq!(said(&app), first);
        // A burst of changes: one search, at most one waiting.
        for topology in [TOGETHER, APART, TOGETHER, APART, TOGETHER] {
            assert!(notify("uuid:watched-1", topology).contains(" 200"));
        }
        assert_ne!(said(&app), first);
        let watch = app.topology_watch.lock().unwrap();
        assert!(watch.last_search.is_some() || watch.search_pending);
        drop(watch);
        app.request_shutdown();
        let _ = std::net::TcpStream::connect(bind);
        server.join().unwrap();
    }

    /// A Sonos that refuses GetZoneGroupState, as large systems do, is read
    /// before sound goes to it from the event it sends on subscribing: the
    /// event reaches the app's own HTTP server, is the read's, and the
    /// subscription ends at once, after which its events are turned away.
    #[test]
    fn a_sonos_that_refuses_its_group_list_is_read_from_its_event() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        use std::io::{Read as _, Write as _};
        /// An event to the app at `to`, as a Sonos sends it: the answer's
        /// status line.
        fn event(to: std::net::SocketAddr, sid: &str, topology: &str) -> String {
            let escaped = topology.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
            let body = format!(
                "<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\"><e:property><ZoneGroupState>{escaped}</ZoneGroupState></e:property></e:propertyset>"
            );
            let mut conn = std::net::TcpStream::connect(to).unwrap();
            write!(
                conn,
                "NOTIFY /gena HTTP/1.1\r\nHOST: {to}\r\nCONTENT-TYPE: text/xml\r\nNT: upnp:event\r\nNTS: upnp:propchange\r\nSID: {sid}\r\nSEQ: 0\r\nCONTENT-LENGTH: {}\r\nCONNECTION: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut answer = String::new();
            let _ = conn.read_to_string(&mut answer);
            answer.lines().next().unwrap_or_default().to_string()
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap();
        // A Sonos that refuses the action and sends its event as soon as it
        // is subscribed to.
        let fake = FakeRenderer::start(move |req| match req.method.as_str() {
            "SUBSCRIBE" => {
                assert_eq!(req.header("CALLBACK"), Some(format!("<http://{bind}/gena>").as_str()));
                std::thread::spawn(move || event(bind, "uuid:one-event-1", TOGETHER));
                Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:one-event-1\r\nTIMEOUT: Second-60\r\nContent-Length: 0\r\n\r\n".to_string())
            }
            "UNSUBSCRIBE" => Reply::ok(""),
            _ => Reply::status(501, "Not Implemented", &[], ""),
        });
        let discovery = crate::ssdp::DiscoveryState::new();
        let config = AppConfig { bind: SocketAddr::new(bind.ip(), 0), advertise_ip: Some("127.0.0.1".parse().unwrap()), ..App::test_config() };
        let app = App::with_settings(config, UserConfig::in_memory(), Some(discovery.clone()), None);
        let mut server = crate::http_server::HttpServerConfig::minimal(bind, app.hub.clone());
        let heard = app.clone();
        server.gena_callback = Some(Arc::new(move |_path: &str, body: &str| {
            if let Some(groups) = crate::sonos::parse_topology_notify(body) {
                heard.note_topology(groups);
            }
        }));
        let stopped = app.clone();
        let server = crate::http_server::serve_on(listener, server, move || stopped.is_shutting_down()).unwrap();

        app.set_stream_port(bind.port());
        let living = Renderer { udn: Some("uuid:RINCON_L".into()), ..sonos_on(&fake) };
        let living = crate::sonos::resolve_group_coordinator(living, &|_| None, None, discovery.memory().topology_events());
        assert_eq!(living.display_name(), "Living Room + Kitchen");
        let asked: Vec<String> = fake.requests().iter().map(|r| r.method.clone()).collect();
        assert_eq!(asked, ["POST", "SUBSCRIBE", "UNSUBSCRIBE"]);
        assert!(event(bind, "uuid:one-event-1", APART).contains(" 412"));
        app.request_shutdown();
        let _ = std::net::TcpStream::connect(bind);
        server.join().unwrap();
    }

    /// The Sonos room that played this PC's sound left its group. The room
    /// that leads the rest is asked what it plays: on its own word that it
    /// plays this PC's stream, the session moves there, with the new room's
    /// events and none of the old room's, and with privacy on, the new
    /// room, its group and the device allowed for it may fetch the stream
    /// and the room that left keeps access. When it plays something else,
    /// the session stays as it was.
    #[test]
    fn the_session_moves_to_the_room_that_leads_the_group_only_on_its_word() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        const STREAM: &str = "http://192.168.1.10:8080/stream.raw";
        const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
        let subscribed = |sid: &str| Reply::raw(format!("HTTP/1.1 200 OK\r\nSID: {sid}\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"));
        for (plays, moves) in [(STREAM, true), ("x-sonos-spotify:spotify%3atrack%3a1", false)] {
            let kitchen = FakeRenderer::start(move |req| match req.method.as_str() {
                "SUBSCRIBE" => subscribed("uuid:kitchen-events"),
                "UNSUBSCRIBE" => Reply::ok(""),
                _ => match req.soap_action().unwrap_or_default() {
                    "GetTransportInfo" => Reply::soap_ok(AVT, "GetTransportInfo", &[("CurrentTransportState", "PLAYING")]),
                    "GetMediaInfo" => Reply::soap_ok(AVT, "GetMediaInfo", &[("CurrentURI", plays)]),
                    other => Reply::soap_fault(401, other),
                },
            });
            let living = FakeRenderer::start(move |req| match req.method.as_str() {
                "SUBSCRIBE" => subscribed("uuid:living-events"),
                _ => Reply::ok(""),
            });
            let app = App::for_tests();
            // Living Room at .20 played; Kitchen at .21 leads Bedroom at .22,
            // and a device at .77 is allowed for Kitchen. Only the speaker
            // picked may listen.
            let at = |n: u8| IpAddr::from([192, 168, 1, n]);
            let ActiveSession::Upnp(mut s) = upnp_session(&living.url("/RenderingControl/Control")) else { unreachable!() };
            s.renderer.udn = Some("uuid:RINCON_L".into());
            (s.renderer.ip, s.renderer.host_addrs) = (at(20), vec![at(20)]);
            s.gena = GenaManager::new("http://127.0.0.1:1/gena".into());
            s.gena.subscribe(&living.url("/RenderingControl/Event")).unwrap();
            s.stream_uri = STREAM.into();
            s.stream_grant = Some(app.grant_session("uuid:RINCON_L", s.renderer.stream_peers()));
            bind(&app, ActiveSession::Upnp(s));
            app.stream_gate.set_mode(ListeningMode::AlwaysBlock);
            let allowed = crate::user_config::AllowedDevice { identity: Default::default(), address: at(77).into(), name: None };
            app.user_config.lock().unwrap().temporary_devices.insert("uuid:RINCON_K".into(), vec![allowed]);
            let number = app.session_number();
            let to = Renderer {
                udn: Some("uuid:RINCON_K".into()),
                zone_name: Some("Kitchen".into()),
                ip: at(21),
                host_addrs: vec![at(21)],
                group_member_addrs: vec![at(22)],
                av_transport_event_url: Some(kitchen.url("/AVTransport/Event")),
                ..sonos_on(&kitchen)
            };
            app.allow_for("uuid:RINCON_L", at(78), None);
            let companion = app.hub.subscribe_from(at(78));
            let moved = app.move_session_to(number, to);
            app.prune_stream_clients();
            publish(&app);
            assert!(companion.try_recv().is_ok(), "a coordinator handoff never cuts a companion’s stream");
            assert!(app.stream_gate.allows(at(78)));
            app.stop_allowing("uuid:RINCON_L", at(78));
            assert!(!app.stream_gate.allows(at(78)), "the original permission is still revocable");
            let may_fetch = |n: u8| app.stream_gate.check(at(n)).is_ok();
            let guard = app.session.lock().unwrap();
            let Some(ActiveSession::Upnp(now)) = guard.as_ref() else { panic!("a UPnP session") };
            let subscribed_to_kitchen = kitchen.requests().iter().filter(|r| r.method == "SUBSCRIBE").count();
            if moves {
                assert_eq!(moved.as_deref(), Some("uuid:RINCON_K"));
                assert_eq!(now.renderer.udn.as_deref(), Some("uuid:RINCON_K"));
                assert_eq!(now.stream_uri, STREAM);
                assert!(may_fetch(21) && may_fetch(22) && may_fetch(77), "Kitchen, its group and its allowed device may fetch");
                assert!(may_fetch(20), "Living Room keeps playing");
                assert!(now.transport.is_some() && now.topology.is_some());
                assert_eq!(subscribed_to_kitchen, 3, "volume, transport and group events");
                drop(guard);
                assert_ne!(app.session_number(), number);
                let ended = std::iter::from_fn(|| living.next_request(Duration::from_secs(5))).any(|r| r.method == "UNSUBSCRIBE");
                assert!(ended, "the old room's events end");
            } else {
                assert_eq!(moved, None);
                assert_eq!(now.renderer.udn.as_deref(), Some("uuid:RINCON_L"));
                assert!(may_fetch(20) && !may_fetch(21), "what may fetch stays Living Room's");
                assert_eq!(subscribed_to_kitchen, 0);
                drop(guard);
                assert_eq!(app.session_number(), number);
            }
            let sent: Vec<String> = kitchen.soap_actions();
            assert!(sent.iter().all(|a| a == "GetTransportInfo" || a == "GetMediaInfo"), "nothing sent to play: {sent:?}");
        }
    }

    /// A room joins the Sonos room that plays this PC's sound, in the Sonos
    /// app. Told on the playing room's own subscription, the session's
    /// group follows: the volume moves the whole group, and the session is
    /// named after both rooms. The same groups told on another of the
    /// app's subscriptions change nothing.
    #[test]
    fn the_playing_room_follows_its_own_group() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|req| {
            if req.method == "SUBSCRIBE" {
                Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:room-topology\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n".to_string())
            } else {
                Reply::soap_ok("urn:schemas-upnp-org:service:GroupRenderingControl:1", req.soap_action().unwrap_or_default(), &[])
            }
        });
        let app = App::for_tests();
        let topology = GenaManager::new("http://127.0.0.1:1/gena".into());
        topology.subscribe(&fake.url("/ZoneGroupTopology/Event")).unwrap();
        let ActiveSession::Upnp(mut s) = upnp_session(&fake.url("/RenderingControl/Control")) else { unreachable!() };
        s.renderer = Renderer {
            udn: Some("uuid:RINCON_K".into()),
            zone_name: Some("Kitchen".into()),
            group_rendering_control_control_url: Some(fake.url("/GroupRenderingControl/Control")),
            group_rendering_control_event_url: Some(fake.url("/GroupRenderingControl/Event")),
            ..sonos_on(&fake)
        };
        s.topology = Some(topology);
        s.stream_grant = Some(app.grant_session("uuid:RINCON_K", vec![s.renderer.ip]));
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        bind(&app, ActiveSession::Upnp(s));
        let joined = crate::sonos::parse_zone_group_state(
            r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_K"><ZoneGroupMember UUID="RINCON_K" ZoneName="Kitchen"/>
<ZoneGroupMember UUID="RINCON_B" ZoneName="Bedroom" Location="http://192.0.2.21:1400/desc.xml"/></ZoneGroup></ZoneGroups>"#,
        );
        let group_volume = |app: &App| {
            let guard = app.session.lock().unwrap();
            matches!(guard.as_ref().and_then(|s| s.volume_control()), Some(VolumeControl::UpnpGroup(..)))
        };
        let name = |app: &App| app.session.lock().unwrap().as_ref().map(|s| s.friendly_name());
        let here: IpAddr = "127.0.0.1".parse().unwrap();
        crate::gena::delivering("uuid:another-subscription", here, || app.note_topology(joined.clone()));
        assert!(!app.stream_gate.allows(ip("192.0.2.21")));
        assert!(!group_volume(&app));
        assert_eq!(name(&app).as_deref(), Some("Kitchen"));
        crate::gena::delivering("uuid:room-topology", here, || app.note_topology(joined.clone()));
        assert!(app.stream_gate.allows(ip("192.0.2.21")));
        assert!(group_volume(&app));
        assert_eq!(name(&app).as_deref(), Some("Kitchen + Bedroom"));
    }

    /// A Sonos whose every service is on `fake`: it is offered the
    /// original stream only, so one offer is all a test of it sees.
    fn sonos_on(fake: &crate::fake_renderer::FakeRenderer) -> Renderer {
        let ActiveSession::Upnp(s) = upnp_session(&fake.url("/RenderingControl/Control")) else { unreachable!() };
        Renderer {
            base_url: fake.url(""),
            av_transport_control_url: fake.url("/AVTransport/Control"),
            rendering_control_event_url: Some(fake.url("/RenderingControl/Event")),
            zone_group_topology_control_url: Some(fake.url("/ZoneGroupTopology/Control")),
            ..s.renderer
        }
    }

    /// Nothing remembered, the app's own budget.
    fn first_offer() -> StreamOffer {
        StreamOffer { base_url: "http://127.0.0.1:1".into(), remembered: None, initial_buffer_ms: 0, budget: CONNECT_BUDGET }
    }

    /// A renderer (not a Sonos) whose every service is on `fake`.
    fn renderer_on(fake: &crate::fake_renderer::FakeRenderer) -> Renderer {
        Renderer { zone_group_topology_control_url: None, ..sonos_on(fake) }
    }

    /// Progress reports a connect made, in order.
    fn steps_of(f: impl FnOnce(&(dyn Fn(ConnectStep) + Sync))) -> Vec<ConnectStep> {
        let seen = Mutex::new(Vec::new());
        f(&|step| seen.lock().unwrap().push(step));
        seen.into_inner().unwrap()
    }

    #[test]
    fn no_further_offer_starts_when_the_budget_is_nearly_spent() {
        use crate::fake_renderer::{FakeRenderer, Reply, AV_TRANSPORT};
        let fake = FakeRenderer::start(|req| match req.soap_action() {
            Some("SetAVTransportURI") => Reply::soap_fault(714, "Illegal MIME-type"),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None => Reply::status(404, "Not Found", &[], ""),
        });
        // Less than an offer's worth of budget once the first is refused.
        let offer = StreamOffer { budget: Duration::from_secs(5), ..first_offer() };
        let e = start_session(renderer_on(&fake), &offer, "http://127.0.0.1:1/gena", None, &|_| {}).err().unwrap();
        assert_eq!(e.formats_tried, 1);
        assert_eq!(e.out_of_time, None);
        assert_eq!(fake.soap_actions(), ["Stop", "SetAVTransportURI"]);
    }

    #[test]
    fn a_speaker_that_never_answers_costs_no_more_than_the_budget() {
        use crate::fake_renderer::{FakeRenderer, Reply, AV_TRANSPORT};
        let fake = FakeRenderer::start(|req| match req.soap_action() {
            Some("SetAVTransportURI") => Reply::silent(),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None => Reply::status(404, "Not Found", &[], ""),
        });
        let offer = StreamOffer { budget: Duration::from_millis(1500), ..first_offer() };
        let start = Instant::now();
        let e = start_session(renderer_on(&fake), &offer, "http://127.0.0.1:1/gena", None, &|_| {}).err().unwrap();
        assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
        assert_eq!(e.out_of_time, Some(Duration::from_millis(1500)), "{:#}", e.error);
        let app = test_app();
        assert_eq!(
            app.upnp_failure_message("Kitchen", "uuid:kitchen", &e),
            "Kitchen was too slow to answer, so Stream To Speaker stopped trying after 1.5 seconds. Try again in a \
             moment; if it keeps happening, restart Kitchen."
        );
    }

    #[test]
    fn a_slow_answer_and_another_offer_are_reported_as_they_happen() {
        use crate::fake_renderer::{FakeRenderer, Reply, AV_TRANSPORT};
        let sets = Mutex::new(0);
        let fake = FakeRenderer::start(move |req| match req.soap_action() {
            Some("SetAVTransportURI") => {
                let mut n = sets.lock().unwrap();
                *n += 1;
                match *n {
                    1 => Reply::soap_fault(714, "Illegal MIME-type"),
                    // The second offer: answered late.
                    _ => Reply::soap_ok(AV_TRANSPORT, "SetAVTransportURI", &[]).after(Duration::from_millis(3500)),
                }
            }
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None if req.method == "GET" => Reply::status(404, "Not Found", &[], ""),
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:steps\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"),
        });
        let steps = steps_of(|progress| {
            let started = start_session(renderer_on(&fake), &first_offer(), "http://127.0.0.1:1/gena", None, progress).unwrap();
            started.session.gena.unsubscribe();
        });
        crate::gena::registry().remove("uuid:steps");
        assert_eq!(
            steps,
            [
                ConnectStep { offer: 1, waiting: false },
                ConnectStep { offer: 1, waiting: true },
                ConnectStep { offer: 1, waiting: false },
            ]
        );
    }

    #[test]
    fn progress_reads_as_what_is_happening() {
        let text = |offer, waiting| ConnectStep { offer, waiting }.text();
        assert_eq!(text(0, false), None);
        assert_eq!(text(0, true).as_deref(), Some("Waiting for the speaker to answer…"));
        assert_eq!(text(1, false).as_deref(), Some("The speaker didn't take the stream. Offering it another way…"));
        assert_eq!(text(1, true).as_deref(), Some("Offering the stream another way. Waiting for the speaker to answer…"));
        assert_eq!(text(2, false).as_deref(), Some("The speaker didn't take that either. Offering the stream a third way…"));
        assert_eq!(text(2, true).as_deref(), Some("Offering the stream a third way. Waiting for the speaker to answer…"));
    }

    /// A renderer that answers each AVTransport action with `play`'s
    /// answers to Play in turn (then success) and accepts the rest.
    fn renderer_answering_play(play: Vec<crate::fake_renderer::Reply>) -> crate::fake_renderer::FakeRenderer {
        use crate::fake_renderer::{FakeRenderer, Reply, AV_TRANSPORT};
        let play = Mutex::new(play.into_iter());
        FakeRenderer::start(move |req| match req.soap_action() {
            Some("Play") => play.lock().unwrap().next().unwrap_or_else(|| Reply::soap_ok(AV_TRANSPORT, "Play", &[])),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            // GENA SUBSCRIBE / UNSUBSCRIBE.
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:fake-session\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"),
        })
    }

    #[test]
    fn a_play_refused_after_the_uri_was_taken_is_followed_by_stop() {
        use crate::fake_renderer::Reply;
        let fake = renderer_answering_play(vec![Reply::soap_fault(704, "Playing failed")]);
        let r = start_session(sonos_on(&fake), &first_offer(), "http://127.0.0.1:1/gena", None, &|_| {});
        assert!(r.is_err());
        // The renderer holds our URI; it is told to let go of it.
        assert_eq!(fake.soap_actions(), ["Stop", "SetAVTransportURI", "Play", "Stop"]);
    }

    #[test]
    fn play_answered_transition_not_available_is_tried_once_more() {
        use crate::fake_renderer::Reply;
        // 701: the renderer is still busy taking the URI.
        let fake = renderer_answering_play(vec![Reply::soap_fault(701, "Transition not available")]);
        let session = start_session(sonos_on(&fake), &first_offer(), "http://127.0.0.1:1/gena", None, &|_| {})
            .expect("the second Play is accepted")
            .session;
        assert_eq!(fake.soap_actions(), ["Stop", "SetAVTransportURI", "Play", "Play"]);
        session.gena.unsubscribe();
        crate::gena::registry().remove("uuid:fake-session");

        // Refused twice: given up, and the renderer is stopped.
        let fake = renderer_answering_play(vec![
            Reply::soap_fault(701, "Transition not available"),
            Reply::soap_fault(701, "Transition not available"),
        ]);
        assert!(start_session(sonos_on(&fake), &first_offer(), "http://127.0.0.1:1/gena", None, &|_| {}).is_err());
        assert_eq!(fake.soap_actions(), ["Stop", "SetAVTransportURI", "Play", "Play", "Stop"]);
    }

    /// A speaker added by the address of `fake`'s description.
    fn manual_upnp(fake: &crate::fake_renderer::FakeRenderer) -> ManualSpeaker {
        ManualSpeaker { kind: ManualKind::Upnp, name: String::new(), host: fake.url("/description.xml"), port: 0 }
    }

    #[test]
    fn a_refused_connect_tells_the_person_why_in_the_apps_words() {
        use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT};
        let fake = FakeRenderer::start(|req| match req.soap_action() {
            Some("SetAVTransportURI") => Reply::soap_fault(714, "Illegal MIME-type"),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None => Reply::ok(&renderer_description("Den Amp", &[])),
        });
        let app = serving_app();
        let Err(msg) = app.start_upnp_manual(&manual_upnp(&fake)) else { panic!("connected") };
        // It lists no types, so it is offered three in turn.
        assert_eq!(
            msg,
            "Den Amp didn't take the stream in any of the 3 ways Stream To Speaker offered it. \
             (Den Amp answered: UPnP error 714, \"Illegal MIME-type\".)"
        );
    }

    // ---- stream profiles, end to end ----------------------------------

    /// An app whose HTTP server is up on loopback, so a renderer can fetch
    /// what it is given, and whose settings stay in memory.
    fn serving_app() -> Arc<App> {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let app = App::new(
            AppConfig {
                advertise_ip: None,
                bind: SocketAddr::from(([127, 0, 0, 1], port)),
                initial_buffer_ms: 0,
                silence_packets_threshold: 0,
                no_silence_injection: false,
                no_discovery: true,
                web_enabled: false,
                has_window: false,
                ssdp_iface: None,
            },
            None,
            None,
        );
        *app.user_config.lock().unwrap() = UserConfig::in_memory();
        crate::http_server::start_http_server(crate::http_server::HttpServerConfig::minimal(app.config.bind, app.hub.clone()))
            .unwrap();
        app
    }

    /// What a renderer that checks the stream saw of it.
    #[derive(Default, Debug)]
    struct Probed {
        /// Each URI it was given, the type its metadata named, and the
        /// type a HEAD of it answered with.
        offered: Vec<(String, String, String)>,
        /// The type each GET of the stream it plays answered with.
        fetched: Vec<String>,
    }

    /// The `Content-Type` of `method uri`, from our own server.
    fn stream_type(method: &str, uri: &str) -> String {
        use std::io::{Read, Write};
        let url = url::Url::parse(uri).unwrap();
        let mut s = std::net::TcpStream::connect((url.host_str().unwrap(), url.port().unwrap())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let host = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
        s.write_all(
            format!("{method} {} HTTP/1.1\r\nHost: {host}\r\ngetContentFeatures.dlna.org: 1\r\nConnection: close\r\n\r\n", url.path())
                .as_bytes(),
        )
        .unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        head.split("\r\n").find_map(|l| l.strip_prefix("Content-Type: ")).unwrap_or("").to_string()
    }

    /// A renderer like the KEF LSX II LT: its ConnectionManager lists
    /// `sinks` (None: it has none), it takes a URI only when a HEAD of it
    /// answers with a type in `plays`, and on Play it fetches the stream.
    /// `more`: further services in its description.
    fn strict_renderer(
        sinks: Option<&'static str>,
        plays: &'static [&'static str],
        more: &'static [&'static str],
    ) -> (crate::fake_renderer::FakeRenderer, Arc<Mutex<Probed>>) {
        use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT, CONNECTION_MANAGER};
        let probed = Arc::new(Mutex::new(Probed::default()));
        let seen = probed.clone();
        let current = Mutex::new(String::new());
        let fake = FakeRenderer::start(move |req| match req.soap_action() {
            Some("GetProtocolInfo") => match sinks {
                Some(list) => Reply::soap_ok(CONNECTION_MANAGER, "GetProtocolInfo", &[("Source", ""), ("Sink", list)]),
                None => Reply::status(404, "Not Found", &[], ""),
            },
            Some("SetAVTransportURI") => {
                let uri = req.soap_arg("CurrentURI").unwrap();
                let didl = req.soap_arg("CurrentURIMetaData").unwrap();
                let doc = roxmltree::Document::parse(&didl).unwrap();
                let info = doc.descendants().find(|n| n.tag_name().name() == "res").unwrap().attribute("protocolInfo").unwrap();
                let didl_type = info.split(':').nth(2).unwrap().to_string();
                let head_type = stream_type("HEAD", &uri);
                seen.lock().unwrap().offered.push((uri.clone(), didl_type, head_type.clone()));
                if plays.iter().any(|t| t.eq_ignore_ascii_case(&head_type)) {
                    *current.lock().unwrap() = uri;
                    Reply::soap_ok(AV_TRANSPORT, "SetAVTransportURI", &[])
                } else {
                    Reply::soap_fault(714, "Illegal MIME-type")
                }
            }
            Some("Play") => {
                let uri = current.lock().unwrap().clone();
                seen.lock().unwrap().fetched.push(stream_type("GET", &uri));
                Reply::soap_ok(AV_TRANSPORT, "Play", &[])
            }
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None if req.method == "GET" => Reply::ok(&renderer_description("Den Amp", more)),
            // GENA SUBSCRIBE / UNSUBSCRIBE.
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:strict\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"),
        });
        (fake, probed)
    }

    /// The stream paths a renderer was offered, in order.
    fn offered_paths(probed: &Mutex<Probed>) -> Vec<String> {
        probed.lock().unwrap().offered.iter().map(|(uri, _, _)| url::Url::parse(uri).unwrap().path().to_string()).collect()
    }

    fn end((session, _device): (ActiveSession, DeviceUse)) {
        session.stop();
        crate::gena::registry().remove("uuid:strict");
    }

    #[test]
    fn a_renderer_that_checks_the_type_gets_one_it_lists_on_head_get_and_metadata_alike() {
        // As a KEF LSX II LT on firmware 2.2.91 does.
        let (fake, probed) = strict_renderer(
            Some("http-get:*:audio/wav:*,http-get:*:audio/wave:*,http-get:*:audio/x-wav:*,http-get:*:audio/mpeg:*"),
            &["audio/wav", "audio/wave", "audio/x-wav"],
            &["ConnectionManager"],
        );
        let app = serving_app();
        let m = manual_upnp(&fake);
        let session = app.start_upnp_manual(&m).expect("the speaker plays");
        let p = probed.lock().unwrap();
        // The original stream first, refused at once; then a type it lists.
        let paths: Vec<String> = p.offered.iter().map(|(uri, _, _)| url::Url::parse(uri).unwrap().path().to_string()).collect();
        assert_eq!(paths, ["/stream.raw", "/wav/stream.wav"]);
        let (uri, didl_type, head_type) = &p.offered[1];
        let offered = url::Url::parse(uri).unwrap();
        let ActiveSession::Upnp(s) = &session.0 else { unreachable!() };
        let connection = s.stream_grant.as_ref().unwrap().id().to_string();
        assert!(offered.query_pairs().any(|(key, value)| key == "connection" && value == connection));
        assert_eq!((didl_type.as_str(), head_type.as_str()), ("audio/wav", "audio/wav"));
        assert_eq!(p.fetched, ["audio/wav"]);
        drop(p);
        // Its list was asked for only after the refusal.
        let actions: Vec<String> = fake.soap_actions();
        assert_eq!(actions, ["Stop", "SetAVTransportURI", "GetProtocolInfo", "Stop", "SetAVTransportURI", "Play"]);
        assert_eq!(s.profile, StreamProfile::Wav);
        end(session);
        // Remembered: the next connect plays at the first offer, unasked.
        probed.lock().unwrap().offered.clear();
        let before = fake.soap_actions().len();
        let session = app.start_upnp_manual(&m).unwrap();
        assert_eq!(offered_paths(&probed), ["/wav/stream.wav"]);
        assert_eq!(fake.soap_actions()[before..], ["Stop", "SetAVTransportURI", "Play"]);
        end(session);
    }

    #[test]
    fn a_speaker_is_given_the_port_the_stream_server_took() {
        // No port was asked for and the default one was in use, so the
        // server took another: the speaker is sent that one, for the stream
        // and for its events, and so is the phone's link.
        let (fake, probed) = strict_renderer(
            Some("http-get:*:audio/wav:*"),
            &["audio/vnd.wave;codec=1", "audio/wav"],
            &["ConnectionManager"],
        );
        let app = serving_app();
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let took = crate::http_server::start_http_server(crate::http_server::HttpServerConfig::minimal(any, app.hub.clone()))
            .unwrap();
        assert_ne!(took, app.config.bind.port());
        app.set_stream_port(took);
        let session = app.start_upnp_manual(&manual_upnp(&fake)).expect("the speaker plays");
        let (uri, _, head_type) = probed.lock().unwrap().offered[0].clone();
        assert_eq!(url::Url::parse(&uri).unwrap().port(), Some(took), "{uri}");
        assert!(!head_type.is_empty(), "the stream answered there");
        let callbacks: Vec<String> =
            fake.requests().iter().filter_map(|r| r.header("CALLBACK").map(str::to_string)).collect();
        assert!(!callbacks.is_empty() && callbacks.iter().all(|c| c.contains(&format!(":{took}/"))), "{callbacks:?}");
        end(session);
        app.set_web_ui_enabled(true).unwrap();
        let link = app.web_link().expect("a link while on");
        assert!(link.contains(&format!(":{took}/r/")), "{link}");
    }

    #[test]
    fn a_renderer_that_takes_the_original_stream_gets_exactly_the_requests_it_always_got() {
        // It has a ConnectionManager, and is never asked anything of it.
        let (fake, probed) = strict_renderer(
            Some("http-get:*:audio/wav:*"),
            &["audio/vnd.wave;codec=1", "audio/wav"],
            &["ConnectionManager"],
        );
        let app = serving_app();
        let session = app.start_upnp_manual(&manual_upnp(&fake)).expect("the speaker plays");
        let seen: Vec<(String, String, Option<String>)> = fake
            .requests()
            .iter()
            .map(|r| (r.method.clone(), r.target.clone(), r.soap_action().map(str::to_string)))
            .collect();
        let req = |m: &str, t: &str, a: Option<&str>| (m.to_string(), t.to_string(), a.map(str::to_string));
        assert_eq!(
            seen,
            [
                req("GET", "/description.xml", None),
                req("POST", "/AVTransport/Control", Some("Stop")),
                req("POST", "/AVTransport/Control", Some("SetAVTransportURI")),
                req("POST", "/AVTransport/Control", Some("Play")),
                req("SUBSCRIBE", "/RenderingControl/Event", None),
                // Its transport's events: whether someone else takes it,
                // and when it refills its buffer.
                req("SUBSCRIBE", "/AVTransport/Event", None),
            ]
        );
        let p = probed.lock().unwrap();
        let (uri, didl_type, head_type) = &p.offered[0];
        assert_eq!(url::Url::parse(&uri).unwrap().path(), "/stream.raw");
        assert_eq!((didl_type.as_str(), head_type.as_str()), ("audio/wav", "audio/vnd.wave;codec=1"));
        drop(p);
        let ActiveSession::Upnp(s) = &session.0 else { unreachable!() };
        assert_eq!(s.profile, StreamProfile::Legacy);
        end(session);
    }

    #[test]
    fn without_a_list_the_original_stream_comes_first_and_the_next_follows_a_refusal() {
        let (fake, probed) = strict_renderer(None, &["audio/L16;rate=44100;channels=2"], &[]);
        let app = serving_app();
        let session = app.start_upnp_manual(&manual_upnp(&fake)).expect("the third profile plays");
        assert_eq!(offered_paths(&probed), ["/stream.raw", "/wav/stream.wav", "/l16/stream.raw"]);
        assert_eq!(probed.lock().unwrap().fetched, ["audio/L16;rate=44100;channels=2"]);
        // Each attempt a clean Stop, SetAVTransportURI, Play.
        let actions: Vec<String> = fake.soap_actions().into_iter().filter(|a| a != "GetProtocolInfo").collect();
        assert_eq!(actions, ["Stop", "SetAVTransportURI", "Stop", "SetAVTransportURI", "Stop", "SetAVTransportURI", "Play"]);
        end(session);
    }

    #[test]
    fn a_renderer_refusing_everything_costs_three_attempts() {
        let (fake, probed) = strict_renderer(None, &["audio/flac"], &[]);
        let app = serving_app();
        let Err(msg) = app.start_upnp_manual(&manual_upnp(&fake)) else { panic!("connected") };
        assert_eq!(offered_paths(&probed).len(), 3);
        assert_eq!(
            msg,
            "Den Amp didn't take the stream in any of the 3 ways Stream To Speaker offered it. \
             (Den Amp answered: UPnP error 714, \"Illegal MIME-type\".)"
        );
    }

    #[test]
    fn a_sonos_gets_the_original_stream_and_nothing_else() {
        let (fake, probed) = strict_renderer(Some("http-get:*:audio/wav:*"), &[], &["ZoneGroupTopology", "ConnectionManager"]);
        let app = serving_app();
        assert!(app.start_upnp_manual(&manual_upnp(&fake)).is_err());
        assert_eq!(offered_paths(&probed), ["/stream.raw"]);
        // Never asked for its list.
        assert!(!fake.soap_actions().iter().any(|a| a == "GetProtocolInfo"), "{:?}", fake.soap_actions());
        let p = probed.lock().unwrap();
        assert_eq!((p.offered[0].1.as_str(), p.offered[0].2.as_str()), ("audio/wav", "audio/vnd.wave;codec=1"));
    }

    #[test]
    fn the_profile_a_speaker_played_is_where_it_starts_next_time() {
        let (fake, probed) = strict_renderer(None, &["audio/wav"], &[]);
        let app = serving_app();
        let m = manual_upnp(&fake);
        let session = app.start_upnp_manual(&m).unwrap();
        assert_eq!(offered_paths(&probed), ["/stream.raw", "/wav/stream.wav"]);
        assert_eq!(app.speaker_settings(&m.id()).upnp_stream_profile, Some(StreamProfile::Wav));
        end(session);
        probed.lock().unwrap().offered.clear();
        let session = app.start_upnp_manual(&m).unwrap();
        assert_eq!(offered_paths(&probed), ["/wav/stream.wav"]);
        end(session);
    }

    /// A renderer that lists `audio/wav`, takes every URI, and answers
    /// Play with what `play` gives for the stream path it holds (None:
    /// it plays); `set` likewise for SetAVTransportURI.
    fn renderer_answering_by_path(
        set: impl Fn(&str) -> Option<crate::fake_renderer::Reply> + Send + Sync + 'static,
        play: impl Fn(&str) -> Option<crate::fake_renderer::Reply> + Send + Sync + 'static,
    ) -> crate::fake_renderer::FakeRenderer {
        use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT, CONNECTION_MANAGER};
        let current = Mutex::new(String::new());
        FakeRenderer::start(move |req| match req.soap_action() {
            Some("GetProtocolInfo") => {
                Reply::soap_ok(CONNECTION_MANAGER, "GetProtocolInfo", &[("Source", ""), ("Sink", "http-get:*:audio/wav:*")])
            }
            Some("SetAVTransportURI") => {
                let path = url::Url::parse(&req.soap_arg("CurrentURI").unwrap()).unwrap().path().to_string();
                let answer = set(&path);
                if answer.is_none() {
                    *current.lock().unwrap() = path;
                }
                answer.unwrap_or_else(|| Reply::soap_ok(AV_TRANSPORT, "SetAVTransportURI", &[]))
            }
            Some("Play") => play(&current.lock().unwrap()).unwrap_or_else(|| Reply::soap_ok(AV_TRANSPORT, "Play", &[])),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None if req.method == "GET" => Reply::ok(&renderer_description("Den Amp", &["ConnectionManager"])),
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:strict\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"),
        })
    }

    /// The stream paths a renderer was given, in order.
    fn given_paths(fake: &crate::fake_renderer::FakeRenderer) -> Vec<String> {
        fake.requests()
            .iter()
            .filter(|r| r.soap_action() == Some("SetAVTransportURI"))
            .map(|r| url::Url::parse(&r.soap_arg("CurrentURI").unwrap()).unwrap().path().to_string())
            .collect()
    }

    #[test]
    fn a_refusal_about_the_transports_state_ends_the_connect() {
        use crate::fake_renderer::Reply;
        for code in [701, 705, 715, 718] {
            let fake = renderer_answering_by_path(|_| None, move |_| Some(Reply::soap_fault(code, "Not now")));
            let app = serving_app();
            let Err(msg) = app.start_upnp_manual(&manual_upnp(&fake)) else { panic!("{code}: connected") };
            assert_eq!(given_paths(&fake), ["/stream.raw"], "{code}");
            assert!(!fake.soap_actions().iter().any(|a| a == "GetProtocolInfo"), "{code}");
            assert!(msg.starts_with("Den Amp isn't ready to take the stream. Try again in a moment."), "{code}: {msg}");
            assert_eq!(app.speaker_settings(&manual_upnp(&fake).id()).upnp_stream_profile, None);
        }
    }

    #[test]
    fn a_refusal_naming_the_content_moves_on_and_what_plays_is_remembered() {
        use crate::fake_renderer::Reply;
        let fake = renderer_answering_by_path(|_| None, |path| (path == "/stream.raw").then(|| Reply::soap_fault(704, "Format not supported")));
        let app = serving_app();
        let m = manual_upnp(&fake);
        let session = app.start_upnp_manual(&m).expect("the second offer plays");
        assert_eq!(given_paths(&fake), ["/stream.raw", "/wav/stream.wav"]);
        assert_eq!(app.speaker_settings(&m.id()).upnp_stream_profile, Some(StreamProfile::Wav));
        end(session);
    }

    #[test]
    fn after_a_generic_refusal_what_plays_serves_this_session_only() {
        use crate::fake_renderer::Reply;
        for refusal in [Reply::status(500, "Internal Server Error", &[], ""), Reply::soap_fault(501, "Action Failed")] {
            let fake = renderer_answering_by_path(|_| None, move |path| (path == "/stream.raw").then(|| refusal.clone()));
            let app = serving_app();
            let m = manual_upnp(&fake);
            let session = app.start_upnp_manual(&m).expect("the second offer plays");
            assert_eq!(given_paths(&fake), ["/stream.raw", "/wav/stream.wav"]);
            let ActiveSession::Upnp(s) = &session.0 else { unreachable!() };
            assert_eq!(s.profile, StreamProfile::Wav);
            assert_eq!(app.speaker_settings(&m.id()), SpeakerSettings::default(), "nothing saved");
            end(session);
        }
    }

    #[test]
    fn the_original_stream_is_never_stored_and_a_refused_memory_is_cleared() {
        let fake = renderer_answering_by_path(|_| None, |_| None);
        let app = serving_app();
        let m = manual_upnp(&fake);
        // Plays at once: nothing to write.
        let session = app.start_upnp_manual(&m).unwrap();
        end(session);
        assert!(!app.user_config.lock().unwrap().speaker_settings.contains_key(&m.id()));

        // Remembered, then refused: the original stream plays, and the
        // memory goes.
        use crate::fake_renderer::Reply;
        let fake = renderer_answering_by_path(|path| (path == "/wav/stream.wav").then(|| Reply::soap_fault(714, "Illegal MIME-type")), |_| None);
        let m = manual_upnp(&fake);
        app.set_speaker_settings(&m.id(), SpeakerSettings { upnp_stream_profile: Some(StreamProfile::Wav), ..Default::default() });
        let session = app.start_upnp_manual(&m).unwrap();
        assert_eq!(given_paths(&fake), ["/wav/stream.wav", "/stream.raw"]);
        assert_eq!(app.speaker_settings(&m.id()).upnp_stream_profile, None);
        end(session);
    }

    #[test]
    fn a_refused_play_moves_on_to_the_next_profile() {
        use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT};
        let path = Mutex::new(String::new());
        let fake = FakeRenderer::start(move |req| match req.soap_action() {
            Some("SetAVTransportURI") => {
                let uri = req.soap_arg("CurrentURI").unwrap();
                *path.lock().unwrap() = url::Url::parse(&uri).unwrap().path().to_owned();
                Reply::soap_ok(AV_TRANSPORT, "SetAVTransportURI", &[])
            }
            Some("Play") if path.lock().unwrap().as_str() != "/wav/stream.wav" => Reply::soap_fault(704, "Playing failed"),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None if req.method == "GET" => Reply::ok(&renderer_description("Den Amp", &[])),
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:strict\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"),
        });
        let app = serving_app();
        let session = app.start_upnp_manual(&manual_upnp(&fake)).expect("the second profile plays");
        assert_eq!(fake.soap_actions(), ["Stop", "SetAVTransportURI", "Play", "Stop", "SetAVTransportURI", "Play"]);
        end(session);
    }

    #[test]
    fn a_slow_speaker_holds_up_neither_the_window_nor_the_newest_level() {
        let app = test_app();
        let (url, got, release) = slow_soap_speaker();
        bind(&app, upnp_session(&url));
        let wait = Duration::from_secs(5);

        app.send_to_speaker(SpeakerCommand::Volume(31));
        assert_eq!(got.recv_timeout(wait), Ok(Soap::Volume(31)));
        // The speaker is sitting on that request. The window's per-repaint
        // session reads must not wait for it, and the drag goes on.
        assert!(app.session.try_lock().is_ok(), "session lock held across the speaker round trip");
        assert!(app.selected_speaker().is_some());
        for level in 32..=50 {
            app.send_to_speaker(SpeakerCommand::Volume(level));
        }
        release.send(()).unwrap();
        // Next comes the newest level, not 32, 33, …
        assert_eq!(got.recv_timeout(wait), Ok(Soap::Volume(50)));
        release.send(()).unwrap();
        assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn the_window_slider_sets_the_speaker_and_the_windows_slider() {
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        let (url, got, release) = slow_soap_speaker();
        bind(&app, upnp_session(&url));
        app.set_speaker_volume(64);
        assert_eq!(app.current_volume(), Some(64));
        assert_eq!(*pushed.lock().unwrap(), vec![(sonos_to_millibels(64), false)]);
        // Windows reports the level straight back: not a new change.
        assert_eq!(app.vsync.driver_changed(64), None);
        assert_eq!(got.recv_timeout(Duration::from_secs(5)), Ok(Soap::Volume(64)));
        release.send(()).unwrap();
        // The same level again still goes to the speaker, not to Windows.
        app.set_speaker_volume(64);
        assert_eq!(got.recv_timeout(Duration::from_secs(5)), Ok(Soap::Volume(64)));
        release.send(()).unwrap();
        assert_eq!(pushed.lock().unwrap().len(), 1);
    }

    /// Records what is pushed to the Windows slider.
    fn record_windows_pushes(app: &App) -> Arc<Mutex<Vec<(i32, bool)>>> {
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let p = pushed.clone();
        app.set_windows_volume_push(move |mb, muted| {
            p.lock().unwrap().push((mb, muted));
            Ok(())
        });
        pushed
    }

    #[test]
    fn levels_queued_for_one_speaker_never_reach_the_next() {
        let app = test_app();
        let (url_a, got_a, release_a) = slow_soap_speaker();
        let (url_b, got_b, release_b) = slow_soap_speaker();
        let wait = Duration::from_secs(5);
        bind(&app, upnp_session(&url_a));
        app.send_to_speaker(SpeakerCommand::Volume(22));
        assert_eq!(got_a.recv_timeout(wait), Ok(Soap::Volume(22)));
        // A is slow; the user turns it up, hears nothing, and switches.
        app.send_to_speaker(SpeakerCommand::Volume(70));
        app.send_to_speaker(SpeakerCommand::Mute(true));
        bind(&app, upnp_session(&url_b));
        release_a.send(()).unwrap();
        assert!(got_a.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(got_b.recv_timeout(Duration::from_millis(300)).is_err());
        // Changes made after the switch go to B.
        app.send_to_speaker(SpeakerCommand::Volume(40));
        assert_eq!(got_b.recv_timeout(wait), Ok(Soap::Volume(40)));
        release_b.send(()).unwrap();
    }

    #[test]
    fn an_accepted_mute_leaves_the_samples_alone_so_an_unmute_is_heard_at_once() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|req| Reply::soap_ok(
            "urn:schemas-upnp-org:service:RenderingControl:1", req.soap_action().unwrap(), &[]));
        let url = fake.url("/Control");
        for control in [VolumeControl::Upnp(Some(url.clone()), Default::default()),
            VolumeControl::UpnpGroup(url.clone(), Default::default())] {
            for muted in [true, false] {
                control.set_mute(muted).unwrap();
                let mut pcm = [30_000, -30_000];
                control.samples().apply(&mut pcm);
                assert_eq!(pcm, [30_000, -30_000]);
            }
        }
        assert_eq!(fake.soap_actions(), ["SetMute", "SetMute", "SetGroupMute", "SetGroupMute"]);
    }

    #[test]
    fn a_rejected_mute_keeps_the_outgoing_speaker_audio_silent() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let (sent, received) = crossbeam_channel::unbounded();
        let fake = FakeRenderer::start(move |req| {
            let action = req.soap_action().unwrap();
            sent.send(action.to_owned()).unwrap();
            if action == "SetMute" { Reply::soap_fault(501, "Mute refused") }
            else { Reply::soap_ok("urn:schemas-upnp-org:service:RenderingControl:1", action, &[]) }
        });
        let app = test_app();
        bind(&app, upnp_session(&fake.url("/RenderingControl/Control")));
        let wait = Duration::from_secs(5);
        app.set_speaker_muted(true);
        assert_eq!(received.recv_timeout(wait).unwrap(), "SetMute");
        // The same worker can send another level only after handling the rejection.
        app.send_to_speaker(SpeakerCommand::Volume(32));
        assert_eq!(received.recv_timeout(wait).unwrap(), "SetVolume");
        app.speaker_reported_level(None, Some(false));
        assert!(app.vsync.is_muted());
        let mut pcm = [12_000, -12_000];
        app.session.lock().unwrap().as_ref().unwrap().volume_control().unwrap().samples().apply(&mut pcm);
        assert_eq!(pcm, [0, 0]);
    }

    /// That a speaker is not muted any more is the speaker's to say, as that
    /// it is muted. One that took the mute itself and then refuses the unmute
    /// is still muted: the app says so again, in the window and on Windows'
    /// slider. One that never took the mute was silenced here only: the
    /// unmute is heard, and stands.
    #[test]
    fn a_refused_unmute_leaves_the_app_muted_where_the_speaker_took_the_mute() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let wait = Duration::from_secs(5);
        for takes_the_mute in [true, false] {
            let (sent, received) = crossbeam_channel::unbounded();
            let fake = FakeRenderer::start(move |req| {
                let action = req.soap_action().unwrap().to_owned();
                let refused = action == "SetMute" && (!takes_the_mute || req.soap_arg("DesiredMute").as_deref() == Some("0"));
                sent.send(action.clone()).unwrap();
                if refused { Reply::soap_fault(501, "Refused") }
                else { Reply::soap_ok("urn:schemas-upnp-org:service:RenderingControl:1", &action, &[]) }
            });
            let app = test_app();
            let pushed = record_windows_pushes(&app);
            bind(&app, upnp_session(&fake.url("/RenderingControl/Control")));
            app.set_speaker_volume(30);
            assert_eq!(received.recv_timeout(wait).unwrap(), "SetVolume");
            app.set_speaker_muted(true);
            assert_eq!(received.recv_timeout(wait).unwrap(), "SetMute");
            app.set_speaker_muted(false);
            assert_eq!(received.recv_timeout(wait).unwrap(), "SetMute");
            // The same worker sends another level only after it has handled the refusal.
            app.send_to_speaker(SpeakerCommand::Volume(32));
            assert_eq!(received.recv_timeout(wait).unwrap(), "SetVolume");
            assert_eq!(app.vsync.is_muted(), takes_the_mute, "the speaker took the mute: {takes_the_mute}");
            assert_eq!(pushed.lock().unwrap().last().map(|(_, muted)| *muted), Some(takes_the_mute), "Windows’ slider");
            // Nothing is silenced here either way: a speaker that is muted is silent itself.
            let mut pcm = [12_000, -12_000];
            app.session.lock().unwrap().as_ref().unwrap().volume_control().unwrap().samples().apply(&mut pcm);
            assert_eq!(pcm, [12_000, -12_000]);
        }
    }

    #[test]
    fn moving_the_window_slider_unmutes() {
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        let (url, got, release) = slow_soap_speaker();
        bind(&app, upnp_session(&url));
        app.vsync.note_muted(true);
        app.set_speaker_volume(30);
        assert!(!app.vsync.is_muted());
        assert_eq!(*pushed.lock().unwrap(), vec![(sonos_to_millibels(30), false)]);
        let wait = Duration::from_secs(5);
        assert_eq!(got.recv_timeout(wait), Ok(Soap::Volume(30)));
        release.send(()).unwrap();
        assert_eq!(got.recv_timeout(wait), Ok(Soap::Mute(false)));
        release.send(()).unwrap();
    }

    #[test]
    fn the_window_slider_does_nothing_without_a_speaker() {
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        app.set_speaker_volume(30);
        assert_eq!(app.current_volume(), None);
        assert!(pushed.lock().unwrap().is_empty());
    }

    #[test]
    fn a_new_speakers_level_moves_the_windows_slider() {
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        let (url, _got, _release) = slow_soap_speaker();
        app.vsync.driver_changed(50);
        let number = {
            let mut guard = app.session.lock().unwrap();
            app.bind_session(&mut guard, upnp_session(&url), None)
        };
        app.speaker_level_on_connect(number, 20);
        assert_eq!(app.current_volume(), Some(20));
        assert_eq!(*pushed.lock().unwrap(), vec![(sonos_to_millibels(20), false)]);
        // A level read from a speaker no longer bound is ignored.
        bind(&app, upnp_session(&url));
        app.speaker_level_on_connect(number, 35);
        assert_eq!(app.current_volume(), Some(20));
        assert_eq!(pushed.lock().unwrap().len(), 1);
    }

    /// The connect step of `select_speaker_opts` for `session`: bind it
    /// and show the level it reports as it starts, if any.
    fn connect_with_level(app: &App, session: ActiveSession) {
        let level = session.level_on_connect();
        let listeners = app.push_listeners(&session);
        let number = {
            let mut guard = app.session.lock().unwrap();
            app.bind_session(&mut guard, session, listeners)
        };
        if let Some(level) = level {
            app.speaker_level_on_connect(number, level);
        }
    }

    #[test]
    fn a_sendspin_player_without_a_level_leaves_the_sliders_alone() {
        use crate::sendspin::server::test_player;
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        app.vsync.driver_changed(50);
        // It takes the volume command but never says where it is.
        let (session, player) = test_player::connect(&["volume", "mute"], None);
        connect_with_level(&app, ActiveSession::Sendspin(session));
        assert_eq!(app.current_volume(), Some(50));
        assert!(pushed.lock().unwrap().is_empty());
        // A level it reports later is its level from then on.
        player.report(serde_json::json!({"volume": 40}));
        let reported = || match app.session.lock().unwrap().as_ref() {
            Some(ActiveSession::Sendspin(s)) => s.volume(),
            _ => None,
        };
        assert!(test_player::eventually(|| reported() == Some(40)));
    }

    #[test]
    fn a_sendspin_players_reported_level_moves_the_sliders() {
        use crate::sendspin::server::test_player;
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        app.vsync.driver_changed(50);
        let (session, _player) = test_player::connect(&["volume"], Some(30));
        connect_with_level(&app, ActiveSession::Sendspin(session));
        assert_eq!(app.current_volume(), Some(30));
        assert_eq!(*pushed.lock().unwrap(), vec![(sonos_to_millibels(30), false)]);
    }

    #[test]
    fn where_the_speaker_settles_reaches_the_windows_slider() {
        let app = test_app();
        let pushed = record_windows_pushes(&app);
        let (url, got, release) = slow_soap_speaker();
        bind(&app, upnp_session(&url));
        let wait = Duration::from_secs(5);
        for level in [30, 60] {
            assert_eq!(app.vsync.driver_changed(level), Some(level));
            app.send_to_speaker(SpeakerCommand::Volume(level));
            assert_eq!(got.recv_timeout(wait), Ok(Soap::Volume(level)));
            release.send(()).unwrap();
        }
        // The speaker's last word names 30: it stopped there.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(app.vsync.sonos_changed(30), None);
        let deadline = Instant::now() + wait;
        while pushed.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*pushed.lock().unwrap(), vec![(sonos_to_millibels(30), false)]);
        assert_eq!(app.current_volume(), Some(30));
    }

    #[test]
    fn always_allow_admits_another_device_while_a_speaker_plays() {
        let app = test_app();
        let _speaker = app.grant_session("room", vec![]);
        app.stream_gate.set_mode(ListeningMode::AlwaysAllow);
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Ok(()));
        assert!(app.current_error().is_none());
    }

    #[test]
    fn this_pc_refuses_last_speaker_group_allowed_and_unknown_before_and_after_restart_in_every_mode() {
        for mode in [ListeningMode::TellMe, ListeningMode::AlwaysAllow, ListeningMode::AlwaysBlock] {
            let app = App::for_tests();
            app.set_listening_mode(mode);
            let addresses = ["192.0.2.20", "192.0.2.21", "192.0.2.30", "192.0.2.99"].map(ip);
            let [speaker, room, allowed, _] = addresses;
            let grant = app.grant_session("kitchen", vec![speaker, room]);
            app.allow_for("kitchen", allowed, None);
            assert!(addresses[..3].iter().all(|ip| app.check_stream_client(*ip).is_ok()));
            drop(grant);
            let cfg = app.user_config.lock().unwrap().clone();
            let restart = App::with_settings(App::test_config(), cfg, None, None);
            for pc in [app, restart] {
                assert!(pc.check_stream_client(ip("127.0.0.1")).is_ok());
                for address in addresses {
                    assert_eq!(pc.check_stream_client(address), Err(Refusal::NotGranted));
                    assert!(!pc.stream_gate.snapshot().allows(address));
                }
                assert_eq!(pc.listening_requests().len(), 4);
                assert!(pc.listening_connection().is_none());
            }
        }
    }

    #[test]
    fn the_list_of_refused_devices_has_an_end() {
        let app = test_app();
        let _speaker = app.grant_session("room", vec![]);
        for n in 0..(REFUSALS_KEPT as u32 + 20) {
            let asker = IpAddr::from([10, 9, (n / 250) as u8, (n % 250) as u8 + 1]);
            assert_eq!(app.check_stream_client(asker), Err(Refusal::NotGranted));
        }
        let rows = app.listening_requests();
        assert_eq!(rows.len(), REFUSALS_KEPT);
        // The ones that asked first are the ones listed.
        assert_eq!(rows[0].address, Peer::from(IpAddr::from([10, 9, 0, 1])));
    }

    #[test]
    fn a_device_that_asked_on_this_pc_is_visible_and_revocable_until_close() {
        let app = test_app();
        let peer = ip("192.0.2.70");
        app.streaming_enabled.store(false, Ordering::Release);
        assert!(app.check_stream_client(peer).is_err());
        let row = app.listening_requests().pop().unwrap();
        assert!(row.speaker.is_none() && app.allow_refused(&row, true));
        assert!(!app.allowed_for("").is_empty());
        assert!(!app.is_speaker_peer(peer));
        assert!(app.check_stream_client(peer).is_err());
        app.streaming_enabled.store(true, Ordering::Release);
        let one = app.grant_session("one", vec![]);
        assert!(app.check_stream_client(peer).is_ok());
        drop(one);
        let _two = app.grant_session("two", vec![]);
        assert!(app.check_stream_client(peer).is_ok());
        app.stop_allowing("", peer);
        assert!(app.check_stream_client(peer).is_err());
        assert!(app.allowed_for("").is_empty());
    }

    #[test]
    fn a_probe_is_attributed_to_the_connection_in_its_stream_uri() {
        let app = test_app();
        let old = app.grant_session("office", vec![ip("192.0.2.8")]);
        let kitchen = app.grant_session("kitchen", vec![ip("192.0.2.9")]);
        for (address, token) in [("192.0.2.11", Some(kitchen.id())), ("192.0.2.10", None)] {
            assert!(app.check_listening_peer(ip(address).into(), token).is_err());
        }
        let rows = app.listening_requests();
        assert_eq!((rows[0].speaker.as_deref(), rows[0].session), (Some("kitchen"), kitchen.id()));
        // One that named no connection while two were live can't be put
        // beside either, and isn't offered the sound beside every speaker
        // as one that asked while none played.
        assert_eq!(rows.len(), 1);
        drop((old, kitchen));
    }

    #[test]
    fn allowances_check_identity_after_restart_and_report_failed_revocation() {
        let dir = std::env::temp_dir().join(format!("sts-allow-reload-{}", std::process::id()));
        let folder = dir.join("settings");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("config.json");
        let found = DiscoveryState::new();
        let peer = ip("192.0.2.11");
        let device = |id, addr| Renderer::sonos_for_tests(id, "Sub", addr);
        found.replace(vec![device("uuid:sub", "192.0.2.11")]);
        let start = |config| App::with_settings(App::test_config(), config, Some(found.clone()), None);
        let app = start(UserConfig::at_path(path.clone()));
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        app.allow_for("kitchen", peer, Some("Sub".into()));
        drop(app);
        let app = start(UserConfig::load_at_path(path.clone()));
        let _speaker = app.grant_session("kitchen", vec![]);
        assert!(app.check_stream_client(peer).is_ok());
        found.replace(vec![device("uuid:guest", "192.0.2.11"), device("uuid:sub", "192.0.2.12")]);
        assert!(app.check_open_stream(peer).is_err());
        assert!(app.check_stream_client(ip("192.0.2.12")).is_err());
        assert_eq!(app.listening_requests()[0].address, ip("192.0.2.12").into());
        found.replace(vec![device("uuid:sub", "192.0.2.11")]);
        assert!(app.check_stream_client(peer).is_ok());
        std::fs::rename(&folder, dir.join("backup")).unwrap();
        std::fs::write(&folder, b"occupied").unwrap();
        app.stop_allowing("kitchen", peer);
        assert!(app.check_stream_client(peer).is_err());
        assert!(app.unsaved_revocations.lock().unwrap().contains_key(&("kitchen".into(), peer.into())));
        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(dir.join("backup"), &folder).unwrap();
        assert!(UserConfig::load_at_path(path.clone()).allowed_devices.contains_key("kitchen"));
        app.stop_allowing("kitchen", peer);
        assert!(app.unsaved_revocations.lock().unwrap().is_empty());
        let restarted = start(UserConfig::load_at_path(path));
        let _again = restarted.grant_session("kitchen", vec![]);
        assert!(restarted.check_stream_client(peer).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn allowing_an_unidentified_replacement_retires_the_old_saved_permission() {
        let dir = std::env::temp_dir().join(format!("sts-replaced-listener-{}", std::process::id()));
        let path = dir.join("config.json");
        let discovery = DiscoveryState::new();
        let sub = Renderer::sonos_for_tests("uuid:sub", "Sub", "192.0.2.11");
        discovery.replace(vec![sub.clone()]);
        let app = App::with_settings(App::test_config(), UserConfig::at_path(path.clone()), Some(discovery.clone()), None);
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        app.allow_for("kitchen", sub.ip, Some("Sub".into()));
        discovery.replace(vec![]);
        app.allow_for("kitchen", sub.ip, None);
        assert_eq!(app.allowances()[0].2, crate::user_config::ListeningScope::UntilClose);
        discovery.replace(vec![sub.clone()]);
        let restarted = App::with_settings(App::test_config(), UserConfig::load_at_path(path), Some(discovery), None);
        let _grant = restarted.grant_session("kitchen", vec![]);
        assert!(restarted.check_stream_client(sub.ip).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opening_and_cancelling_during_a_speakers_neighbour_lookup() {
        use crate::airplay::{discovery::RAOP_SERVICE, fake_raop::{Answer, FakeRaop}};
        use crate::model::{command::Open, Command, Place, Port, SpeakerId, Surface};
        use crate::user_config::{AllowedDevice, DeviceIdentity};

        // Hold the same OS call used to identify a remembered listener on Windows.
        // The original bind path did this after RECORD. A cancelled lookup
        // must let the UI act and must leave the receiver silent.
        static LOOKUP: std::sync::OnceLock<(crossbeam_channel::Sender<()>, crossbeam_channel::Receiver<()>)> = std::sync::OnceLock::new();
        let (at_lookup, reached) = crossbeam_channel::unbounded();
        let (resume, wait) = crossbeam_channel::unbounded();
        LOOKUP.set((at_lookup, wait)).unwrap();
        for from in [Surface::Tray, Surface::Panel] {
            let speaker = FakeRaop::start(|_| Answer::Normal);
            let lan = crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
            let discovery = Arc::new(AirPlayDiscoveryState::with_lan(lan.with_fakes_on_loopback()));
            let txt = &[("et", "0,1"), ("cn", "0,1")][..];
            discovery.ingest_for_tests(RAOP_SERVICE, &mdns_sd::ServiceInfo::new(
                RAOP_SERVICE, "B8E93735AC11@Kitchen", "k.local.", "127.0.0.1", speaker.port(), txt).unwrap());
            let mut settings = UserConfig::in_memory();
            settings.allowed_devices.insert(KITCHEN.into(), vec![AllowedDevice { address: ip("192.0.2.77").into(),
                name: None, identity: DeviceIdentity { hardware: Some("020000000077".into()), ..Default::default() } }]);
            let app = App::with_neighbour(AppConfig { advertise_ip: None, ..App::test_config() }, settings, None, Some(discovery), |_| {
                let (at, wait) = LOOKUP.get().unwrap();
                at.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(8));
                Some("020000000077".into())
            });
            let engine = crate::engine::Engine::start(app.clone(), crate::platform::fake::FakePlatform::new().platform()).unwrap();
            let (opened, pages) = crossbeam_channel::unbounded();
            engine.on_open(Box::new(move |page| { opened.send(page).unwrap(); }));
            let pick = Command::Switch { place: Place::Speaker(SpeakerId::new(KITCHEN)), way: None };
            engine.send(from, pick);
            reached.recv_timeout(Duration::from_secs(8)).expect("connection reached listener verification");
            engine.send(from, Command::Open(Open::Panel));
            let open = pages.recv_timeout(Duration::from_secs(1));
            let cancel = engine.send(from, Command::CancelSwitch).wait(Duration::from_secs(1));
            let connecting = app.connecting_to();
            resume.send(()).unwrap();
            assert_eq!(open, Ok(Open::Panel), "{from:?}: Open waited for the neighbour lookup");
            assert!(cancel.unwrap().snapshot.scene.situation.picking.is_none());
            assert_eq!(connecting, None, "Settings still shows the cancelled worker");
            engine.quit();
            assert!(!app.is_speaker_bound());
            assert!(speaker.requests().iter().all(|r| r.method != "RECORD"));
        }
    }

    #[test]
    fn a_changed_hardware_address_needs_a_new_allow() {
        static OTHER: AtomicBool = AtomicBool::new(false);
        let app = App::with_neighbour(App::test_config(), UserConfig::in_memory(), None, None, |_| {
            Some(if OTHER.load(Ordering::Acquire) { "060504030201" } else { "010203040506" }.into())
        });
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        let sub = ip("192.0.2.10");
        let _speaker = app.grant_session("room", vec![]);
        app.allow_for("room", sub, None);
        assert!(app.check_stream_client(sub).is_ok());
        OTHER.store(true, Ordering::Release);
        assert!(app.check_stream_client(sub).is_err());
        assert!(app.allowed_for("room").is_empty());
        assert_eq!(app.allowances()[0].2, crate::user_config::ListeningScope::AwaitingIdentity);
    }

    #[test]
    fn a_remembered_device_is_let_in_again_only_once_it_is_seen_at_its_address() {
        use crate::user_config::ListeningScope;
        let dir = std::env::temp_dir().join(format!("sts-next-holder-{}", std::process::id()));
        let path = dir.join("config.json");
        let found = DiscoveryState::new();
        let sub = ip("192.0.2.11");
        let seen = || vec![Renderer::sonos_for_tests("uuid:sub", "Sub", "192.0.2.11")];
        found.replace(seen());
        let start = |config| App::with_settings(App::test_config(), config, Some(found.clone()), None);
        let app = start(UserConfig::at_path(path.clone()));
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        app.allow_for("kitchen", sub, Some("Sub".into()));
        assert!(app.user_config.lock().unwrap().allowed_devices.contains_key("kitchen"));
        drop(app);
        // While the app was closed, the address went to a device that
        // discovery has no ID for.
        found.replace(vec![]);
        let app = start(UserConfig::load_at_path(path));
        let _speaker = app.grant_session("kitchen", vec![]);
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        assert_eq!(app.allowances()[0].2, ListeningScope::AwaitingIdentity);
        assert!(app.allowed_for("kitchen").is_empty());
        // Seen there again: let in.
        found.replace(seen());
        assert_eq!(app.check_stream_client(sub), Ok(()));
        assert_eq!(app.allowances()[0].2, ListeningScope::Remembered);
        // Out of the search's sight a moment: the stream it has open goes
        // on, a new request waits until it is seen again.
        found.replace(vec![]);
        assert_eq!(app.check_open_stream(sub), Ok(()));
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_room_that_leaves_keeps_its_open_stream_and_can_fetch_until_the_speaker_stops() {
        let app = test_app();
        app.stream_gate.set_mode(ListeningMode::AlwaysBlock);
        let at = |n: u8| IpAddr::from([192, 168, 1, n]);
        let ActiveSession::Upnp(mut s) = upnp_session("") else { unreachable!() };
        s.renderer.udn = Some("uuid:RINCON_K".into());
        (s.renderer.ip, s.renderer.host_addrs) = (at(21), vec![at(21)]);
        s.renderer.zone_name = Some("Kitchen".into());
        s.renderer.group_members = vec!["Dining Room".into()];
        s.renderer.group_member_ids = vec!["uuid:RINCON_D".into()];
        s.renderer.confirmed_members = vec![(at(22), "uuid:RINCON_D".into())];
        s.renderer.group_member_addrs = vec![at(22)];
        s.stream_grant = Some(app.grant_session("uuid:RINCON_K", s.renderer.stream_peers()));
        bind(&app, ActiveSession::Upnp(s));
        let may_fetch = |n: u8| app.stream_gate.check(at(n)).is_ok();
        assert!(may_fetch(21) && may_fetch(22));
        let member = |uuid: &str, name: &str, n: u8| {
            format!(r#"<ZoneGroupMember UUID="{uuid}" ZoneName="{name}" Location="http://192.168.1.{n}:1400/xml/device_description.xml"/>"#)
        };
        let (kitchen, dining) = (member("RINCON_K", "Kitchen", 21), member("RINCON_D", "Dining Room", 22));
        let together = format!(r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_K" ID="RINCON_K:1">{kitchen}{dining}</ZoneGroup></ZoneGroups>"#);
        let apart = format!(r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_K" ID="RINCON_K:2">{kitchen}</ZoneGroup><ZoneGroup Coordinator="RINCON_D" ID="RINCON_D:1">{dining}</ZoneGroup></ZoneGroups>"#);
        app.follow_playing_group(app.session_number(), &crate::sonos::parse_zone_group_state(&together));
        assert!(may_fetch(22), "still in the group");
        let listening = app.hub.subscribe_from(at(22));
        app.follow_playing_group(app.session_number(), &crate::sonos::parse_zone_group_state(&apart));
        assert!(may_fetch(22), "Dining Room left the group but can fetch again");
        assert!(may_fetch(21));
        publish(&app);
        assert!(listening.try_recv().is_ok());
        app.session.lock().unwrap().take();
        app.prune_stream_clients();
        assert_cut(&listening, "the speaker stopped");
        assert!(!may_fetch(21) && !may_fetch(22));
    }

    /// Allowing a device grants it what the line said: until this app
    /// closes, or whenever its speaker plays. Identified in between, the
    /// line is offered again, as it reads now.
    #[test]
    fn allowing_lasts_as_long_as_the_line_said_and_a_changed_line_is_offered_again() {
        let found = DiscoveryState::new();
        let app = App::with_settings(App::test_config(), UserConfig::in_memory(), Some(found.clone()), None);
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        let kitchen = app.grant_session("kitchen", vec![ip("192.0.2.9")]);
        let (sub, guest) = (ip("192.0.2.11"), ip("192.0.2.12"));
        for device in [sub, guest] {
            assert!(app.check_listening_peer(device.into(), Some(kitchen.id())).is_err());
        }
        let row = |a: IpAddr| app.listening_requests().into_iter().find(|r| r.address == a.into()).unwrap();
        assert!(!row(sub).identity.known(), "offered until this app closes");
        // Discovery identifies it before the click.
        found.replace(vec![Renderer::sonos_for_tests("uuid:sub", "Sub", "192.0.2.11")]);
        assert!(!app.allow_refused(&row(sub), true), "the line would say something else now");
        assert!(row(sub).identity.known(), "offered again as it reads now: whenever Kitchen plays");
        {
            let uc = app.user_config.lock().unwrap();
            assert!(uc.allowed_devices.is_empty() && uc.temporary_devices.is_empty());
        }
        assert!(app.check_stream_client(sub).is_err());
        assert!(app.allow_refused(&row(sub), false));
        assert!(app.user_config.lock().unwrap().allowed_devices["kitchen"].iter().any(|d| d.address == sub.into()));
        // Unchanged: until this app closes, as it said, and kept nowhere.
        assert!(app.allow_refused(&row(guest), true));
        let uc = app.user_config.lock().unwrap();
        assert!(uc.temporary_devices["kitchen"].iter().any(|d| d.address == guest.into()));
        assert!(!uc.allowed_devices["kitchen"].iter().any(|d| d.address == guest.into()));
        drop(uc);
        assert!(app.check_stream_client(guest).is_ok());
        drop(kitchen);
    }

    #[test]
    fn a_request_for_an_ended_connection_is_put_beside_its_speaker_not_beside_every_one() {
        let app = test_app();
        let den = app.grant_session("den", vec![ip("192.0.2.8")]);
        let den_id = den.id();
        drop(den);
        let kitchen = app.grant_session("kitchen", vec![ip("192.0.2.9")]);
        assert!(app.check_listening_peer(ip("192.0.2.11").into(), Some(den_id)).is_err());
        assert!(app.check_listening_peer(ip("192.0.2.12").into(), Some(9_999)).is_err());
        let rows = app.listening_requests();
        assert_eq!(rows.len(), 1, "an address no connection gave is offered nothing");
        assert_eq!((rows[0].speaker.as_deref(), rows[0].session), (Some("den"), den_id));
        // Allowed from its line: beside Den, not beside whatever plays.
        assert!(app.allow_refused(&rows[0], true));
        assert!(app.check_stream_client(ip("192.0.2.11")).is_err(), "Kitchen plays");
        drop(kitchen);
        let _den = app.grant_session("den", vec![]);
        assert!(app.check_stream_client(ip("192.0.2.11")).is_ok());
    }

    #[test]
    fn a_device_allowed_by_one_way_to_a_speaker_gets_the_sound_by_the_other() {
        use mdns_sd::ServiceInfo;
        let upnp = DiscoveryState::new();
        upnp.replace(vec![Renderer::sonos_for_tests("uuid:RINCON_K", "Kitchen", "192.168.1.65")]);
        let airplay = AirPlayDiscoveryState::with_lan(crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]));
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", "0,1"), ("cn", "0,1")][..];
        airplay.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC11@Kitchen", "k.local.", "192.168.1.65", 5000, txt).unwrap());
        let app = App::with_neighbour(App::test_config(), UserConfig::in_memory(), Some(upnp), Some(Arc::new(airplay)), |_| Some("020000000077".into()));
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        let ways = crate::engine::facts::ways_of(&app, "uuid:RINCON_K");
        assert_eq!(ways.len(), 2, "Kitchen by Sonos and by AirPlay: {ways:?}");
        assert_eq!(crate::engine::facts::ways_of(&app, &ways[1]), [ways[1].clone(), ways[0].clone()]);
        let device = ip("192.168.1.77");
        // Allowed while Kitchen played by Sonos, as Settings lists it under Kitchen.
        app.allow_for("uuid:RINCON_K", device, None);
        // Kitchen plays by AirPlay now.
        let airplay_session = app.grant_session(&ways[1], vec![ip("192.168.1.65")]);
        assert_eq!(app.check_stream_client(device), Ok(()));
        // Taken back under either id: refused at once.
        app.stop_allowing("uuid:RINCON_K", device);
        assert_eq!(app.check_stream_client(device), Err(Refusal::NotGranted));
        drop(airplay_session);
    }

    #[test]
    fn a_script_choosing_a_speaker_before_the_engine_runs_is_told_to_try_again() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|_| Reply::ok(""));
        let found = DiscoveryState::new();
        let r = Renderer { udn: Some("uuid:den".into()), ..sonos_on(&fake) };
        found.replace(vec![r.clone()]);
        let app = App::with_settings(App::test_config(), UserConfig::in_memory(), Some(found), None);
        let refused = app.switch_from_remote(&r.stable_id());
        assert!(matches!(&refused, Err(crate::http_server::Declined::Failed(why)) if why.contains("starting")), "{refused:?}");
        assert!(fake.requests().is_empty(), "nothing was sent to the speaker: {:?}", fake.requests().len());
        assert!(app.session.lock().unwrap().is_none());
    }

    #[test]
    fn a_volume_event_moves_windows_only_on_the_bound_sessions_own_subscription() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|req| match req.method.as_str() {
            "SUBSCRIBE" => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:kitchen-volume\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n".to_string()),
            _ => Reply::ok(""),
        });
        let app = test_app();
        let ActiveSession::Upnp(mut s) = upnp_session(&fake.url("/RenderingControl/Control")) else { unreachable!() };
        s.gena = GenaManager::new("http://127.0.0.1:1/gena".into());
        s.gena.subscribe(&fake.url("/RenderingControl/Event")).unwrap();
        bind(&app, ActiveSession::Upnp(s));
        let from: IpAddr = "127.0.0.1".parse().unwrap();
        let before = app.current_volume();
        crate::gena::delivering("uuid:an-earlier-speaker", from, || app.speaker_reported_level(Some(43), None));
        assert_eq!(app.current_volume(), before, "another session's event");
        crate::gena::delivering("uuid:kitchen-volume", from, || app.speaker_reported_level(Some(43), None));
        assert_eq!(app.current_volume(), Some(43));
    }

    #[test]
    fn disabling_scripts_with_unsaveable_settings_withdraws_live_access() {
        let mut cfg = UserConfig::unsaveable();
        cfg.scripts_enabled = true;
        cfg.scripts_key = Some(WebSecret::generate().unwrap().to_hex());
        let app = App::with_settings(App::test_config(), cfg, None, None);
        assert!(app.web_access.api_enabled());
        let _ = app.set_scripts_access(false, false);
        assert!(!app.web_access.api_enabled(), "the live scripts key is still enabled");
    }

    #[test]
    fn closing_access_that_cant_be_saved_is_kept_closed_and_offered_for_saving_again() {
        let dir = std::env::temp_dir().join(format!("sts-unsaved-closing-{}", std::process::id()));
        let folder = dir.join("settings");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("config.json");
        let mut cfg = UserConfig::at_path(path.clone());
        cfg.choose_listening_mode(ListeningMode::AlwaysAllow);
        cfg.phone_enabled = true;
        cfg.try_save().unwrap();
        let app = App::with_settings(App::test_config(), UserConfig::load_at_path(path.clone()), None, None);
        app.set_web_ui_enabled(true).unwrap();
        assert!(app.listening_mode() != ListeningMode::AlwaysBlock && app.is_web_ui_enabled());
        // The settings can't be written now.
        std::fs::rename(&folder, dir.join("aside")).unwrap();
        std::fs::write(&folder, b"occupied").unwrap();
        app.set_listening_mode(ListeningMode::AlwaysBlock);
        app.set_phone_enabled(false).unwrap();
        // Closed at once, saved or not.
        assert!((app.listening_mode() == ListeningMode::AlwaysBlock) && !app.is_web_ui_enabled());
        let pending = app.unsaved_closures();
        assert!(pending.contains(&Closing::AnyDevice) && pending.contains(&Closing::Phone), "{pending:?}");
        assert!(app.save_settings_again().is_err());
        assert_eq!(app.unsaved_closures(), pending, "still waiting");
        // Writable again: Save again writes it, and nothing waits.
        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(dir.join("aside"), &folder).unwrap();
        app.save_settings_again().unwrap();
        assert!(app.unsaved_closures().is_empty());
        let disk = UserConfig::load_at_path(path);
        assert!(disk.listening_mode() == ListeningMode::AlwaysBlock && !disk.phone_enabled, "the next start keeps them closed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn grant_lives_and_dies_with_its_holder() {
        let app = test_app();
        let grant = app.stream_gate.grant([ip("192.168.1.50")]);
        assert_eq!(app.check_stream_client(ip("192.168.1.50")), Ok(()));
        assert_eq!(app.check_stream_client(ip("::ffff:192.168.1.50")), Ok(()));
        assert_eq!(app.check_stream_client(ip("192.168.1.51")), Err(Refusal::NotGranted));
        drop(grant);
        assert_eq!(app.check_stream_client(ip("192.168.1.50")), Err(Refusal::NotGranted));
    }

    #[test]
    fn sendspin_discovery_pauses_with_the_discovery_adapter() {
        let app = test_app();
        {
            let mut uc = app.user_config.lock().unwrap();
            uc.sendspin.enabled = true;
            uc.discovery_adapter =
                Some(SavedAdapter { key: "{no-such-adapter}".into(), name: "USB LAN".into() });
        }
        app.sendspin.discovery_allowed.store(true, Ordering::SeqCst);
        // The chosen adapter is missing: discovery pauses, Sendspin's too.
        app.refresh_discovery_scope();
        assert_eq!(app.current_discovery_scope(), Resolved::Paused { name: "USB LAN".into() });
        {
            let browse = app.sendspin.browse.lock().unwrap();
            let ctl = browse.as_ref().expect("Sendspin discovery is on");
            assert_eq!(ctl.applied(), Some(discovery_net::MdnsScope::Paused));
            assert!(!ctl.is_running());
        }
        let found = app.sendspin.discovery.lock().unwrap().clone().expect("Sendspin discovery is on");
        assert!(found.renderers().is_empty());
        assert!(app.sendspin_speakers(None).is_empty());

        // Sendspin off: its discovery goes away entirely.
        app.user_config.lock().unwrap().sendspin.enabled = false;
        app.sync_sendspin_discovery();
        assert!(app.sendspin.discovery.lock().unwrap().is_none());
        assert!(app.sendspin.browse.lock().unwrap().is_none());
    }

    #[test]
    fn legacy_launch_preferences_cannot_move_the_sound() {
        use crate::sendspin_app::{LaunchSkip, SendspinLaunch, MA_OUTPUT_ID};
        let app = test_app();
        for id in ["sendspin:kitchen", MA_OUTPUT_ID] {
            for setting in [AutoConnect::Default, AutoConnect::Always, AutoConnect::Never] {
                let mut cfg = app.user_config.lock().unwrap();
                cfg.last_speaker_id = Some(id.into());
                cfg.auto_reconnect_on_launch = true;
                cfg.sendspin.enabled = true;
                cfg.speaker_settings.entry(id.into()).or_default().auto_connect = setting;
                drop(cfg);
                assert_eq!(app.sendspin_launch_plan(), Some(SendspinLaunch::Skip(LaunchSkip::ReconnectOff)));
            }
        }
    }

    #[test]
    fn music_assistant_is_listed_while_a_server_is_connected_or_it_is_the_output() {
        use crate::sendspin::source::SourceState;
        use crate::sendspin_app::MA_OUTPUT_ID;
        let app = test_app();
        // A server was paired before: that alone doesn't list it.
        app.user_config.lock().unwrap().sendspin.server_pairings.push(crate::sendspin::store::ServerPairing {
            server_id: "server".into(),
            psk: "00".into(),
            server_name: Some("Server".into()),
            last_used_unix: 0,
        });
        app.set_sendspin_source_enabled(true).unwrap();
        let listed = || app.speaker_view().speakers.iter().any(|s| s.id == MA_OUTPUT_ID);
        assert!(!listed(), "listed before a server connected");
        app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
        assert!(listed());
        // A server that only asks to pair isn't one that can play.
        app.set_sendspin_source_state(SourceState::NeedsPairing { server: "Server".into() });
        assert!(!listed());
        app.set_sendspin_source_state(SourceState::Waiting);
        assert!(!listed(), "listed after the server went away");
        // As the output in use it stays listed without a server.
        assert!(app.sendspin_speakers(Some(MA_OUTPUT_ID)).iter().any(|s| s.id == MA_OUTPUT_ID));
    }

    #[test]
    fn sendspin_speakers_are_listed_while_enabled() {
        use crate::sendspin::server::{SendspinDiscoveryState, SendspinRenderer};
        let app = test_app();
        let found = SendspinDiscoveryState::new();
        found.insert(SendspinRenderer {
            instance: "Kitchen".into(),
            friendly_name: "Kitchen".into(),
            ip: ip("192.168.1.40"),
            port: 8928,
            path: "/sendspin".into(),
        });
        *app.sendspin.discovery.lock().unwrap() = Some(found);
        let peer = ip("192.168.1.40");
        assert_eq!(app.device_identity(peer.into()).discovery_id.as_deref(), Some("sendspin:kitchen"));
        assert_eq!(app.speaker_name_at(peer).as_deref(), Some("Kitchen"));
        let listed = || app.speaker_view().speakers.iter().any(|s| s.id == "sendspin:kitchen");
        assert!(!listed(), "listed while Sendspin is off");
        app.user_config.lock().unwrap().sendspin.enabled = true;
        assert!(listed());
    }

    #[test]
    fn reported_search_refreshes_each_enabled_browser_even_without_ssdp() {
        for ssdp in [false, true] {
            for airplay in [false, true] {
                for sendspin in [false, true] {
                    let cfg = AppConfig { ssdp_iface: Some(std::net::Ipv4Addr::LOCALHOST), ..App::test_config() };
                    let app = App::with_settings(cfg, UserConfig::in_memory(), ssdp.then(DiscoveryState::new), airplay.then(AirPlayDiscoveryState::new));
                    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    for (enabled, slot, name) in [(airplay, &app.mdns, "AirPlay"), (sendspin, &app.sendspin.browse, "Sendspin")] {
                        if enabled {
                            let n = starts.clone();
                            let ctl = MdnsController::stub(name, move || { n.fetch_add(1, Ordering::SeqCst); Ok(()) }, || {});
                            ctl.apply(&Resolved::All).unwrap();
                            *slot.lock().unwrap() = Some(ctl);
                        }
                    }
                    app.user_config.lock().unwrap().sendspin.enabled = sendspin;
                    app.sendspin.discovery_allowed.store(sendspin, Ordering::SeqCst);
                    use crate::settings::{real::AppSettings, SettingsPort};
                    assert_eq!(AppSettings::new(app.clone()).speakers().networks.is_some(), ssdp || airplay || sendspin);
                    let enabled = starts.load(Ordering::SeqCst);
                    app.trigger_rescan();
                    let until = Instant::now() + Duration::from_secs(10);
                    while app.rescan_in_flight.load(Ordering::Acquire) && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // The sweep is pinned to the loopback address. Where that
                    // carries no multicast (Windows) it ends in an error,
                    // which still shows that it ran.
                    let error = app.search_status.lock().unwrap().error.clone();
                    let swept = app.last_rescan_finished_unix.load(Ordering::Acquire) > 0 || error.is_some();
                    assert_eq!(swept, ssdp, "the network sweep runs exactly when its search is on (error: {error:?})");
                    assert_eq!(starts.load(Ordering::SeqCst), 2 * enabled, "AirPlay={airplay}, Sendspin={sendspin}");
                }
            }
        }
    }

    #[test]
    fn failed_airplay_discovery_is_retried_until_it_starts() {
        let app = test_app();
        // A browse that can't start until `fail` is cleared.
        let fail = Arc::new(AtomicBool::new(true));
        let f = fail.clone();
        let ctl = MdnsController::stub(
            "AirPlay",
            move || {
                if f.load(Ordering::SeqCst) {
                    Err(anyhow!("no socket"))
                } else {
                    Ok(())
                }
            },
            || {},
        );
        let failed = ctl.apply(&app.current_discovery_scope()).unwrap_err();
        app.note_discovery_failure(&failed);
        *app.mdns.lock().unwrap() = Some(ctl);
        let err = app.airplay_discovery_error().expect("failure noted");
        assert!(err.contains("no socket"), "{}", err);
        assert_eq!(app.discovery_net_status().error, Some(err.clone()));

        // The network check retries while the scope stays the same, and
        // says nothing more while the browse still can't start.
        app.dismiss_error();
        app.refresh_discovery_scope();
        assert_eq!(app.airplay_discovery_error(), Some(err));
        assert_eq!(app.current_error(), None);
        assert!(!app.mdns.lock().unwrap().as_ref().unwrap().is_running());
        fail.store(false, Ordering::SeqCst);
        app.refresh_discovery_scope();
        assert_eq!(app.airplay_discovery_error(), None);
        assert_eq!(app.discovery_net_status().error, None);
        assert!(app.mdns.lock().unwrap().as_ref().unwrap().is_running());
    }

    #[test]
    fn failed_sendspin_discovery_is_shown_and_retried() {
        use crate::sendspin::server::SendspinDiscoveryState;
        let app = test_app();
        app.user_config.lock().unwrap().sendspin.enabled = true;
        app.sendspin.discovery_allowed.store(true, Ordering::SeqCst);
        // A browse that can't start until `fail` is cleared.
        let fail = Arc::new(AtomicBool::new(true));
        let f = fail.clone();
        *app.sendspin.discovery.lock().unwrap() = Some(SendspinDiscoveryState::new());
        *app.sendspin.browse.lock().unwrap() = Some(MdnsController::stub(
            "Sendspin",
            move || {
                if f.load(Ordering::SeqCst) {
                    Err(anyhow!("no socket"))
                } else {
                    Ok(())
                }
            },
            || {},
        ));
        app.sync_sendspin_discovery();
        let err = app.sendspin_discovery_error().expect("failure noted");
        assert!(err.contains("no socket"), "{}", err);
        assert_eq!(app.current_error(), Some(err.clone()));
        assert_eq!(app.discovery_net_status().error, Some(err.clone()));
        match app.start_sendspin_player("sendspin:kitchen", false) {
            Err(e) => assert_eq!(e, "Sendspin discovery is not running"),
            Ok(_) => panic!("connected without discovery"),
        }

        // The network check retries while the scope stays the same,
        // without repeating the banner.
        app.dismiss_error();
        app.refresh_discovery_scope();
        assert!(app.sendspin_discovery_error().is_some());
        assert_eq!(app.current_error(), None);
        fail.store(false, Ordering::SeqCst);
        app.refresh_discovery_scope();
        assert_eq!(app.sendspin_discovery_error(), None);
        assert_eq!(app.discovery_net_status().error, None);
        assert!(app.sendspin.browse.lock().unwrap().as_ref().unwrap().is_running());
        match app.start_sendspin_player("sendspin:kitchen", false) {
            Err(e) => assert!(e.starts_with("no Sendspin speaker with id"), "{}", e),
            Ok(_) => panic!("connected to a speaker that wasn't found"),
        }

        app.user_config.lock().unwrap().sendspin.enabled = false;
        app.sync_sendspin_discovery();
        assert!(app.sendspin.browse.lock().unwrap().is_none());
    }

    #[test]
    fn a_connect_decided_before_a_user_pick_is_skipped() {
        let app = test_app();
        let seen = app.user_pick_count();
        assert!(app.select_speaker("sendspin:nowhere").is_err());
        assert!(!app.is_speaker_bound() && app.connecting_to().is_none());
        app.dismiss_error();
        app.connect_unless_user_picked("sendspin:kitchen", seen);
        assert_eq!(app.connecting_to(), None);
        assert_eq!(app.current_error(), None);
    }

    #[test]
    fn a_look_asks_a_sendspin_speaker_whether_it_answers() {
        use crate::engine::signals::SpeakerSignal;
        use crate::sendspin::server::{SendspinDiscoveryState, SendspinRenderer};
        let app = test_app();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let found = SendspinDiscoveryState::new();
        found.insert(SendspinRenderer {
            instance: "Kitchen".into(),
            friendly_name: "Kitchen".into(),
            ip: ip("127.0.0.1"),
            port: listener.local_addr().unwrap().port(),
            path: "/sendspin".into(),
        });
        *app.sendspin.discovery.lock().unwrap() = Some(found);
        assert_eq!(app.look_at_speaker("sendspin:kitchen"), SpeakerSignal::Free);
        // Switched off while its announcement is still remembered: it
        // isn't taken for a speaker that can play again.
        drop(listener);
        assert_eq!(app.look_at_speaker("sendspin:kitchen"), SpeakerSignal::NotResponding);
    }

    #[test]
    fn a_look_asks_a_speaker_added_by_its_address() {
        use crate::engine::signals::SpeakerSignal;
        use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT};
        let fake = FakeRenderer::start(|req| match req.soap_action() {
            Some("GetTransportInfo") => Reply::soap_ok(AV_TRANSPORT, "GetTransportInfo", &[("CurrentTransportState", "PLAYING")]),
            Some("GetMediaInfo") => Reply::soap_ok(AV_TRANSPORT, "GetMediaInfo", &[("CurrentURI", "x-sonos-spotify:track")]),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None => Reply::ok(&renderer_description("Den Amp", &[])),
        });
        let app = test_app();
        let upnp = manual_upnp(&fake);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let airplay = ManualSpeaker { kind: ManualKind::AirPlay, name: "Study".into(), host: "127.0.0.1".into(), port };
        // A UPnP speaker whose description nothing serves once the
        // listener is closed.
        let gone = ManualSpeaker { kind: ManualKind::Upnp, name: "Den".into(), host: format!("http://127.0.0.1:{port}/description.xml"), port: 0 };
        app.user_config.lock().unwrap().manual_speakers.extend([upnp.clone(), airplay.clone(), gone.clone()]);
        assert!(app.says_what_it_plays(&upnp.id()) && !app.says_what_it_plays(&airplay.id()));
        assert_eq!(app.look_at_speaker(&upnp.id()), SpeakerSignal::PlayingElse { who: None });
        assert_eq!(app.look_at_speaker(&airplay.id()), SpeakerSignal::Free);
        // Switched off: neither kind is taken for a speaker that can play.
        drop(listener);
        assert_eq!(app.look_at_speaker(&airplay.id()), SpeakerSignal::NotResponding);
        assert_eq!(app.look_at_speaker(&gone.id()), SpeakerSignal::NotResponding);
    }

    #[test]
    fn a_stream_cut_when_the_sound_moves_on_is_not_a_refused_device() {
        let app = test_app();
        let peer = ip("192.168.1.34");
        let grant = app.stream_gate.grant([peer]);
        assert_eq!(app.check_stream_client(peer), Ok(()));
        assert_eq!(app.check_open_stream(peer), Ok(()));
        // The sound moved elsewhere: the stream that is still open is cut,
        // and its speaker isn't listed as a device that asked and was
        // refused.
        drop(grant);
        assert_eq!(app.check_open_stream(peer), Err(Refusal::NotGranted));
        assert!(app.listening_requests().is_empty());
        assert_eq!(app.current_error(), None);
        // A device that asks afresh is.
        assert_eq!(app.check_stream_client(peer), Err(Refusal::NotGranted));
        assert_eq!(app.listening_requests().len(), 1);
    }

    #[test]
    fn a_device_allowed_for_a_speaker_is_kept_and_let_in_only_with_that_speakers_session() {
        let app = test_app();
        let (kitchen, sub) = ("uuid:kitchen", ip("192.168.1.51"));
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        app.allow_for(kitchen, sub, Some("Kitchen Sub".into()));
        // Without a checkable identity it lasts for this run. Its refusal
        // stays listed so the pages can say it was allowed since.
        let kept = crate::user_config::AllowedDevice { identity: Default::default(), address: sub.into(), name: Some("Kitchen Sub".into()) };
        assert_eq!(app.allowed_for(kitchen), vec![kept.clone()]);
        assert_eq!(app.user_config.lock().unwrap().temporary_devices[kitchen], vec![kept]);
        assert_eq!(app.listening_requests().len(), 1);
        // Admitted only beside that speaker's session.
        assert!(!app.is_speaker_peer(sub), "no session of Kitchen is live");
        let other = app.grant_session("uuid:den", vec![ip("192.168.1.60")]);
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        drop(other);
        let session = app.grant_session(kitchen, vec![ip("192.168.1.50")]);
        assert_eq!(app.check_stream_client(sub), Ok(()));
        // Taken back: refused at once, its open stream cut, and nothing
        // left of it in the settings.
        let listening = app.hub.subscribe_from(sub);
        app.stop_allowing(kitchen, sub);
        assert!(!app.is_speaker_peer(sub) && app.is_speaker_peer(ip("192.168.1.50")));
        publish(&app);
        assert_cut(&listening, "the device no longer allowed");
        assert!(app.allowed_for(kitchen).is_empty());
        assert!(!app.user_config.lock().unwrap().allowed_devices.contains_key(kitchen));
        // Forgotten with the speaker (its settings reset, or removed):
        // refused at once too.
        app.allow_for(kitchen, sub, None);
        assert!(app.is_speaker_peer(sub));
        app.forget_allowed(kitchen);
        assert!(!app.is_speaker_peer(sub) && app.allowed_for(kitchen).is_empty());
        drop(session);
    }

    #[test]
    fn a_device_taken_back_while_a_session_is_granted_is_refused_whichever_comes_first() {
        let app = test_app();
        let (kitchen, sub) = ("uuid:kitchen", ip("192.168.1.51"));
        let peers = || vec![ip("192.168.1.50")];
        // Taken back before the grant is made: the grant leaves it out.
        app.allow_for(kitchen, sub, None);
        app.stop_allowing(kitchen, sub);
        let grant = app.grant_session(kitchen, peers());
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        drop(grant);
        // Taken back after: the live grant loses it.
        app.allow_for(kitchen, sub, None);
        let grant = app.grant_session(kitchen, peers());
        assert_eq!(app.check_stream_client(sub), Ok(()));
        app.stop_allowing(kitchen, sub);
        assert_eq!(app.check_stream_client(sub), Err(Refusal::NotGranted));
        drop(grant);
        // At the same moment, many times over: once both are done, the
        // device is refused, by the grant made then and by one made after.
        for _ in 0..200 {
            app.allow_for(kitchen, sub, None);
            let start = Arc::new(std::sync::Barrier::new(2));
            let (a, s) = (app.clone(), start.clone());
            let granting = std::thread::spawn(move || {
                s.wait();
                a.grant_session(kitchen, vec![ip("192.168.1.50")])
            });
            start.wait();
            app.stop_allowing(kitchen, sub);
            let grant = granting.join().unwrap();
            assert!(!app.is_speaker_peer(sub), "a device taken back is let in by a grant made meanwhile");
            let after = app.grant_session(kitchen, peers());
            assert!(!app.is_speaker_peer(sub));
            drop((grant, after));
        }
    }

    #[test]
    fn refusal_is_surfaced_once_per_peer() {
        let app = test_app();
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Err(Refusal::NotGranted));
        let msg = app.current_error().expect("refusal recorded as a user-visible error");
        assert!(msg.starts_with("192.168.1.99 tried to play the stream and wasn’t allowed."), "{msg}");
        assert!(msg.contains("allow this device in Settings"), "{msg}");
        // A repeat within the report interval is refused silently.
        app.dismiss_error();
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Err(Refusal::NotGranted));
        assert!(app.current_error().is_none());
    }

    fn assert_cut(rx: &crossbeam_channel::Receiver<crate::http_server::PcmFrame>, who: &str) {
        assert!(
            matches!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)),
            "{who} still connected"
        );
    }

    fn publish(app: &App) {
        app.hub.publish(crate::http_server::PcmFrame(Arc::new(vec![0u8; 4])));
    }

    #[test]
    fn disabling_streaming_cuts_every_network_listener_in_both_modes() {
        for privacy in [false, true] {
            let app = test_app();
            app.stream_gate.set_mode(if privacy { ListeningMode::AlwaysBlock } else { ListeningMode::AlwaysAllow });
            // The speaker being played on, as its session's grant admits it.
            let _grant = app.stream_gate.grant([ip("192.168.1.50")]);
            let stranger = app.hub.subscribe_from(ip("192.168.1.99"));
            let speaker = app.hub.subscribe_from(ip("192.168.1.50"));
            let this_pc = app.hub.subscribe_from(ip("127.0.0.1"));
            let sender = app.hub.subscribe(); // an AirPlay sender, in-process
            assert_eq!(app.check_stream_client(ip("192.168.1.50")), Ok(()));
            let verdict = if privacy { Err(Refusal::NotGranted) } else { Ok(()) };
            assert_eq!(app.check_stream_client(ip("192.168.1.99")), verdict);
            app.dismiss_error();

            app.set_streaming_enabled(false).unwrap();
            publish(&app);
            assert_cut(&stranger, "stranger");
            assert_cut(&speaker, "speaker");
            assert!(this_pc.try_recv().is_ok(), "privacy {privacy}");
            assert!(sender.try_recv().is_ok(), "privacy {privacy}");
            for other in ["192.168.1.99", "192.168.1.50", "::ffff:192.168.1.50"] {
                let verdict = app.check_stream_client(ip(other));
                assert_eq!(verdict, Err(Refusal::StreamingOff), "{other}, privacy {privacy}");
            }
            assert_eq!(app.check_stream_client(ip("::1")), Ok(()));
            // Closing the stream is what Disable is for: no message about it.
            assert!(app.current_error().is_none(), "{:?}", app.current_error());

            app.set_streaming_enabled(true).unwrap();
            assert_eq!(app.check_stream_client(ip("192.168.1.50")), Ok(()));
            let verdict = if privacy { Err(Refusal::NotGranted) } else { Ok(()) };
            assert_eq!(app.check_stream_client(ip("192.168.1.99")), verdict);
        }
    }

    #[test]
    fn no_discovery_and_no_speaker_keeps_network_readers_out() {
        let app = test_app();
        assert!(app.config.no_discovery && app.discovery.is_none());
        app.set_listening_mode(ListeningMode::AlwaysAllow);
        assert!(app.is_streaming_enabled());
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Err(Refusal::NotGranted));
        app.set_streaming_enabled(false).unwrap();
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Err(Refusal::StreamingOff));
        app.set_streaming_enabled(true).unwrap();
        assert_eq!(app.check_stream_client(ip("192.168.1.99")), Err(Refusal::NotGranted));
    }

    /// An app run without `--advertise-ip`, its web UI on.
    fn app_without_advertise_ip(bind: &str) -> Arc<App> {
        let mut config = App::test_config();
        config.advertise_ip = None;
        config.bind = bind.parse().unwrap();
        let app = App::with_settings(config, UserConfig::in_memory(), None, None);
        app.set_web_ui_enabled(true).unwrap();
        app
    }

    fn link_host(app: &App) -> String {
        let link = app.web_link().expect("the web UI is on");
        let rest = link.strip_prefix("http://").unwrap();
        rest[..rest.find("/r/").unwrap()].to_string()
    }

    /// A UPnP session whose speaker takes requests and never answers:
    /// stopping it waits out the client's timeout. The receiver hears each
    /// request's first line.
    fn unanswering_upnp_session() -> (ActiveSession, crossbeam_channel::Receiver<String>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/AVTransport/Control", listener.local_addr().unwrap());
        let (got_tx, got_rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut buf = [0u8; 2048];
                let n = conn.read(&mut buf).unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let soap_action = text.lines().find(|l| l.to_ascii_lowercase().starts_with("soapaction"));
                let _ = got_tx.send(soap_action.unwrap_or_default().to_string());
                held.push(conn);
            }
        });
        let mut session = upnp_session("");
        if let ActiveSession::Upnp(s) = &mut session {
            s.renderer.av_transport_control_url = url;
        }
        (session, got_rx)
    }

    #[test]
    fn quitting_tells_the_speaker_but_doesnt_wait_out_one_that_never_answers() {
        let app = test_app();
        let (session, got) = unanswering_upnp_session();
        bind(&app, session);
        let started = Instant::now();
        app.shut_down_within(Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(2), "quit took {:?}", started.elapsed());
        let stop = got.recv_timeout(Duration::from_secs(5)).expect("the speaker was never told");
        assert!(stop.contains("#Stop"), "{stop}");
        assert!(!app.is_speaker_bound());
        // A connect still in flight can't bind after this: it stops what it
        // set up instead (it binds only while streaming is enabled).
        assert!(!app.is_streaming_enabled());
    }

    #[test]
    fn quit_keeps_its_deadline_when_the_teardown_thread_is_refused() {
        let app = test_app();
        let (session, _got) = unanswering_upnp_session();
        bind(&app, session);
        let started = Instant::now();
        app.shut_down_with(Duration::from_millis(100), |_, _| Err(std::io::Error::other("thread refused")));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!app.is_streaming_enabled());
    }

    #[test]
    fn a_pick_from_the_web_while_quitting_is_refused() {
        let app = test_app();
        app.request_shutdown();
        app.shut_down_within(Duration::from_millis(10));
        let refused = app.select_speaker_from_remote("uuid:kitchen").unwrap_err();
        assert!(refused.contains("quitting"), "{refused}");
        // And it didn't turn streaming back on for a session to bind.
        assert!(!app.is_streaming_enabled());
    }

    #[test]
    fn headless_shutdown_waits_for_the_hook_and_has_a_deadline() {
        let app = test_app();
        let (started, entered) = crossbeam_channel::bounded(1);
        let (release, proceed) = crossbeam_channel::bounded(1);
        app.on_quit(move || {
            started.send(()).unwrap();
            let _ = proceed.recv();
        });
        let quitting = app.clone();
        let quit = std::thread::spawn(move || quitting.request_shutdown());
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let before = Instant::now();
        let bound = Duration::from_millis(40);
        app.wait_for_headless_shutdown(bound);
        assert!(before.elapsed() >= bound);
        let (done, finished) = crossbeam_channel::bounded(1);
        let waiting = app.clone();
        let headless = std::thread::spawn(move || {
            waiting.wait_for_headless_shutdown(Duration::from_secs(4));
            done.send(()).unwrap();
        });
        assert!(finished.recv_timeout(bound).is_err());
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
        headless.join().unwrap();
        quit.join().unwrap();
    }

    #[test]
    fn quitting_runs_the_quit_hook_once() {
        let app = test_app();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        app.on_quit(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        app.request_shutdown();
        app.request_shutdown();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn quit_finishes_while_the_connection_is_still_in_flight() {
        let app = test_app();
        *app.connecting.lock().unwrap() = Some("Kitchen".into());
        let started = Instant::now();
        app.shut_down();
        assert!(started.elapsed() < Duration::from_secs(2), "quit waited for the connection");
        assert!(app.connecting_to().is_some());
        assert!(!app.is_streaming_enabled());
    }

    #[test]
    fn removing_a_speaker_added_by_address_forgets_everything_kept_for_it() {
        let app = test_app();
        let id = app.add_manual_speaker(ManualKind::AirPlay, "Kitchen", "192.168.1.30", "").unwrap();
        let mut settings = app.speaker_settings(&id);
        settings.hidden = true;
        settings.auto_connect = AutoConnect::Always;
        app.set_speaker_settings(&id, settings);
        app.set_airplay_password(&id, "secret");
        app.store_airplay_pairing(&id, some_pairing("k"));
        // Sealed copies this account can't open (a file from another PC).
        let locked = |key: &str| crate::secret_store::LockedNode {
            pointer: Some(crate::secret_store::pointer(&[key.to_string(), id.clone()])),
            sealed: serde_json::json!("opaque"),
        };
        app.user_config.lock().unwrap().locked_secrets =
            vec![locked("airplay_passwords"), locked("airplay_pairings")];

        app.remove_manual_speaker(&id);
        {
            let uc = app.user_config.lock().unwrap();
            assert!(uc.locked_secrets.is_empty(), "{:?}", uc.locked_secrets);
            assert!(!uc.airplay_passwords.contains_key(&id));
            assert!(!uc.airplay_pairings.contains_key(&id));
        }
        // Added again: a new speaker, listed and with default settings.
        assert_eq!(app.add_manual_speaker(ManualKind::AirPlay, "Kitchen", "192.168.1.30", "").unwrap(), id);
        assert!(app.speaker_settings(&id).is_default());
        assert!(app.speaker_view().speakers.iter().any(|s| s.id == id));
    }

    #[test]
    fn a_connect_that_ends_after_its_speaker_was_removed_is_undone() {
        let app = test_app();
        let id = app
            .add_manual_speaker(ManualKind::Upnp, "Den", "http://192.168.1.31:49152/desc.xml", "")
            .unwrap();
        // A connect to it is under way when it is removed…
        *app.connecting.lock().unwrap() = Some("Den".into());
        app.remove_manual_speaker(&id);
        // …and binds (and saves it as the last speaker) before it ends.
        let (mut session, got) = unanswering_upnp_session();
        if let ActiveSession::Upnp(s) = &mut session {
            s.id_override = Some(id.clone());
        }
        bind(&app, session);
        app.user_config.lock().unwrap().last_speaker_id = Some(id.clone());
        *app.last_speaker_id.lock().unwrap() = Some(id.clone());
        *app.connecting.lock().unwrap() = None;
        assert!(eventually(|| !app.is_speaker_bound()), "still playing on a removed speaker");
        assert!(got.recv_timeout(Duration::from_secs(5)).is_ok_and(|a| a.contains("#Stop")));
        assert_eq!(app.saved_speaker_id(), None);
        assert_eq!(*app.last_speaker_id.lock().unwrap(), None);
    }

    #[test]
    fn the_windows_device_name_follows_the_speaker_being_played_on() {
        let app = test_app();
        let names = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let record = names.clone();
        app.follow_endpoint_label_every(
            move |name| record.lock().unwrap().push(name.map(str::to_string)),
            Duration::from_millis(5),
        );
        let seen = |n: usize| eventually(|| names.lock().unwrap().len() >= n);
        // At start: back to the plain name, whatever a previous run left.
        assert!(seen(1));
        bind(&app, upnp_session(""));
        assert!(seen(2));
        // Disable takes the session: the plain name again.
        app.set_streaming_enabled(false).unwrap();
        assert!(seen(3));
        std::thread::sleep(Duration::from_millis(50));
        app.request_shutdown();
        assert_eq!(*names.lock().unwrap(), [None, Some("Kitchen".to_string()), None]);
    }

    /// A listed speaker for the ranking table.
    fn cand(id: &str, address: &str, name: &str) -> PlayerCandidate {
        PlayerCandidate {
            id: id.into(),
            address: address.into(),
            names: vec![name.into()],
            group_rooms: Vec::new(),
            device_name: None,
            kind: PlayerKind::Other,
            manual: false,
            hidden: false,
            used_before: false,
        }
    }

    fn upnp(id: &str, address: &str, name: &str) -> PlayerCandidate {
        PlayerCandidate { kind: PlayerKind::Upnp, ..cand(id, address, name) }
    }

    fn airplay(id: &str, address: &str, name: &str) -> PlayerCandidate {
        PlayerCandidate { kind: PlayerKind::AirPlay, ..cand(id, address, name) }
    }

    fn picked(query: &str, rows: &[PlayerCandidate]) -> Option<(String, PlayerMatchKind, usize)> {
        rank_player_match(query, rows).map(|m| (m.id, m.how, m.also_fitted))
    }

    #[test]
    fn player_ranks_a_full_name_above_part_of_one() {
        let rows = [cand("a", "10.0.0.1", "Kitchen Speaker"), cand("b", "10.0.0.2", "Kitchen")];
        assert_eq!(picked("kitchen", &rows), Some(("b".into(), PlayerMatchKind::FullName, 0)));
        assert_eq!(picked("  KITCHEN ", &rows), Some(("b".into(), PlayerMatchKind::FullName, 0)));
        // An address beats a name that happens to be the same text.
        let rows = [cand("a", "10.0.0.1", "10.0.0.2"), cand("b", "10.0.0.2", "Den")];
        assert_eq!(picked("10.0.0.2", &rows), Some(("b".into(), PlayerMatchKind::Address, 0)));
    }

    #[test]
    fn player_reaches_a_hidden_speaker_only_by_its_full_name_or_address() {
        let mut den = cand("den", "10.0.0.31:7000", "Den");
        den.hidden = true;
        let rows = [den, cand("kitchen", "10.0.0.30", "Kitchen")];
        assert_eq!(picked("den", &rows), Some(("den".into(), PlayerMatchKind::FullName, 0)));
        assert_eq!(picked("10.0.0.31", &rows), Some(("den".into(), PlayerMatchKind::Address, 0)));
        assert_eq!(picked("de", &rows), None);
        // A shown speaker of the same name comes first.
        let mut hidden = cand("hidden", "10.0.0.40", "Office");
        hidden.hidden = true;
        let rows = [hidden, cand("shown", "10.0.0.41", "office")];
        assert_eq!(picked("Office", &rows), Some(("shown".into(), PlayerMatchKind::FullName, 1)));
    }

    #[test]
    fn player_prefers_a_speaker_used_before() {
        let mut used = cand("used", "10.0.0.2", "Kitchen 2");
        used.used_before = true;
        let rows = [cand("new", "10.0.0.1", "Kitchen 1"), used];
        assert_eq!(picked("kitchen", &rows), Some(("used".into(), PlayerMatchKind::PartOfName, 1)));

    }

    #[test]
    fn player_takes_the_first_in_list_order_among_equals() {
        let rows = [cand("one", "10.0.0.1", "Kitchen 1"), cand("two", "10.0.0.2", "Kitchen 2")];
        assert_eq!(picked("kitchen", &rows), Some(("one".into(), PlayerMatchKind::PartOfName, 1)));
        assert_eq!(picked("bathroom", &rows), None);
        assert_eq!(picked("", &rows), None, "an empty name is no search");
    }

    /// A Sonos group row as the list builds it: labelled by its room and
    /// another, with the device's own description name behind it.
    fn sonos_group() -> PlayerCandidate {
        let mut g = upnp("group", "192.168.1.10", "Living Room + 2");
        g.names.push("Living Room".into());
        g.group_rooms = vec!["Kitchen".into(), "Patio".into()];
        g.device_name = Some("192.168.1.10 - Sonos One".into());
        g
    }

    #[test]
    fn player_finds_a_room_inside_a_sonos_group_then_its_device_name() {
        let rows = [sonos_group(), cand("den", "10.0.0.2", "Den")];
        assert_eq!(picked("Living Room", &rows), Some(("group".into(), PlayerMatchKind::FullName, 0)));
        assert_eq!(picked("living", &rows), Some(("group".into(), PlayerMatchKind::PartOfName, 0)));
        assert_eq!(picked(" pati ", &rows), Some(("group".into(), PlayerMatchKind::GroupRoom, 0)));
        assert_eq!(picked("Sonos One", &rows), Some(("group".into(), PlayerMatchKind::DeviceName, 0)));
        let mut hidden = rows.clone();
        hidden[0].hidden = true;
        assert_eq!(picked("Patio", &hidden), None);
        assert_eq!(picked("Sonos One", &hidden), None);
        assert_eq!(picked("Living Room", &hidden), Some(("group".into(), PlayerMatchKind::FullName, 0)));
    }

    #[test]
    fn player_finds_what_the_old_upnp_lookup_found() {
        // The UPnP lookup --player used before matched a renderer by its
        // exact address, part of its description name, part of its room,
        // part of a room in its group. Each still finds it.
        let mut alone = upnp("alone", "192.168.1.20", "192.168.1.20 - Sonos Five");
        alone.names.push("Bedroom".into());
        let rows = [sonos_group(), alone];
        for (query, id) in [
            ("192.168.1.20", "alone"),
            ("sonos five", "alone"),
            ("bedroom", "alone"),
            ("bed", "alone"),
            ("192.168.1.10", "group"),
            ("one", "group"),
            ("living", "group"),
            ("kitchen", "group"),
        ] {
            assert_eq!(picked(query, &rows).map(|p| p.0).as_deref(), Some(id), "{query}");
        }
    }

    #[test]
    fn player_matches_an_address_with_addresses_only() {
        // A Sonos's UPnP name holds its address; the speaker meant is off.
        let rows = [upnp("sonos", "192.168.1.50", "192.168.1.50 - Sonos One"), cand("odd", "10.0.0.9", "192.168.1.5")];
        assert_eq!(picked("192.168.1.5", &rows), None);
        assert_eq!(picked("192.168.1.50", &rows).map(|p| p.0).as_deref(), Some("sonos"));
        // A speaker added by address is listed with its port; either form finds it.
        let rows = [cand("manual", "192.168.1.40:7000", "Den"), cand("other", "192.168.1.41:7000", "Office")];
        assert_eq!(picked("192.168.1.40", &rows).map(|p| p.0).as_deref(), Some("manual"));
        assert_eq!(picked("192.168.1.40:7000", &rows).map(|p| p.0).as_deref(), Some("manual"));
        assert_eq!(picked("192.168.1.40:7001", &rows), None);
    }

    #[test]
    fn player_takes_a_sonoss_upnp_entry_before_its_airplay_one() {
        // List order would put either first; the UPnP entry wins.
        let rows = [airplay("airplay:SONOS", "192.168.1.30", "Kitchen"), upnp("uuid:SONOS", "192.168.1.30", "Kitchen")];
        assert_eq!(picked("Kitchen", &rows), Some(("uuid:SONOS".into(), PlayerMatchKind::FullName, 1)));
        assert_eq!(picked("192.168.1.30", &rows), Some(("uuid:SONOS".into(), PlayerMatchKind::Address, 1)));
        // An AirPlay speaker without a UPnP twin is taken as it is.
        let rows = [airplay("airplay:POD", "192.168.1.31", "Kitchen"), upnp("uuid:OTHER", "192.168.1.32", "Kitchen")];
        assert_eq!(picked("Kitchen", &rows).map(|p| p.0).as_deref(), Some("airplay:POD"));
    }

    #[test]
    fn player_waits_for_discoverys_first_look_before_choosing() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // A Sonos answers mDNS first: its AirPlay entry is listed alone
        // until the first UPnP sweep is published.
        let mut steps = WishSteps::new(t0);
        let early = [airplay("airplay:SONOS", "192.168.1.30", "Kitchen")];
        assert_eq!(steps.next(at(800), "Kitchen", &early, false, false), None);
        let both = [airplay("airplay:SONOS", "192.168.1.30", "Kitchen"), upnp("uuid:SONOS", "192.168.1.30", "Kitchen")];
        assert_eq!(steps.next(at(3500), "Kitchen", &both, true, false).map(|m| m.id).as_deref(), Some("uuid:SONOS"));

        // A near match listed early doesn't win for good.
        let mut steps = WishSteps::new(t0);
        let early = [airplay("airplay:NEAR", "192.168.1.40", "Kitchen Speaker")];
        assert_eq!(steps.next(at(800), "Kitchen", &early, false, false), None);
        let later = [airplay("airplay:NEAR", "192.168.1.40", "Kitchen Speaker"), upnp("uuid:K", "192.168.1.41", "Kitchen")];
        assert_eq!(steps.next(at(3500), "Kitchen", &later, true, false).map(|m| m.id).as_deref(), Some("uuid:K"));

        // No UPnP speakers on the network: after the first look's time the
        // AirPlay speaker is taken.
        let mut steps = WishSteps::new(t0);
        let only = [airplay("airplay:POD", "192.168.1.31", "Kitchen")];
        assert_eq!(steps.next(at(4900), "Kitchen", &only, false, false), None);
        assert_eq!(steps.next(at(5000), "Kitchen", &only, false, false).map(|m| m.id).as_deref(), Some("airplay:POD"));

        // A speaker added by address is taken at once.
        let mut steps = WishSteps::new(t0);
        let manual = [PlayerCandidate { manual: true, ..cand("manual:den", "192.168.1.50:7000", "Den") }];
        assert_eq!(steps.next(at(1), "Den", &manual, false, false).map(|m| m.id).as_deref(), Some("manual:den"));
    }

    #[test]
    fn player_tries_a_speaker_once_per_appearance() {
        let t0 = Instant::now();
        let mut steps = WishSteps::new(t0);
        let rows = [upnp("uuid:K", "192.168.1.41", "Kitchen")];
        assert!(steps.next(t0, "Kitchen", &rows, true, true).is_none(), "nothing while a connect is under way");
        assert!(steps.next(t0, "Kitchen", &rows, true, false).is_some());
        assert!(steps.next(t0, "Kitchen", &rows, true, false).is_none(), "tried already");
        assert!(steps.next(t0, "Kitchen", &[], true, false).is_none());
        assert!(steps.next(t0, "Kitchen", &rows, true, false).is_some(), "back in the list: tried again");
    }

    #[test]
    fn a_speaker_that_wants_pin_pairing_is_said_to_need_the_person() {
        let reasons = [
            PinReason::Required,
            PinReason::Damaged("bad hex".into()),
            PinReason::NotProven { addr: "192.168.1.9".parse().unwrap(), detail: "M2".into() },
            PinReason::Refused,
        ];
        for reason in reasons {
            let text = pin_pairing_message("Living Room", &reason, false);
            assert!(needs_the_person(&text), "{reason:?}: {text}");
        }
        assert!(!needs_the_person("couldn't read http://127.0.0.1:9/desc.xml: Connection refused"));
    }

    #[test]
    fn a_partial_or_shared_player_match_is_explained_in_the_log() {
        let m = |how, also_fitted| PlayerMatch { id: "x".into(), how, also_fitted };
        assert_eq!(m(PlayerMatchKind::FullName, 0).explain("Kitchen", "Kitchen"), None);
        assert_eq!(m(PlayerMatchKind::Address, 0).explain("10.0.0.2", "Den"), None);
        assert_eq!(
            m(PlayerMatchKind::PartOfName, 2).explain("kit", "Kitchen").as_deref(),
            Some("--player \"kit\": taking \"Kitchen\", matched by part of its name; 2 other speaker(s) matched the same way")
        );
        assert!(m(PlayerMatchKind::FullName, 1).explain("Den", "Den").unwrap().contains("1 other"));
        assert!(m(PlayerMatchKind::GroupRoom, 0).explain("Patio", "Living Room + 2").unwrap().contains("Sonos group"));
    }

    #[test]
    fn a_player_wish_skips_a_hidden_near_match_and_takes_the_full_name() {
        let app = test_app();
        let near = app
            .add_manual_speaker(ManualKind::Upnp, "Den Speaker", "http://127.0.0.1:9/near.xml", "")
            .unwrap();
        let mut hide = app.speaker_settings(&near);
        hide.hidden = true;
        app.set_speaker_settings(&near, hide);
        app.connect_when_listed_every("Den".into(), Duration::from_millis(5));
        // Only the hidden near match is listed: no attempt.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(app.current_error(), None);
        // The speaker by that full name appears: that one is tried.
        app.add_manual_speaker(ManualKind::Upnp, "Den", "http://127.0.0.1:9/den.xml", "").unwrap();
        assert!(
            eventually(|| app.current_error().is_some_and(|e| e.contains("den.xml"))),
            "{:?}",
            app.current_error()
        );
    }

    #[test]
    fn player_finds_any_kind_of_speaker_by_name_or_address() {
        let app = test_app();
        let kitchen = app.add_manual_speaker(ManualKind::AirPlay, "Kitchen", "192.168.1.30", "").unwrap();
        let den = app
            .add_manual_speaker(ManualKind::Upnp, "Den", "http://192.168.1.31:49152/desc.xml", "")
            .unwrap();
        let found = |q: &str| app.find_listed_speaker(q).map(|m| (m.id, m.how));
        assert_eq!(found("kitchen"), Some((kitchen.clone(), PlayerMatchKind::FullName)));
        assert_eq!(found("KITCH"), Some((kitchen.clone(), PlayerMatchKind::PartOfName)));
        assert_eq!(found("192.168.1.30"), Some((kitchen.clone(), PlayerMatchKind::Address)));
        assert_eq!(found("192.168.1.31"), Some((den.clone(), PlayerMatchKind::Address)));
        assert_eq!(found("Bathroom"), None);
        assert_eq!(found("192.168.1.3"), None, "an address matches whole");
        // The list's label isn't a name: "(AirPlay, added manually)" isn't searched.
        assert_eq!(found("manually"), None);
        // A hidden speaker is reached by its full name, not by part of it.
        let mut hidden = app.speaker_settings(&den);
        hidden.hidden = true;
        app.set_speaker_settings(&den, hidden);
        assert_eq!(found("den"), Some((den.clone(), PlayerMatchKind::FullName)));
        assert_eq!(found("de"), None);
    }

    /// Wait for `cond`, polling; false after `PATIENCE`.
    fn eventually(cond: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        cond()
    }

    #[test]
    fn a_player_wish_waits_for_its_speaker_and_then_connects() {
        let app = test_app();
        app.connect_when_listed_every("Den".into(), Duration::from_millis(5));
        assert_eq!(app.player_wish(), Some(PlayerWish::Looking { query: "Den".into() }));
        // Nothing by that name yet: no attempt, still waiting.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(app.current_error(), None);
        // It appears (nothing answers there, so the connect fails at once).
        app.add_manual_speaker(ManualKind::Upnp, "Den", "http://127.0.0.1:9/desc.xml", "").unwrap();
        assert!(
            eventually(|| app.current_error().is_some_and(|e| e.starts_with("Couldn't connect"))),
            "no connect attempt: {:?}",
            app.current_error()
        );
        // The window says it failed, and why, while it waits for it to come back.
        assert!(
            eventually(|| matches!(app.player_wish(), Some(PlayerWish::Failed { .. }))),
            "{:?}",
            app.player_wish()
        );
        match app.player_wish() {
            Some(PlayerWish::Failed { speaker, reason, needs_person, .. }) => {
                assert_eq!(speaker, "Den");
                let reason = reason.expect("the connect's reason");
                assert!(reason.contains("127.0.0.1:9") && !reason.starts_with("Couldn't connect"), "{reason}");
                assert!(!needs_person);
            }
            other => panic!("{other:?}"),
        }
    }

    /// `--player "Music Assistant"`: Music Assistant is listed once its
    /// server is connected, so the wish waits for the server and picks
    /// Music Assistant then.
    #[test]
    fn a_player_wish_for_music_assistant_waits_for_its_server() {
        use crate::sendspin::source::SourceState;
        use crate::sendspin_app::MA_OUTPUT_ID;
        let app = test_app();
        app.set_sendspin_source_enabled(true).unwrap();
        app.connect_when_listed_every("Music Assistant".into(), Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(app.player_wish(), Some(PlayerWish::Looking { query: "Music Assistant".into() }));
        assert!(!app.is_speaker_bound());
        app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
        let chosen = || app.session.lock().unwrap().as_ref().is_some_and(|s| s.stable_id() == MA_OUTPUT_ID);
        assert!(eventually(chosen), "{:?} {:?}", app.player_wish(), app.current_error());
        // The wait is over once it plays there.
        assert!(eventually(|| app.player_wish().is_none()), "{:?}", app.player_wish());
        app.set_sendspin_source_enabled(false).unwrap();
    }

    #[test]
    fn a_player_wish_with_the_engine_retries_only_when_the_speaker_returns() {
        let app = test_app();
        let windows = crate::platform::fake::FakePlatform::new();
        let engine = crate::engine::Engine::start(app.clone(), windows.platform()).unwrap();
        let add = || app.add_manual_speaker(ManualKind::Upnp, "Den", "http://127.0.0.1:9/den.xml", "").unwrap();
        let id = add();
        app.connect_when_listed_every("Den".into(), Duration::from_millis(5));
        let failed = || matches!(app.player_wish(), Some(PlayerWish::Failed { reason: Some(_), .. }));
        assert!(eventually(failed), "{:?}", app.player_wish());
        app.remove_manual_speaker(&id);
        assert!(eventually(|| matches!(app.player_wish(), Some(PlayerWish::Looking { .. }))));
        add();
        assert!(eventually(failed));
        use crate::model::{Command, Port, Surface};
        engine.send(Surface::Panel, Command::StayOnThisPc).wait(Duration::from_secs(5)).unwrap();
        assert!(eventually(|| app.player_wish().is_none()));
        engine.quit();
        app.request_shutdown();
    }

    #[test]
    fn a_player_wish_gives_way_to_the_users_pick() {
        let app = test_app();
        app.connect_when_listed_every("Den".into(), Duration::from_millis(5));
        app.note_user_pick();
        assert!(eventually(|| app.player_wish().is_none()), "still waiting after the user picked");
        assert_eq!(player_wait_ended("Den"), "--player \"Den\": where the sound plays changed meanwhile; no longer waiting");
    }

    #[test]
    fn this_pcs_address_is_the_first_one_known() {
        let v4 = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let any = ip("0.0.0.0");
        let never = || -> Option<IpAddr> { panic!("looked up after an answer") };
        let never4 = || -> Option<Ipv4Addr> { panic!("looked up after an answer") };
        assert_eq!(this_pc_address_from(Some(ip("10.9.9.9")), ip("10.0.0.2"), Some(v4("10.0.0.3")), never, never, never4), ip("10.9.9.9"));
        assert_eq!(this_pc_address_from(None, ip("10.0.0.2"), Some(v4("10.0.0.3")), never, never, never4), ip("10.0.0.2"));
        assert_eq!(this_pc_address_from(None, any, Some(v4("10.0.0.3")), never, never, never4), ip("10.0.0.3"));
        assert_eq!(this_pc_address_from(None, any, None, || Some(ip("10.0.0.4")), never, never4), ip("10.0.0.4"));
        assert_eq!(this_pc_address_from(None, any, None, || None, || Some(ip("10.0.0.5")), never4), ip("10.0.0.5"));
        assert_eq!(this_pc_address_from(None, any, None, || None, || None, || Some(v4("10.0.0.6"))), ip("10.0.0.6"));
        // No network at all: still an address, this PC's own.
        assert_eq!(this_pc_address_from(None, any, None, || None, || None, || None), ip("127.0.0.1"));
    }

    #[test]
    fn the_web_link_names_the_one_address_the_server_listens_on() {
        let app = app_without_advertise_ip("127.0.0.1:8080");
        assert_eq!(link_host(&app), "127.0.0.1:8080");
    }

    #[test]
    fn the_web_link_follows_the_adapter_chosen_for_discovery() {
        let app = app_without_advertise_ip("0.0.0.0:8080");
        *app.discovery_scope.lock().unwrap() =
            Resolved::Active { name: "Wi-Fi".into(), ip: "10.1.2.3".parse().unwrap() };
        assert_eq!(link_host(&app), "10.1.2.3:8080");
        // The adapter is down: the link names something else.
        *app.discovery_scope.lock().unwrap() = Resolved::Paused { name: "Wi-Fi".into() };
        assert_ne!(link_host(&app), "10.1.2.3:8080");
    }

    #[test]
    fn the_web_link_names_this_pc_on_the_speakers_network() {
        let app = app_without_advertise_ip("0.0.0.0:8080");
        // The speaker is on this PC: Windows reaches it from loopback.
        bind(&app, upnp_session(""));
        assert_eq!(link_host(&app), "127.0.0.1:8080");
    }

    #[test]
    fn a_start_on_another_port_makes_new_keys_and_says_why() {
        use crate::http_server::{Listening, PortRefused};
        let app = test_app();
        app.user_config.lock().unwrap().stream_port = Some(5901);
        app.set_web_ui_enabled(true).unwrap();
        app.set_scripts_access(true, false).unwrap();
        let (phone, scripts) = {
            let c = app.user_config.lock().unwrap();
            (c.web_secret.clone().unwrap(), c.scripts_key.clone().unwrap())
        };
        // Another program has the port the link and key were made for.
        let vnc = PortRefused::InUse(Some("vncserver.exe (process 3120)".into()));
        app.stream_server_started(&Listening { port: 5902, refused: Some((5901, vnc.clone())) }).unwrap();
        let c = app.user_config.lock().unwrap().clone();
        assert_ne!(c.web_secret.as_deref(), Some(phone.as_str()), "a new phone key");
        assert_ne!(c.scripts_key.as_deref(), Some(scripts.as_str()), "a new scripts key");
        assert_eq!(c.stream_port, Some(5902), "recorded for --web-link and the next start");
        assert!(!app.web_access.path_key_ok(&phone), "the old link no longer works");
        assert!(app.web_link().unwrap().contains(":5902/r/"));
        assert_eq!(app.link_move(), Some(LinkMove { old: 5901, new: 5902, refused: Some(vnc), phone: true, scripts: true, saved: true }));
    }

    #[test]
    fn a_restart_after_an_unsaved_port_move_rotates_both_disk_keys_again() {
        use crate::http_server::Listening;
        let dir = std::env::temp_dir().join(format!("sts-port-move-{}", std::process::id()));
        let settings = dir.join("settings");
        let aside = dir.join("original");
        std::fs::create_dir_all(&settings).unwrap();
        let path = settings.join("config.json");
        let mut cfg = UserConfig::at_path(path.clone());
        cfg.phone_enabled = true;
        cfg.scripts_enabled = true;
        cfg.web_secret = Some(WebSecret::generate().unwrap().to_hex());
        cfg.scripts_key = Some(WebSecret::generate().unwrap().to_hex());
        cfg.stream_port = Some(5901);
        cfg.try_save().unwrap();
        let original = UserConfig::load_at_path(path.clone());
        let start = |cfg| App::with_settings(App::test_config(), cfg, None, None);
        let app = start(original.clone());
        std::fs::rename(&settings, &aside).unwrap();
        std::fs::write(&settings, b"not a directory").unwrap();
        let moved = Listening { port: 5902, refused: None };
        app.stream_server_started(&moved).unwrap();
        assert!(!app.link_move().unwrap().saved);
        std::fs::remove_file(&settings).unwrap();
        std::fs::rename(&aside, &settings).unwrap();
        let disk = UserConfig::load_at_path(path.clone());
        assert_eq!(disk.stream_port, original.stream_port);
        assert_eq!(disk.web_secret, original.web_secret);
        assert_eq!(disk.scripts_key, original.scripts_key);
        let restarted = start(disk);
        restarted.stream_server_started(&moved).unwrap();
        assert!(restarted.link_move().unwrap().saved);
        let saved = UserConfig::load_at_path(path);
        assert_eq!(saved.stream_port, Some(5902));
        for run in [app, restarted.clone()] {
            assert!(!run.web_access.path_key_ok(original.web_secret.as_ref().unwrap()));
            assert!(!run.web_access.bearer_ok(Some(&format!("Bearer {}", original.scripts_key.as_ref().unwrap()))));
        }
        assert!(restarted.web_access.path_key_ok(saved.web_secret.as_ref().unwrap()));
        assert!(restarted.web_access.bearer_ok(Some(&format!("Bearer {}", saved.scripts_key.unwrap()))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unsaved_port_move_is_said_so_until_a_save_goes_through_and_then_holds() {
        use crate::http_server::Listening;
        let dir = std::env::temp_dir().join(format!("sts-port-move-saved-{}", std::process::id()));
        let settings = dir.join("settings");
        let aside = dir.join("original");
        std::fs::create_dir_all(&settings).unwrap();
        let path = settings.join("config.json");
        let mut cfg = UserConfig::at_path(path.clone());
        cfg.phone_enabled = true;
        cfg.scripts_enabled = true;
        cfg.web_secret = Some(WebSecret::generate().unwrap().to_hex());
        cfg.scripts_key = Some(WebSecret::generate().unwrap().to_hex());
        cfg.stream_port = Some(5901);
        cfg.try_save().unwrap();
        let original = UserConfig::load_at_path(path.clone());
        let start = |cfg| App::with_settings(App::test_config(), cfg, None, None);
        let app = start(original.clone());
        std::fs::rename(&settings, &aside).unwrap();
        std::fs::write(&settings, b"not a directory").unwrap();
        app.stream_server_started(&Listening { port: 5902, refused: None }).unwrap();
        assert!(!app.link_move().unwrap().saved);
        assert!(app.save_settings_again().is_err());
        assert!(!app.link_move().unwrap().saved, "still not saved");
        std::fs::remove_file(&settings).unwrap();
        std::fs::rename(&aside, &settings).unwrap();
        app.save_settings_again().unwrap();
        assert!(app.link_move().unwrap().saved);
        // The file holds the new port and keys: the old ones don't come back
        // at the next start, even on the old port.
        let disk = UserConfig::load_at_path(path);
        assert_eq!(disk.stream_port, Some(5902));
        let restarted = start(disk);
        restarted.stream_server_started(&Listening { port: 5901, refused: None }).unwrap();
        assert!(!restarted.web_access.path_key_ok(original.web_secret.as_ref().unwrap()));
        assert!(!restarted.web_access.bearer_ok(Some(&format!("Bearer {}", original.scripts_key.as_ref().unwrap()))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_keys_stay_while_the_port_does() {
        use crate::http_server::{Listening, PortRefused};
        let started = |recorded: Option<u16>, listening: Listening| {
            let app = test_app();
            app.user_config.lock().unwrap().stream_port = recorded;
            app.set_web_ui_enabled(true).unwrap();
            let before = app.user_config.lock().unwrap().web_secret.clone();
            app.stream_server_started(&listening).unwrap();
            let after = app.user_config.lock().unwrap().clone();
            (after.web_secret != before, after.stream_port, app.link_move().is_some())
        };
        // The port the link was made for, whoever has the default.
        let kept = Listening { port: 5902, refused: Some((5901, PortRefused::Kept)) };
        assert_eq!(started(Some(5902), kept), (false, Some(5902), false));
        // Settings from before ports were recorded: the default, got, stays...
        assert_eq!(started(None, Listening { port: 5901, refused: None }), (false, Some(5901), false));
        // ...and, not got, is the port the old link named: a new one.
        let taken = Listening { port: 5902, refused: Some((5901, PortRefused::InUse(None))) };
        assert_eq!(started(None, taken), (true, Some(5902), true));
        // Back on the default after a start elsewhere: a new one too.
        assert_eq!(started(Some(5902), Listening { port: 5901, refused: None }), (true, Some(5901), true));
    }

    #[test]
    fn turning_the_web_ui_on_makes_its_secret_once_and_keeps_it() {
        let app = test_app();
        assert!(!app.is_web_ui_enabled());
        assert_eq!(app.web_link(), None);
        app.set_web_ui_enabled(true).unwrap();
        let stored = app.user_config.lock().unwrap().web_secret.clone().expect("stored");
        assert!(WebSecret::parse(&stored).is_some(), "{stored}");
        let link = app.web_link().expect("a link while on");
        assert_eq!(link, format!("http://192.168.1.10:8080/r/{stored}/"));
        assert!(app.web_access.path_key_ok(&stored));
        // Off and on again: the same link, so a phone's bookmark still works.
        app.set_web_ui_enabled(false).unwrap();
        assert_eq!(app.web_link(), None);
        assert!(!app.web_access.is_enabled());
        app.set_web_ui_enabled(true).unwrap();
        assert_eq!(app.web_link().as_deref(), Some(link.as_str()));
        // A new link: a new key, stored, and the old one refused at once.
        app.new_web_link().unwrap();
        let newer = app.user_config.lock().unwrap().web_secret.clone().unwrap();
        assert_ne!(newer, stored);
        assert!(!app.web_access.path_key_ok(&stored));
        assert!(app.web_access.path_key_ok(&newer));
        assert_eq!(app.web_link(), Some(format!("http://192.168.1.10:8080/r/{newer}/")));
        // Nothing about it reached a message the window shows.
        assert_eq!(app.current_error(), None);
    }

    #[test]
    fn a_new_link_that_cant_be_saved_leaves_the_current_one_in_force() {
        // Settings that can't be saved (config.json couldn't be read at
        // startup): a key kept only in memory would be undone by the next
        // start, which brings back the link the user meant to retire.
        let app = test_app();
        let key = "00112233445566778899aabbccddeeff";
        let mut settings = UserConfig::unsaveable();
        settings.web_secret = Some(key.into());
        *app.user_config.lock().unwrap() = settings;
        app.set_web_ui_enabled(true).unwrap();
        let link = app.web_link().expect("a link while on");
        let err = app.new_web_link().unwrap_err();
        // Nothing changed: the same link, its key still let in, and the
        // settings still hold it, so a later save can't store a key the
        // window never showed.
        assert_eq!(app.web_link().as_deref(), Some(link.as_str()));
        assert!(app.web_access.path_key_ok(key));
        assert_eq!(app.user_config.lock().unwrap().web_secret.as_deref(), Some(key));
        // The window shows this after "Couldn't make a new link: ". It says
        // the old link still works, and names no key.
        assert!(err.contains("couldn't be saved") && err.ends_with("The current link still works."), "{err}");
        assert!(!err.as_bytes().windows(32).any(|w| w.iter().all(u8::is_ascii_hexdigit)), "{err}");
    }

    #[test]
    fn a_stored_web_secret_is_used_and_an_unusable_one_replaced() {
        let app = test_app();
        let key = "00112233445566778899aabbccddeeff";
        app.user_config.lock().unwrap().web_secret = Some(key.into());
        app.set_web_ui_enabled(true).unwrap();
        assert_eq!(app.web_link(), Some(format!("http://192.168.1.10:8080/r/{key}/")));
        for bad in ["", "short", "zz112233445566778899aabbccddeeff"] {
            let app = test_app();
            app.user_config.lock().unwrap().web_secret = Some(bad.into());
            app.set_web_ui_enabled(true).unwrap();
            let stored = app.user_config.lock().unwrap().web_secret.clone().unwrap();
            assert!(WebSecret::parse(&stored).is_some(), "{bad:?} became {stored:?}");
            assert!(app.web_access.path_key_ok(&stored));
        }
    }

    #[test]
    fn the_web_ui_takes_the_key_web_link_stored_while_the_app_ran() {
        // The app runs with its web UI off and no key. `--web-link`, a
        // process of its own, stores one and prints the link; the app saves
        // a setting; then the web UI is turned on in the window.
        let dir = std::env::temp_dir().join(format!("sts-app-web-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let app = test_app();
        *app.user_config.lock().unwrap() = UserConfig::at_path(path.clone());
        let printed = web_access::link_from_settings(
            "192.168.1.10",
            Some(8080),
            || UserConfig::load_from(&path),
            |c| c.save_to(&path),
        )
        .unwrap();
        app.dismiss_onboarding();
        app.set_web_ui_enabled(true).unwrap();
        assert_eq!(app.web_link().as_deref(), Some(printed.as_str()));
        // The file holds that key and the app's setting.
        let disk = UserConfig::load_from(&path);
        assert_eq!(disk.web_secret, app.web_access.secret_hex());
        assert!(disk.onboarding_dismissed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whatever a receiver answers to pair-verify, the outcome only says
    /// what to tell the user; nothing in it can delete the stored pairing.
    #[test]
    fn ap2_failures_map_to_their_pin_reasons() {
        let addr = ip("192.168.1.30");
        assert!(matches!(
            ap2_attempt_error(Ap2StartError::NeedsPin, addr),
            AttemptError::NeedsPin(PinReason::Required)
        ));
        match ap2_attempt_error(Ap2StartError::PairingNotProven(anyhow!("pair-verify M1 → 400 Bad Request")), addr) {
            AttemptError::NeedsPin(PinReason::NotProven { addr: a, detail }) => {
                assert_eq!(a, addr);
                assert!(detail.contains("400"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            ap2_attempt_error(Ap2StartError::PairingRefused(anyhow!("M4 error 2")), addr),
            AttemptError::NeedsPin(PinReason::Refused)
        ));
        assert!(matches!(
            ap2_attempt_error(Ap2StartError::Other(anyhow!("timed out")), addr),
            AttemptError::Other(m) if m.contains("timed out")
        ));
    }

    /// A receiver's answer can run to a MiB; the window shows its start.
    #[test]
    fn a_long_receiver_answer_is_cut_short_in_the_window() {
        let body = "é".repeat(1 << 20);
        let e = anyhow!("pair-verify M1 → 400 Bad Request (body: {body})");
        let reason = match ap2_attempt_error(Ap2StartError::PairingNotProven(e), ip("192.168.1.30")) {
            AttemptError::NeedsPin(r @ PinReason::NotProven { .. }) => r,
            other => panic!("{other:?}"),
        };
        let PinReason::NotProven { detail, .. } = &reason else { unreachable!() };
        assert_eq!(detail.chars().count(), RECEIVER_DETAIL_CHARS + 1);
        assert!(
            detail.starts_with("pair-verify M1 → 400 Bad Request (body: é") && detail.ends_with("é…"),
            "{detail}"
        );
        let shown = pin_pairing_message("Den TV", &reason, true);
        assert!(shown.chars().count() < 3 * RECEIVER_DETAIL_CHARS, "{} chars", shown.chars().count());
        assert_eq!(
            clip_chars("pair-verify M1 → 400 Bad Request", RECEIVER_DETAIL_CHARS),
            "pair-verify M1 → 400 Bad Request"
        );
        assert_eq!(clip_chars("abc", 3), "abc");
        assert_eq!(clip_chars("abcd", 3), "abc…");
    }

    /// Each reason reads differently, and says what happens next: the PIN
    /// on screen when the ceremony is starting, where to start it when it
    /// can't (web API, tray, reconnects).
    #[test]
    fn pin_messages_say_why_and_what_next() {
        let not_proven = PinReason::NotProven {
            addr: ip("192.168.1.30"),
            detail: "pair-verify M1 → 400 Bad Request".into(),
        };
        let damaged = PinReason::Damaged("controller seed: bad hex at offset 4".into());
        let m = |r: &PinReason, i: bool| pin_pairing_message("Den TV", r, i);

        assert_eq!(
            m(&PinReason::Required, true),
            "Den TV needs one-time pairing — enter the PIN shown on its screen."
        );
        assert!(m(&PinReason::Required, false).contains("open the Stream To Speaker window"));

        let shown = m(&not_proven, true);
        assert!(
            shown.contains("192.168.1.30") && shown.contains("400") && shown.contains("stored pairing is kept"),
            "{shown}"
        );
        assert!(shown.contains("if not, cancel"), "{shown}");
        assert!(m(&not_proven, false).contains("If Den TV was reset, open the Stream To Speaker window"));

        let refused = m(&PinReason::Refused, true);
        assert!(
            refused.contains("no longer accepts this PC's pairing")
                && refused.ends_with("enter the PIN shown on its screen."),
            "{refused}"
        );
        assert!(m(&PinReason::Refused, false).ends_with("click it in the speaker list."));

        let broken = m(&damaged, false);
        assert!(broken.contains("damaged") && broken.contains("controller seed"), "{broken}");
    }

    /// Stored PIN pairing credentials (only parsed when connecting).
    fn some_pairing(tag: &str) -> PairingCredentials {
        PairingCredentials {
            controller_id: format!("ctl-{tag}"),
            controller_seed_hex: "11".repeat(32),
            accessory_id: format!("acc-{tag}"),
            accessory_ltpk_hex: "22".repeat(32),
        }
    }

    /// The way out of a stored pairing goes with the device that holds it:
    /// its settings and the reports of its PIN pairing failing offer to
    /// forget it whichever speaker is saved (another one, or none after
    /// Forget saved), and only while a pairing is stored.
    #[test]
    fn forgetting_a_pairing_is_offered_for_the_device_that_holds_it() {
        let app = test_app();
        let (den, kitchen) = ("airplay:DEN", "airplay:KITCHEN");
        {
            let mut uc = app.user_config.lock().unwrap();
            uc.airplay_pairings.insert(den.into(), some_pairing("den"));
            uc.last_speaker_id = Some("uuid:RINCON_000E58000001".into());
        }
        assert!(app.has_airplay_pairing(den));
        assert!(!app.has_airplay_pairing(kitchen));
        app.user_config.lock().unwrap().last_speaker_id = None;
        assert!(app.has_airplay_pairing(den));

        let hint = forget_pairing_hint("Den TV", app.has_airplay_pairing(den));
        assert!(
            hint.starts_with(" If Den TV no longer asks for device verification")
                && hint.ends_with("⚙ next to it in the speaker list → Forget pairing."),
            "{hint}"
        );
        assert_eq!(forget_pairing_hint("Kitchen", app.has_airplay_pairing(kitchen)), "");
    }

    #[test]
    fn a_silent_speaker_output_has_no_song_title_to_forward() {
        let song = crate::now_playing::NowPlaying { title: "Song".into(), ..Default::default() };
        let playing = TitleSource::from_report(Some("Spotify.exe".into()), Some(true), Some(song));
        assert!(title_to_send(&[playing], &[]).is_none(), "a silent output still has a song title");
    }

    #[test]
    fn titles_require_the_music_players_own_sound_for_every_supported_app() {
        for name in MUSIC_APPS {
            let track = crate::now_playing::NowPlaying { title: "Song".into(), ..Default::default() };
            let source = TitleSource::from_report(Some(name.to_string()), Some(true), Some(track.clone()));
            let sources = std::slice::from_ref(&source);
            assert_eq!(title_to_send(sources, &[format!("{name}.exe")]), Some(track));
            for apps in [vec![], vec![format!("{name}-helper.exe")], vec!["browser".into(), name.to_string()]] {
                assert_eq!(title_to_send(sources, &apps), None, "{name}: {apps:?}");
            }
        }
    }

    /// Song titles go only from music apps that play, and never while
    /// another app's sound plays too: a browser's title never goes out.
    #[test]
    fn browser_titles_never_go_out() {
        let track = |t: &str| crate::now_playing::NowPlaying { title: t.into(), artist: "A".into(), album: "B".into() };
        let source = |app: Option<&str>, playing, t: &str| TitleSource::from_report(app.map(Into::into), playing, Some(track(t)));
        let spotify = source(Some("Spotify.exe"), Some(true), "Song");
        assert_eq!(title_to_send(&[spotify.clone()], &["Spotify.exe".into()]), Some(track("Song")));
        for browser in ["chrome.exe", "msedge.exe", "firefox.exe", "C:\\Program Files\\Opera\\opera.exe", "brave"] {
            assert_eq!(title_to_send(&[source(Some(browser), Some(true), "A video")], &[]), None, "{browser}");
        }
        for video in ["vlc.exe", "Microsoft.ZuneVideo", "mpc-hc64.exe", "Netflix"] {
            assert_eq!(title_to_send(&[source(Some(video), Some(true), "A film")], &[]), None, "{video}");
        }
        // An app Windows doesn't name: nothing.
        assert_eq!(title_to_send(&[source(None, Some(true), "Song")], &[]), None);
        for status in [Some(false), None] {
            assert_eq!(title_to_send(&[source(Some("Spotify.exe"), status, "Song")], &[]), None);
        }
        // A browser first and Spotify playing: Spotify's.
        assert_eq!(
            title_to_send(&[source(Some("chrome.exe"), Some(true), "A video"), spotify], &["Spotify.exe".into()]),
            Some(track("Song"))
        );
        assert!(is_music_app("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"));
        // A Store app's media session and its own program's sound are one
        // app: Apple Music's title goes out while only Apple Music sounds.
        let apple = source(Some("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"), Some(true), "Song");
        assert_eq!(title_to_send(&[apple.clone()], &["applemusic".into()]), Some(track("Song")));
        assert_eq!(title_to_send(&[apple], &["applemusic".into(), "tidal".into()]), None);
        assert!(is_music_app("C:\\Users\\x\\AppData\\Roaming\\Spotify\\Spotify.exe"));
        assert!(!is_music_app(""));
    }

    /// An AirPlay speaker, whose level can't be read, starts at the level
    /// last set from this PC within three hours, later at no more than 30;
    /// the first time at 25; never above its maximum from this PC.
    #[test]
    fn airplay_starts_at_most_at_30_after_three_hours() {
        let now = 1_800_000_000;
        let hours = |h: u64| now - h * 3600;
        assert_eq!(start_level(Some(70), Some(hours(1)), now, None), 70);
        assert_eq!(start_level(Some(70), Some(hours(3)), now, None), 70);
        assert_eq!(start_level(Some(70), Some(hours(3) - 1), now, None), LEVEL_LATER_AT_MOST);
        assert_eq!(start_level(Some(20), Some(hours(30)), now, None), 20, "the lower of the two");
        assert_eq!(start_level(Some(70), None, now, None), LEVEL_LATER_AT_MOST, "a level of unknown age is old");
        assert_eq!(start_level(None, None, now, None), crate::engine::place::numbers::LEVEL_FIRST);
        assert_eq!(start_level(Some(70), Some(hours(1)), now, Some(40)), 40);
        assert_eq!(start_level(None, None, now, Some(10)), 10);
        // From the stored settings.
        let app = test_app();
        let mut s = app.speaker_settings("airplay:AA");
        s.level = Some(64);
        s.level_at = Some(unix_seconds() - 600);
        app.set_speaker_settings("airplay:AA", s.clone());
        assert_eq!(app.airplay_start_volume("airplay:AA"), (64, None));
        s.level_at = Some(unix_seconds() - 4 * 3600);
        app.set_speaker_settings("airplay:AA", s.clone());
        assert_eq!(app.airplay_start_volume("airplay:AA"), (30, Some(100)));
        s.volume_limit = Some(20);
        app.set_speaker_settings("airplay:AA", s);
        assert_eq!(app.airplay_start_volume("airplay:AA"), (20, Some(20)));
    }

    /// An app with AirPlay discovery, on in-memory settings.
    fn airplay_test_app() -> (Arc<App>, Arc<AirPlayDiscoveryState>) {
        airplay_test_app_with(AirPlayDiscoveryState::new())
    }

    fn airplay_test_app_with(discovery: Arc<AirPlayDiscoveryState>) -> (Arc<App>, Arc<AirPlayDiscoveryState>) {
        // Never the settings of whoever runs the tests; no `--advertise-ip`,
        // so each receiver gets this PC's address toward it.
        let app = App::with_settings(
            AppConfig { advertise_ip: None, ..App::test_config() },
            UserConfig::in_memory(),
            None,
            Some(discovery.clone()),
        );
        (app, discovery)
    }

    const KITCHEN: &str = "airplay:B8E93735AC11";
    const KITCHEN_2: &str = "airplay:B8E93735AC11/b8e93735ac11@kitchen 2._raop._tcp.local.";

    #[test]
    fn an_offered_volume_limit_applies_to_the_second_airplay_receiver() {
        use crate::settings::{Act, SettingsPort, real::AppSettings};
        let (app, _) = airplay_test_app_with(conflict_discovery());
        let port = AppSettings::new(app);
        let second = port.speaker(KITCHEN_2).expect("the second receiver is listed");
        if second.volume_limit.is_some() {
            port.act(Act::VolumeLimit(KITCHEN_2.into(), 27));
            assert_eq!(port.speaker(KITCHEN_2).unwrap().volume_limit, Some(27),
                "the second receiver offers a volume limit but discards the edit");
        }
    }

    /// A page, a guide and a start-up line offer an action only where it
    /// can be carried out. A second receiver that announces Kitchen's
    /// identity keeps no settings, so its page offers none; Kitchen's page
    /// offers them, and they hold. A run without a window names the
    /// controls that are on in it, or else how to start it with a speaker.
    #[test]
    fn an_action_is_offered_only_where_it_can_be_carried_out() {
        use crate::settings::{Act, SettingsPort, real::AppSettings};
        let (app, _) = airplay_test_app_with(conflict_discovery());
        let port = AppSettings::new(app);
        let offered = |id: &str| {
            let page = port.speaker(id).unwrap_or_else(|| panic!("{id} is listed"));
            (page.volume_limit, page.tone, page.song_titles, page.show_as, page.can_hide)
        };
        assert_eq!(offered(KITCHEN_2), (None, None, None, None, false), "nothing that would have to be kept");
        for act in [Act::VolumeLimit(KITCHEN_2.into(), 27), Act::ShowAs(KITCHEN_2.into(), "Den".into()), Act::HideSpeaker(KITCHEN_2.into())] {
            port.act(act);
        }
        assert_eq!(offered(KITCHEN_2), (None, None, None, None, false), "and nothing was kept");
        assert!(!port.speakers().hidden.iter().any(|row| row.id == KITCHEN_2), "it stays in the list");
        let first = port.speaker(KITCHEN).expect("Kitchen is listed");
        assert!(first.volume_limit.is_some() && first.tone.is_some() && first.show_as.is_some() && first.can_hide);
        port.act(Act::VolumeLimit(KITCHEN.into(), 27));
        assert_eq!(port.speaker(KITCHEN).unwrap().volume_limit, Some(27), "Kitchen's own limit holds");

        for (web_ui, api) in [(false, false), (true, false), (false, true), (true, true)] {
            let hint = App::pick_hint(web_ui, api);
            assert!(!hint.contains("GUI"), "a run without a window has none: {hint}");
            assert_eq!(hint.contains("pick one with the web UI"), web_ui, "{hint}");
            assert_eq!(hint.contains("POST /api/select"), api, "{hint}");
            assert_eq!(hint.contains("--player") && hint.contains("--web"), !web_ui && !api, "{hint}");
        }
        let app = test_app();
        assert!(!app.is_web_ui_enabled() && app.headless_pick_hint().contains("--player"), "both controls start off");
        app.set_web_ui_enabled(true).unwrap();
        assert_eq!(app.headless_pick_hint(), "pick one with the web UI");
    }

    /// Discovery on 192.168.1.0/24 that has a speaker (Kitchen, with an
    /// AirPlay 2 record) and a newcomer claiming its MAC at the same
    /// address and one more.
    fn conflict_discovery() -> Arc<AirPlayDiscoveryState> {
        use mdns_sd::ServiceInfo;
        let d = AirPlayDiscoveryState::with_lan(crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]));
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", "0,1"), ("cn", "0,1")][..];
        d.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC11@Kitchen", "k.local.", "192.168.1.65", 5000, txt).unwrap());
        d.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC11@Kitchen 2", "e.local.", "192.168.1.65,192.168.1.66", 6666, txt).unwrap());
        let ap2 = crate::airplay::discovery::AIRPLAY_SERVICE;
        let ap2_txt = &[("deviceid", "B8:E9:37:35:AC:11"), ("features", "0x445F8A00,0x1C340")][..];
        d.ingest_for_tests(ap2, &ServiceInfo::new(ap2, "Kitchen", "k.local.", "192.168.1.65", 7000, ap2_txt).unwrap());
        Arc::new(d)
    }

    /// A newcomer is sent nothing stored for the speaker: not under its own
    /// id, and not when its record carries the speaker's plain id (the
    /// gate asks the record). The speaker itself is.
    #[test]
    fn a_newcomer_never_gets_the_stored_password() {
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        let rx = FakeRaop::start(|req| match req.header("Authorization") {
            None => Answer::Reply(Reply::status(401, "Unauthorized").header("WWW-Authenticate", "Digest realm=\"raop\", nonce=\"1\"")),
            Some(_) => Answer::Normal,
        });
        let (app, _discovery) = airplay_test_app();
        let mut incumbent = crate::airplay::raop_transcripts::receiver(&rx, "0D0000000001", &[0, 1]);
        incumbent.raop.instance = Some("0d0000000001@speaker._raop._tcp.local.".into());
        app.user_config.lock().unwrap().airplay_passwords.insert(incumbent.stable_id(), "hunter2".into());
        let mut newcomer = incumbent.clone();
        newcomer.raop.instance = Some("0d0000000001@speaker 2._raop._tcp.local.".into());
        newcomer.raop.newcomer = true;
        let mut newcomer_plain_id = incumbent.clone();
        newcomer_plain_id.raop.instance = None;
        newcomer_plain_id.raop.newcomer = true;
        assert_eq!(newcomer_plain_id.stable_id(), incumbent.stable_id());

        for n in [newcomer, newcomer_plain_id] {
            assert!(app.start_airplay_one(Transport::RaopLegacy, n, ip("127.0.0.1"), &app.hub).is_err());
        }
        assert!(rx.requests().iter().all(|r| r.header("Authorization").is_none()), "{:?}", rx.lines());

        match app.start_airplay_one(Transport::RaopLegacy, incumbent, ip("127.0.0.1"), &app.hub) {
            Ok(s) => s.stop(),
            Err(_) => panic!("the incumbent connects with its password"),
        }
        assert!(rx.requests().iter().any(|r| r.header("Authorization").is_some()));
    }

    /// Nothing is stored under a newcomer's id (`airplay:<MAC>/<instance>`),
    /// also once its conflict has ended and the record left is no longer
    /// marked: such an id only ever names a newcomer, and nothing would
    /// read or remove what was stored under it.
    #[test]
    fn nothing_is_stored_under_a_newcomers_id() {
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        discovery.remove_for_tests(crate::airplay::discovery::RAOP_SERVICE, "B8E93735AC11@Kitchen._raop._tcp.local.");
        assert!(!discovery.find_by_id(KITCHEN_2).unwrap().is_newcomer(), "the conflict has ended");
        app.set_airplay_password(KITCHEN_2, "typed-after-conflict");
        app.set_speaker_settings(KITCHEN_2, SpeakerSettings { hidden: true, ..Default::default() });
        app.store_airplay_pairing(KITCHEN_2, some_pairing("kitchen-2"));
        let uc = app.user_config.lock().unwrap();
        assert!(uc.airplay_passwords.is_empty() && uc.speaker_settings.is_empty() && uc.airplay_pairings.is_empty());
        let written = serde_json::to_string(&*uc).unwrap();
        assert!(!written.contains("typed-after-conflict") && !written.contains("kitchen 2"), "{written}");
    }

    /// Whether a typed password is kept or used for one connection is
    /// decided when the dialog opens. When the conflict ends while it is
    /// open (the speaker's own announcement goes, the instance left is no
    /// longer marked), what is typed for the second claimant is still
    /// used for that one connection, and is not in the settings or in
    /// what a save would write.
    #[test]
    fn a_password_typed_as_the_conflict_ends_is_for_that_connection_only() {
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        app.user_config.lock().unwrap().airplay_passwords.insert(KITCHEN.into(), "hunter2".into());
        let dialog = app.password_dialog(KITCHEN_2, "Kitchen 2");
        assert!(dialog.one_session);
        discovery.remove_for_tests(crate::airplay::discovery::RAOP_SERVICE, "B8E93735AC11@Kitchen._raop._tcp.local.");
        let left = discovery.find_by_id(KITCHEN_2).unwrap();
        assert!(!left.is_newcomer());
        app.enter_airplay_password(&dialog, "typed-after-conflict").unwrap();
        {
            let uc = app.user_config.lock().unwrap();
            assert_eq!(uc.airplay_passwords.values().collect::<Vec<_>>(), ["hunter2"]);
            assert!(!serde_json::to_string(&*uc).unwrap().contains("typed-after-conflict"));
        }
        // The connect the dialog starts uses it, and only that one.
        assert_eq!(app.airplay_password_for(&left), (Some("typed-after-conflict".into()), true));
        assert_eq!(app.airplay_password_for(&left), (Some("hunter2".into()), false));
    }

    /// When the entry the dialog was opened for has gone by the time the
    /// person confirms, nothing is stored or kept, nothing is connected,
    /// and they are told what to do.
    #[test]
    fn a_password_for_an_entry_that_has_gone_is_not_kept() {
        use mdns_sd::ServiceInfo;
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", "0,1"), ("cn", "0,1"), ("pw", "true")][..];
        discovery.ingest_for_tests(raop, &ServiceInfo::new(raop, "0D0000000009@Den", "d.local.", "192.168.1.70", 5000, txt).unwrap());
        let dialogs = [app.password_dialog(KITCHEN_2, "Kitchen 2"), app.password_dialog("airplay:0D0000000009", "Den")];
        assert_eq!(dialogs.iter().map(|d| d.one_session).collect::<Vec<_>>(), [true, false]);
        discovery.remove_for_tests(raop, "B8E93735AC11@Kitchen 2._raop._tcp.local.");
        discovery.remove_for_tests(raop, "0D0000000009@Den._raop._tcp.local.");
        for d in &dialogs {
            let err = app.submit_password_dialog(d, "typed-for-a-gone-one").expect_err("not taken");
            assert_eq!(
                err,
                format!(
                    "Couldn't connect: “{}” is no longer in the speaker list, and the password you typed wasn't kept. \
                     When it's back in the list, pick it and enter the password again.",
                    d.name
                )
            );
        }
        assert!(app.connecting_to().is_none());
        assert!(app.typed_airplay_passwords.lock().unwrap().is_empty());
        let uc = app.user_config.lock().unwrap();
        assert!(uc.airplay_passwords.is_empty());
        assert!(!serde_json::to_string(&*uc).unwrap().contains("typed-for-a-gone-one"));
    }

    /// A connect that ends late leaves a password typed after it began to
    /// the connect it was typed for.
    #[test]
    fn the_end_of_a_connect_leaves_a_password_typed_since_it_began() {
        let app = test_app();
        let typed = |app: &App| app.typed_airplay_passwords.lock().unwrap().len();
        app.keep_typed_password("airplay:AA", "for the first connect");
        let first_began = app.typed_passwords.load(Ordering::Acquire);
        app.keep_typed_password("airplay:AA", "for the second connect");
        let second_began = app.typed_passwords.load(Ordering::Acquire);
        app.forget_typed_password_before("airplay:AA", first_began);
        assert_eq!(typed(&app), 1);
        app.forget_typed_password_before("airplay:AA", second_began);
        assert_eq!(typed(&app), 0);
    }

    /// A password typed for one connection doesn't outlive the connect it
    /// was typed for, even one that never got as far as using it.
    #[test]
    fn a_typed_password_is_forgotten_when_its_connect_ends() {
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        let dialog = app.password_dialog(KITCHEN_2, "Kitchen 2");
        app.enter_airplay_password(&dialog, "typed").unwrap();
        // Gone before the connect looks it up, so nothing is contacted.
        discovery.remove_for_tests(crate::airplay::discovery::RAOP_SERVICE, "B8E93735AC11@Kitchen 2._raop._tcp.local.");
        app.select_speaker_async(KITCHEN_2);
        let until = Instant::now() + Duration::from_secs(10);
        while app.connecting_to().is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.connecting_to().is_none());
        assert!(app.typed_airplay_passwords.lock().unwrap().is_empty());
    }

    /// A password typed for a newcomer is used for its next connect and
    /// not stored; the speaker's stored password stays the speaker's.
    #[test]
    fn a_password_typed_for_a_newcomer_is_used_once_and_not_stored() {
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        let rx = FakeRaop::start(|req| match req.header("Authorization") {
            None => Answer::Reply(Reply::status(401, "Unauthorized").header("WWW-Authenticate", "Digest realm=\"raop\", nonce=\"1\"")),
            Some(_) => Answer::Normal,
        });
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        assert!(discovery.find_by_id(KITCHEN_2).unwrap().is_newcomer());
        app.user_config.lock().unwrap().airplay_passwords.insert(KITCHEN.into(), "hunter2".into());

        // The window's password dialog stores what was typed, then connects.
        app.set_airplay_password(KITCHEN_2, "typed");
        assert!(!app.user_config.lock().unwrap().airplay_passwords.contains_key(KITCHEN_2));

        // The newcomer's record, pointed at the test receiver.
        let mut newcomer = crate::airplay::raop_transcripts::receiver(&rx, "B8E93735AC11", &[0, 1]);
        newcomer.raop.instance = Some("b8e93735ac11@kitchen 2._raop._tcp.local.".into());
        newcomer.raop.newcomer = true;
        assert_eq!(newcomer.stable_id(), KITCHEN_2);
        match app.start_airplay_one(Transport::RaopLegacy, newcomer.clone(), ip("127.0.0.1"), &app.hub) {
            Ok(s) => s.stop(),
            Err(_) => panic!("the typed password is used"),
        }
        let auth: Vec<_> = rx.requests().iter().filter_map(|r| r.header("Authorization").map(str::to_string)).collect();
        assert!(!auth.is_empty());
        // Only for that connect.
        let before = rx.requests().len();
        assert!(app.start_airplay_one(Transport::RaopLegacy, newcomer, ip("127.0.0.1"), &app.hub).is_err());
        assert!(rx.requests()[before..].iter().all(|r| r.header("Authorization").is_none()));
        assert_eq!(app.user_config.lock().unwrap().airplay_passwords.len(), 1);
    }

    /// A speaker that asks for a password it never announced gets the
    /// password dialog on the next pick, as one that announces it does.
    #[test]
    fn a_speaker_that_asks_for_a_password_gets_the_dialog_next_time() {
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        let rx = FakeRaop::start(|_| {
            Answer::Reply(Reply::status(401, "Unauthorized").header("WWW-Authenticate", "Digest realm=\"raop\", nonce=\"1\""))
        });
        let (app, _discovery) = airplay_test_app();
        let r = crate::airplay::raop_transcripts::receiver(&rx, "0D0000000005", &[0, 1]);
        let id = r.stable_id();
        assert!(!app.is_password_protected(&id));
        let err = match app.start_airplay_one(Transport::RaopLegacy, r, ip("127.0.0.1"), &app.hub) {
            Err(AttemptError::Other(e)) => e,
            _ => panic!("refused"),
        };
        assert!(err.starts_with("Test Speaker asks for its AirPlay password."), "{err}");
        assert!(app.is_password_protected(&id));
    }

    /// A receiver with an AirPlay 2 path whose AirPlay 1 record the app
    /// always took for unsupported (`et` with 4 but not 0 or 1, no `cn`,
    /// no `et`) is still played over AirPlay 2 only, as before: the
    /// lenient readings of those records are for receivers without
    /// AirPlay 2.
    #[test]
    fn airplay_2_receivers_keep_their_routing() {
        let (app, _discovery) = airplay_test_app();
        let ap2 = |et: Vec<u8>, cn: Vec<u8>| {
            let mut r = crate::airplay::raop_transcripts::receiver_at(ip("192.168.1.5"), 5000, "0D0000000010", &et);
            r.codecs = cn;
            r.features = Some(crate::airplay::discovery::FEAT_AUDIO | crate::airplay::discovery::FEAT_TRANSIENT_PAIRING);
            r.airplay_port = Some(7000);
            r
        };
        for (et, cn) in [(vec![4], vec![0, 1]), (vec![4, 5], vec![0, 1]), (vec![0, 4], vec![]), (vec![], vec![0, 1])] {
            let r = ap2(et.clone(), cn.clone());
            let attempts: Vec<Transport> = app.airplay_attempts(&r, None).into_iter().map(|(t, _)| t).collect();
            assert_eq!(attempts, [Transport::AirPlay2], "et {et:?} cn {cn:?}");
        }
        // A record the app has always played keeps its AirPlay 1 attempt
        // first.
        let attempts: Vec<Transport> = app.airplay_attempts(&ap2(vec![0, 4], vec![0, 1]), None).into_iter().map(|(t, _)| t).collect();
        assert_eq!(attempts, [Transport::RaopLegacy, Transport::AirPlay2]);
    }

    /// Discovery holding one speaker, Den, that offers AirPlay 1 (`et`) and
    /// AirPlay 2 with PTP and the buffered stream, as model `model`
    /// announcing `srcvers`.
    fn den_discovery(model: &str, et: &str, srcvers: &str) -> Arc<AirPlayDiscoveryState> {
        use mdns_sd::ServiceInfo;
        let d = AirPlayDiscoveryState::with_lan(crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]));
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", et), ("cn", "0,1"), ("vs", srcvers)][..];
        d.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC21@Den", "d.local.", "192.168.1.70", 5000, txt).unwrap());
        let ap2 = crate::airplay::discovery::AIRPLAY_SERVICE;
        let ap2_txt = &[
            ("deviceid", "B8:E9:37:35:AC:21"),
            ("features", "0x445F8A00,0x1C340"),
            ("model", model),
            ("srcvers", srcvers),
        ][..];
        d.ingest_for_tests(ap2, &ServiceInfo::new(ap2, "Den", "d.local.", "192.168.1.70", 7000, ap2_txt).unwrap());
        Arc::new(d)
    }

    const DEN: &str = "airplay:B8E93735AC21";

    fn order(app: &App, discovery: &AirPlayDiscoveryState) -> Vec<Transport> {
        let den = discovery.find_by_id(DEN).expect("Den is listed");
        app.airplay_attempts(&den, Some(discovery)).into_iter().map(|(t, _)| t).collect()
    }

    /// Apple TVs and HomePods that offer AirPlay 2 are tried over it first,
    /// by what they announce, with AirPlay 1 after it; another receiver
    /// keeps AirPlay 1 first. The longer delay of an Apple TV that went
    /// AirPlay 1 first before stays the realtime stream, as it was over
    /// AirPlay 1. A newly discovered AP2-only Apple TV also uses type 96.
    #[test]
    fn apple_tvs_and_homepods_that_offer_airplay_2_get_it_first() {
        use crate::airplay::Transport::{AirPlay2, RaopLegacy};
        use crate::delay::{engine::airplay_kind, Kind};
        for (model, want) in [("AppleTV11,1", [AirPlay2, RaopLegacy]), ("AudioAccessory5,1", [AirPlay2, RaopLegacy]), ("One", [RaopLegacy, AirPlay2])] {
            let discovery = den_discovery(model, "0,1", "1005.13.2");
            let (app, _) = airplay_test_app_with(discovery.clone());
            assert_eq!(order(&app, &discovery), want, "{model}");
        }
        for (et, stored, buffered_on_steady) in [("0,1", false, false), ("4", false, false), ("4", true, true)] {
            let discovery = den_discovery("AppleTV11,1", et, "1005.13.2");
            let (app, _) = airplay_test_app_with(discovery.clone());
            let apple_tv = discovery.find_by_id(DEN).unwrap();
            if stored {
                app.user_config.lock().unwrap().speaker_settings.entry(DEN.into()).or_default().delay_choice = Some(crate::delay::DelayChoice::Steady);
            }
            assert_eq!(
                airplay_kind(&apple_tv, &app.airplay_route(&apple_tv)),
                Kind::AirPlay { buffered_on_steady, family: crate::delay::Family::AppleTv },
                "et={et}"
            );
        }
    }

    /// What a person says of AirPlay 1 on a speaker other than an Apple TV
    /// or a HomePod doesn't change its order or its longer delay's stream:
    /// a Sonos stays on AirPlay 1 first.
    #[test]
    fn a_person_finding_airplay_1_silent_leaves_other_speakers_order_alone() {
        use crate::airplay::record::{AirPlayWay, Heard};
        use crate::airplay::Transport::{AirPlay2, RaopLegacy};
        use crate::delay::{engine::airplay_kind, Kind};
        let discovery = den_discovery("One", "0,1", "366.0");
        let (app, _) = airplay_test_app_with(discovery.clone());
        let den = discovery.find_by_id(DEN).unwrap();
        app.record_heard(DEN, AirPlayWay::AIRPLAY1, Heard::Silent);
        assert!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY1).unwrap().silent_on(den.firmware.as_deref()));
        assert_eq!(order(&app, &discovery), [RaopLegacy, AirPlay2]);
        assert_eq!(airplay_kind(&den, &app.airplay_route(&den)), Kind::AirPlay { buffered_on_steady: false, family: crate::delay::Family::Sonos });
    }

    /// An Apple TV a person found silent over AirPlay 1 has AirPlay 2 first
    /// by its record, on the firmware it announced then, unless they said
    /// the same of AirPlay 2. While APPLE_DEVICES_AIRPLAY2_FIRST puts every
    /// Apple TV that offers AirPlay 2 first anyway, that shows only on one
    /// whose own announcement doesn't.
    #[test]
    fn an_apple_tv_a_person_found_silent_over_airplay_1_has_airplay_2_first_by_its_record() {
        use crate::airplay::record::{AirPlayWay, Heard};
        let discovery = den_discovery("AppleTV3,2", "0,1", "366.0");
        let (app, _) = airplay_test_app_with(discovery.clone());
        let mut apple_tv = discovery.find_by_id(DEN).unwrap();
        apple_tv.features = Some(crate::airplay::discovery::FEAT_AUDIO);
        assert!(!apple_tv.airplay2_first() && !app.airplay_route(&apple_tv).airplay2_first);
        app.record_heard(DEN, AirPlayWay::AIRPLAY1, Heard::Silent);
        assert!(app.airplay_route(&apple_tv).airplay2_first);
        app.record_heard(DEN, AirPlayWay::AIRPLAY2_REALTIME, Heard::Silent);
        assert!(!app.airplay_route(&apple_tv).airplay2_first, "silent both ways");
        app.record_heard(DEN, AirPlayWay::AIRPLAY2_REALTIME, Heard::Plays);
        assert!(app.airplay_route(&apple_tv).airplay2_first);
        // The speaker announces another firmware: what was said was about
        // the one before.
        apple_tv.firmware = Some("airplay=377.0".into());
        assert!(!app.airplay_route(&apple_tv).airplay2_first);
    }

    /// What a person says they hear is kept for the speaker and the way,
    /// with its date and the firmware the speaker announces; what they say
    /// next replaces it. Nothing is kept under a newcomer's id.
    #[test]
    fn what_a_person_says_they_hear_is_kept_per_speaker_and_way() {
        use crate::airplay::record::{AirPlayWay, Heard};
        let discovery = den_discovery("One", "0,1", "366.0");
        let (app, _) = airplay_test_app_with(discovery);
        assert_eq!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_REALTIME), None);
        let before = crate::airplay::record::now_secs();
        app.record_heard(DEN, AirPlayWay::AIRPLAY2_REALTIME, Heard::Silent);
        let heard = app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_REALTIME).unwrap().heard.unwrap();
        assert_eq!((heard.says, heard.firmware.as_deref()), (Heard::Silent, Some("airplay=366.0")));
        assert!(heard.at >= before);
        app.record_heard(DEN, AirPlayWay::AIRPLAY2_REALTIME, Heard::Plays);
        assert_eq!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_REALTIME).unwrap().heard.map(|h| h.says), Some(Heard::Plays));
        assert_eq!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY1), None, "said of one way only");
        let newcomer = "airplay:B8E93735AC21/b8e93735ac21@den 2._raop._tcp.local.";
        app.record_heard(newcomer, AirPlayWay::AIRPLAY1, Heard::Silent);
        assert!(!app.user_config.lock().unwrap().speaker_settings.contains_key(newcomer));
    }

    /// What the bound session shows goes into its speaker's record, each
    /// fact once: the buffered stream it refused (and from then on the
    /// speaker gets the realtime stream on its longer delay), a speaker
    /// keeping its own clock while the session times its audio on this
    /// PC's, cleared once the speaker follows this PC's clock. Nothing is
    /// noted from a session to a newcomer, and nothing says that a speaker
    /// plays.
    #[test]
    fn what_a_session_shows_goes_into_its_speakers_record() {
        use crate::airplay::ap2_ptp::{PtpMasterClock, PtpTimeline};
        use crate::airplay::evidence::{AnchorWatch, EvidenceProbe, KEEPS_OWN_CLOCK_AFTER};
        use crate::airplay::record::{AirPlayWay, WayFailure};
        use crate::delay::{engine::airplay_kind, Kind};
        // Over AirPlay 2 only (`et` 4): Steady takes the buffered stream.
        let discovery = den_discovery("One", "4", "366.0");
        let (app, _) = airplay_test_app_with(discovery.clone());
        let den = discovery.find_by_id(DEN).unwrap();
        let bind_evidence = |probe: EvidenceProbe, own: bool| {
            *app.airplay_evidence.lock().unwrap() = Some(BoundEvidence {
                id: DEN.into(),
                number: app.session_number(),
                firmware: den.firmware.clone(),
                own,
                probe,
                noted: Noted::default(),
            });
        };
        let failure = |way| app.airplay_way_record(DEN, way).and_then(|w| w.failed).map(|f| f.why);
        assert_eq!(airplay_kind(&den, &app.airplay_route(&den)), Kind::AirPlay { buffered_on_steady: true, family: crate::delay::Family::Sonos });

        let requests = Arc::new(AtomicU32::new(0));
        bind_evidence(EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_REALTIME, requests.clone()).buffered_setup_refused(), false);
        app.learn_from_airplay_session();
        assert_eq!(failure(AirPlayWay::AIRPLAY2_BUFFERED), None, "a newcomer's session tells nothing");

        bind_evidence(EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_REALTIME, requests.clone()).buffered_setup_refused(), true);
        app.learn_from_airplay_session();
        assert_eq!(failure(AirPlayWay::AIRPLAY2_BUFFERED), Some(WayFailure::BufferedSetupRefused));
        assert!(app.airplay_route(&den).buffered_refused);
        assert_eq!(airplay_kind(&den, &app.airplay_route(&den)), Kind::AirPlay { buffered_on_steady: false, family: crate::delay::Family::Sonos });
        // The realtime stream the session went on with comes up: nothing
        // was noted against it, nothing is written.
        requests.store(crate::airplay::evidence::NTP_REQUESTS_FOR_FOLLOWING, Ordering::Release);
        app.learn_from_airplay_session();
        assert_eq!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_REALTIME), None);

        let watch = AnchorWatch::default();
        bind_evidence(EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_BUFFERED, requests.clone()).watching_anchor(watch.clone()), true);
        watch.refused();
        app.learn_from_airplay_session();
        assert_eq!(failure(AirPlayWay::AIRPLAY2_BUFFERED), Some(WayFailure::BufferedAnchorRefused));

        // A speaker that keeps its own clock while the session times its
        // audio on this PC's, until it asks for this PC's.
        let receiver: IpAddr = "192.168.1.70".parse().unwrap();
        let since = Instant::now().checked_sub(KEEPS_OWN_CLOCK_AFTER).unwrap();
        let timeline = PtpTimeline::new(PtpMasterClock::new(), 0x42).served_since(&[receiver], since);
        timeline.note_receiver_announce(receiver, 0x77);
        bind_evidence(EvidenceProbe::ptp(AirPlayWay::AIRPLAY2_REALTIME, timeline.clone(), false), true);
        app.learn_from_airplay_session();
        assert_eq!(failure(AirPlayWay::AIRPLAY2_REALTIME), Some(WayFailure::KeepsItsOwnClock));
        timeline.note_receiver_delay_req(receiver);
        app.learn_from_airplay_session();
        assert_eq!(failure(AirPlayWay::AIRPLAY2_REALTIME), None, "it follows this PC's clock now");
        assert_eq!(failure(AirPlayWay::AIRPLAY2_BUFFERED), Some(WayFailure::BufferedAnchorRefused));
        // Nothing in the record says the speaker plays.
        let record = app.speaker_settings(DEN).airplay_ways;
        assert!(record.iter().all(|w| w.heard.is_none()), "{record:?}");
    }

    /// A test app with Den over AirPlay 2 only (`et` 4, so Steady takes the
    /// buffered stream), and Den as discovery lists it.
    fn buffered_den() -> (Arc<App>, AirPlayRenderer) {
        let discovery = den_discovery("One", "4", "366.0");
        let (app, _) = airplay_test_app_with(discovery.clone());
        let den = discovery.find_by_id(DEN).unwrap();
        (app, den)
    }

    /// Bind `probe` as the evidence of a session to Den, the app's own
    /// speaker, under the current session number.
    fn bind_den_evidence(app: &App, den: &AirPlayRenderer, probe: crate::airplay::evidence::EvidenceProbe) {
        *app.airplay_evidence.lock().unwrap() = Some(BoundEvidence {
            id: DEN.into(),
            number: app.session_number(),
            firmware: den.firmware.clone(),
            own: true,
            probe,
            noted: Noted::default(),
        });
    }

    /// Den's record of the buffered stream: a failure `why`, last seen `at`.
    fn set_den_buffered_failure(app: &App, den: &AirPlayRenderer, why: crate::airplay::record::WayFailure, at: u64) {
        use crate::airplay::record::{Failed, Stream, WayRecord};
        let failed = Some(Failed { why, at, firmware: den.firmware.clone() });
        app.user_config.lock().unwrap().speaker_settings.entry(DEN.into()).or_default().airplay_ways =
            vec![WayRecord { transport: Transport::AirPlay2, stream: Stream::Buffered, heard: None, failed }];
    }

    /// A buffered session whose speaker keeps its own clock, while this PC
    /// doesn't have that clock yet, is still trying its anchors: nothing is
    /// noted against the buffered stream.
    #[test]
    fn a_buffered_session_whose_speaker_keeps_its_own_clock_notes_nothing() {
        use crate::airplay::ap2_ptp::{PtpMasterClock, PtpTimeline};
        use crate::airplay::evidence::{AnchorWatch, EvidenceProbe, KEEPS_OWN_CLOCK_AFTER};
        use crate::airplay::record::AirPlayWay;
        let (app, den) = buffered_den();
        let receiver: IpAddr = "192.168.1.70".parse().unwrap();
        let since = Instant::now().checked_sub(KEEPS_OWN_CLOCK_AFTER).unwrap();
        let timeline = PtpTimeline::new(PtpMasterClock::new(), 0x42).served_since(&[receiver], since);
        timeline.note_receiver_announce(receiver, 0x77);
        let probe = EvidenceProbe::general_path(AirPlayWay::AIRPLAY2_BUFFERED, timeline, false).watching_anchor(AnchorWatch::default());
        bind_den_evidence(&app, &den, probe);
        app.learn_from_airplay_session();
        assert_eq!(app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_BUFFERED), None, "its anchors are still being tried");
        assert!(!app.airplay_route(&den).buffered_refused);
    }

    /// Only the speaker's refusal of the buffered stream keeps it off that
    /// stream: another failure under the buffered way doesn't.
    #[test]
    fn only_a_refusal_of_the_buffered_stream_keeps_a_speaker_off_it() {
        use crate::airplay::record::{now_secs, WayFailure};
        let (app, den) = buffered_den();
        for (why, kept_off) in [
            (WayFailure::KeepsItsOwnClock, false),
            (WayFailure::BufferedSetupRefused, true),
            (WayFailure::BufferedAnchorRefused, true),
        ] {
            set_den_buffered_failure(&app, &den, why, now_secs());
            assert_eq!(app.airplay_route(&den).buffered_refused, kept_off, "{why:?}");
        }
    }

    #[test]
    fn a_temporary_setup_failure_keeps_buffered_playback_available() {
        use crate::airplay::{ap2_session::tests::evidence_after_a_temporary_buffered_setup_failure, record};
        let (app, den) = buffered_den();
        assert!(!app.airplay_route(&den).buffered_refused);
        bind_den_evidence(&app, &den, evidence_after_a_temporary_buffered_setup_failure());
        app.learn_from_airplay_session();
        // Reconnect the next day, still on the same firmware.
        let mut settings = app.speaker_settings(DEN);
        for way in &mut settings.airplay_ways {
            if let Some(failure) = &mut way.failed {
                failure.at = record::now_secs() - 24 * 60 * 60;
            }
        }
        app.set_speaker_settings(DEN, settings);
        assert!(!app.airplay_route(&den).buffered_refused, "yesterday's 503 still rules out buffered playback");
    }

    /// A refusal keeps the speaker off the buffered stream for
    /// BUFFERED_REFUSAL_KEPT_FOR from when it was last seen; then the
    /// stream is offered again, and a new refusal counts from then.
    #[test]
    fn a_refusal_keeps_a_speaker_off_the_buffered_stream_for_a_while() {
        use crate::airplay::evidence::{AnchorWatch, EvidenceProbe};
        use crate::airplay::record::{now_secs, AirPlayWay, WayFailure};
        let (app, den) = buffered_den();
        let now = now_secs();
        let kept_for = BUFFERED_REFUSAL_KEPT_FOR.as_secs();
        set_den_buffered_failure(&app, &den, WayFailure::BufferedAnchorRefused, now - kept_for + 60);
        assert!(app.airplay_route(&den).buffered_refused);
        set_den_buffered_failure(&app, &den, WayFailure::BufferedSetupRefused, now - kept_for - 60);
        assert!(!app.airplay_route(&den).buffered_refused, "refused too long ago");
        set_den_buffered_failure(&app, &den, WayFailure::BufferedAnchorRefused, now + kept_for + 60);
        assert!(!app.airplay_route(&den).buffered_refused, "a date that far ahead of the clock counts as old");
        // Offered again and refused again: kept again, from now.
        set_den_buffered_failure(&app, &den, WayFailure::BufferedAnchorRefused, now - kept_for - 60);
        let watch = AnchorWatch::default();
        let requests = Arc::new(AtomicU32::new(0));
        bind_den_evidence(&app, &den, EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_BUFFERED, requests).watching_anchor(watch.clone()));
        watch.refused();
        app.learn_from_airplay_session();
        assert!(app.airplay_route(&den).buffered_refused);
        let at = app.airplay_way_record(DEN, AirPlayWay::AIRPLAY2_BUFFERED).unwrap().failed.unwrap().at;
        assert!(at >= now, "{at} < {now}");
    }

    /// What a person said stays through what the app notes later: a session
    /// coming up on that way, on a view of the speaker that names more or
    /// fewer parts of its firmware, or a failure noted on it.
    #[test]
    fn what_a_person_said_stays_through_what_sessions_show() {
        use crate::airplay::evidence::EvidenceProbe;
        use crate::airplay::record::{AirPlayWay, Heard};
        let discovery = den_discovery("AudioAccessory5,1", "0,1", "366.0");
        let (app, _) = airplay_test_app_with(discovery.clone());
        let den = discovery.find_by_id(DEN).unwrap();
        app.record_heard(DEN, AirPlayWay::AIRPLAY1, Heard::Silent);
        let requests = Arc::new(AtomicU32::new(crate::airplay::evidence::NTP_REQUESTS_FOR_FOLLOWING));
        let richer = den.firmware.clone().map(|f| format!("{f} fw=p20.1"));
        *app.airplay_evidence.lock().unwrap() = Some(BoundEvidence {
            id: DEN.into(),
            number: app.session_number(),
            firmware: richer.clone(),
            own: true,
            probe: EvidenceProbe::ntp(AirPlayWay::AIRPLAY1, requests),
            noted: Noted::default(),
        });
        app.learn_from_airplay_session();
        let w = app.airplay_way_record(DEN, AirPlayWay::AIRPLAY1).expect("what was said is kept");
        assert!(w.silent_on(den.firmware.as_deref()) && w.silent_on(richer.as_deref()), "{w:?}");
        assert!(!w.silent_on(Some("airplay=377.0")));
    }

    /// Compare the figure with the sync packet on the wire for the RAOP families,
    /// a stored choice and an explicit Audio-Latency (including zero).
    #[test]
    fn an_airplay_1_receivers_default_and_figure_follow_what_it_announces() {
        use crate::airplay::discovery::RAOP_SERVICE;
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        use crate::delay::{DelayChoice, Family, FigureFrom};
        const ID: &str = "airplay:0C0000000051";
        // The latency of the first sync packet that reached `rx`, frames.
        let asked = |rx: &FakeRaop| -> Option<u32> {
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                let sync = rx.control_datagrams().into_iter().find(|d| d.len() == 20 && d[1] == 0xD4);
                if let Some(s) = sync {
                    let at = |i: usize| u32::from_be_bytes(s[i..i + 4].try_into().unwrap());
                    return Some(at(16).wrapping_sub(at(4)));
                }
                if Instant::now() >= until {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let connect = |txt: &[(&str, &str)], stored: Option<SpeakerSettings>, audio_latency: Option<&'static str>| {
            let rx = FakeRaop::start(move |req| match (req.method.as_str(), audio_latency) {
                ("RECORD", Some(frames)) => Answer::Reply(Reply::ok().header("Audio-Latency", frames)),
                _ => Answer::Normal,
            });
            let lan = crate::discovery_net::LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
            let discovery = Arc::new(AirPlayDiscoveryState::with_lan(lan.with_fakes_on_loopback()));
            let info = mdns_sd::ServiceInfo::new(RAOP_SERVICE, "0C0000000051@Desk", "desk.local.", "127.0.0.1", rx.port(), txt).unwrap();
            discovery.ingest_for_tests(RAOP_SERVICE, &info);
            let (app, _) = airplay_test_app_with(discovery.clone());
            if let Some(settings) = stored {
                app.user_config.lock().unwrap().speaker_settings.insert(ID.into(), settings);
            }
            let r = discovery.find_by_id(ID).expect("listed");
            let family = match crate::delay::engine::airplay_kind(&r, &app.airplay_route(&r)) {
                crate::delay::Kind::AirPlay { family, .. } => family,
                other => panic!("{other:?}"),
            };
            let session = app.start_airplay_one(Transport::RaopLegacy, r, ip("127.0.0.1"), &app.hub).unwrap_or_else(|_| panic!("refused"));
            bind(&app, session);
            app.delay_session_bound();
            let status = app.delay_status_of(ID);
            assert_eq!(status.progress, crate::delay::Progress::Done, "the live lead already fits the report");
            if audio_latency == Some("2205") {
                assert_eq!(status.figure.with_change(status.change_ms), 100);
            }
            let figure = status.figure;
            let latency = asked(&rx);
            app.session.lock().unwrap().take().unwrap().stop();
            (family, latency, figure)
        };
        let dock = [("et", "0,1"), ("cn", "0,1"), ("am", "Dock1,1")];
        let sonos = [("et", "0,4"), ("cn", "0,1"), ("am", "One"), ("ft", "0x445F8A00,0x1C340")];
        let airport = [("et", "0,1"), ("cn", "0,1"), ("am", "AirPort10,115")];
        let short = crate::delay::ms_to_frames(crate::delay::SHORT_BASE_MS as i64) as u32;
        let steady = crate::delay::ms_to_frames(crate::delay::STEADY_BASE_MS as i64) as u32;
        let figure = |own_ms, floor_ms, from| crate::delay::Figure { own_ms, floor_ms, from };
        // The receiver plays the sync depth plus its own offset. Old stored
        // depths keep their heard delay. Fresh choices name the total.
        assert_eq!(connect(&dock, None, None), (Family::AirPlay1Only, Some(steady), figure(2000, 0, FigureFrom::Asked)));
        assert_eq!(connect(&sonos, None, None), (Family::Sonos, Some(steady), figure(2000, 200, FigureFrom::Asked)));
        assert_eq!(connect(&airport, None, None), (Family::OtherApple, Some(steady - 11025), figure(2000, 250, FigureFrom::Asked)));
        assert_eq!(connect(&dock, Some(SpeakerSettings { delay_choice: Some(DelayChoice::Short), ..Default::default() }), None), (Family::AirPlay1Only, Some(short), figure(300, 0, FigureFrom::Asked)));
        assert_eq!(connect(&airport, None, Some("0")), (Family::OtherApple, Some(steady), figure(2000, 0, FigureFrom::Asked)));
        let shairport = [("et", "0,1"), ("cn", "0,1"), ("am", "Shairport Sync")];
        assert_eq!(connect(&shairport, None, None), (Family::Shairport { airplay2: false }, Some(2205), figure(300, 250, FigureFrom::Asked)));
        let target_100 = SpeakerSettings { delay_choice: Some(DelayChoice::Short), delay_change_ms: -200,
            airplay_heard_delay: true, ..Default::default() };
        assert_eq!(connect(&sonos, Some(target_100.clone()), None), (Family::Sonos, Some(8820), figure(300, 200, FigureFrom::Asked)));
        assert_eq!(connect(&dock, Some(target_100), Some("2205")), (Family::AirPlay1Only, Some(2205), figure(300, 50, FigureFrom::Asked)));
        assert_eq!(connect(&dock, None, Some("22050")), (Family::AirPlay1Only, Some(steady - 22050), figure(2000, 500, FigureFrom::Asked)));
    }

    /// The bound AirPlay session's way and evidence are there to read, and
    /// the evidence still is once it has ended.
    #[test]
    fn the_bound_sessions_way_and_evidence_can_be_read() {
        use crate::airplay::evidence::ClockContact;
        use crate::airplay::fake_raop::{Answer, FakeRaop};
        use crate::airplay::record::AirPlayWay;
        let rx = FakeRaop::start(|_| Answer::Normal);
        let (app, _discovery) = airplay_test_app();
        let r = crate::airplay::raop_transcripts::receiver(&rx, "0D0000000040", &[0, 1]);
        let id = r.stable_id();
        assert_eq!((app.airplay_way_now(), app.airplay_evidence(&id)), (None, None));
        let session = app.start_airplay_one(Transport::RaopLegacy, r, ip("127.0.0.1"), &app.hub).unwrap_or_else(|_| panic!("refused"));
        bind(&app, session);
        assert_eq!(app.airplay_way_now(), Some((id.clone(), AirPlayWay::AIRPLAY1)));
        assert_eq!(app.airplay_evidence(&id).map(|e| e.clock), Some(ClockContact::Neither));
        let session = app.session.lock().unwrap().take().unwrap();
        session.stop();
        assert_eq!(app.airplay_way_now(), None, "nothing is bound");
        assert_eq!(app.airplay_evidence(&id).map(|e| e.way), Some(AirPlayWay::AIRPLAY1), "the ended session's evidence");
    }

    /// Nothing automatic connects to a newcomer (the drop reconnect and
    /// "connect always" come through here without a person's choice).
    #[test]
    fn nothing_automatic_connects_to_a_newcomer() {
        let (app, _discovery) = airplay_test_app_with(conflict_discovery());
        let err = app.select_speaker_opts(KITCHEN_2, false, false).expect_err("refused");
        assert!(err.starts_with("Not connecting to ") && err.contains("same identity as another speaker"), "{err}");
    }

    /// The web API (and the other callers of `select_speaker`: the launch
    /// connect, a resync, Enable) refuses a newcomer; the window's pick is
    /// the only way to play to it.
    #[test]
    fn the_web_api_refuses_a_newcomer() {
        // A run with the app's window sends the person to it; one without
        // says that it has none.
        for (has_window, expected) in [
            (
                true,
                "To play to “Kitchen — another receiver with the same ID: Kitchen 2 (192.168.1.66)”, pick it in the Stream \
                 To Speaker window.",
            ),
            (
                false,
                "This run of Stream To Speaker has no window (it was started with --headless). To play to “Kitchen — \
                 another receiver with the same ID: Kitchen 2 (192.168.1.66)”, stop it, start it without --headless and \
                 pick it in the window.",
            ),
        ] {
            let discovery = conflict_discovery();
            let app = App::with_settings(
                AppConfig { advertise_ip: None, has_window, ..App::test_config() },
                UserConfig::in_memory(),
                None,
                Some(discovery),
            );
            let err = app.select_speaker(KITCHEN_2).expect_err("refused");
            assert_eq!(err, expected);
            assert!(app.connecting_to().is_none());
        }
    }

    /// `--player` never takes a newcomer, whatever it is asked for: not by
    /// its address, its own name or its row's name, and not in place of
    /// the speaker when the speaker is hidden. The speaker is found as
    /// usual.
    #[test]
    fn player_never_takes_a_newcomer() {
        use mdns_sd::ServiceInfo;
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        // One more, at nothing but the speaker's own address.
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", "0,1"), ("cn", "0,1")][..];
        discovery.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC11@Kitchen 3", "e3.local.", "192.168.1.65", 6667, txt).unwrap());
        let kitchen_3 = "airplay:B8E93735AC11/b8e93735ac11@kitchen 3._raop._tcp.local.";
        assert!(discovery.find_by_id(kitchen_3).unwrap().is_newcomer());
        // While the two claims last, each row's name carries its address.
        let speaker_row = discovery.find_by_id(KITCHEN).unwrap().friendly_name;
        let newcomer_row = discovery.find_by_id(KITCHEN_2).unwrap().friendly_name;
        let found = |q: &str| app.find_listed_speaker(q).map(|m| (m.id, m.how));

        assert_eq!(found(&speaker_row), Some((KITCHEN.to_string(), PlayerMatchKind::FullName)));
        assert_eq!(found("192.168.1.65"), Some((KITCHEN.to_string(), PlayerMatchKind::Address)));
        assert_eq!(found("Kit").map(|(id, _)| id), Some(KITCHEN.to_string()));
        for q in ["Kitchen 2", "Kitchen 3", "192.168.1.66", newcomer_row.as_str(), "another receiver"] {
            assert_eq!(found(q), None, "{q}");
        }
        // The speaker hidden: still reached by its address and full name,
        // and part of a name finds nothing rather than a newcomer.
        let mut hidden = app.speaker_settings(KITCHEN);
        hidden.hidden = true;
        app.set_speaker_settings(KITCHEN, hidden);
        assert_eq!(found("192.168.1.65"), Some((KITCHEN.to_string(), PlayerMatchKind::Address)));
        assert_eq!(found(&speaker_row), Some((KITCHEN.to_string(), PlayerMatchKind::FullName)));
        assert_eq!(found("Kit"), None);
    }

    /// A newcomer at the speaker's own address is never given the
    /// speaker's AirPlay 2 record as its sibling (that path would use the
    /// speaker's stored pairing): it is played over what it announced.
    #[test]
    fn a_newcomer_borrows_no_sibling_record() {
        use mdns_sd::ServiceInfo;
        let (app, discovery) = airplay_test_app_with(conflict_discovery());
        // One that announces nothing but the speaker's own address.
        let raop = crate::airplay::discovery::RAOP_SERVICE;
        let txt = &[("et", "0,1"), ("cn", "0,1")][..];
        discovery.ingest_for_tests(raop, &ServiceInfo::new(raop, "B8E93735AC11@Kitchen 3", "e3.local.", "192.168.1.65", 6667, txt).unwrap());
        let id = "airplay:B8E93735AC11/b8e93735ac11@kitchen 3._raop._tcp.local.";
        let newcomer = discovery.find_by_id(id).unwrap();
        assert_eq!(newcomer.ip, ip("192.168.1.65"));
        let attempts = app.airplay_attempts(&newcomer, Some(&discovery));
        assert_eq!(attempts.len(), 1);
        assert_eq!((attempts[0].0, attempts[0].1.stable_id().as_str()), (Transport::RaopLegacy, id));
        // The speaker itself still gets both paths.
        let kitchen = discovery.find_by_id(KITCHEN).unwrap();
        assert_eq!(app.airplay_attempts(&kitchen, Some(&discovery)).len(), 2);
    }

    /// The address that carried a session is remembered only once the
    /// session is up, not when a connect got part of the way.
    #[test]
    fn only_a_session_that_came_up_marks_its_address() {
        use crate::airplay::fake_raop::{Answer, FakeRaop, Reply};
        let rx = FakeRaop::start(|req| match (req.method.as_str(), req.conn) {
            ("RECORD", 0) => Answer::Reply(Reply::status(500, "Internal Server Error")),
            _ => Answer::Normal,
        });
        let (app, discovery) = airplay_test_app();
        let r = crate::airplay::raop_transcripts::receiver(&rx, "0D0000000002", &[0, 1]);
        assert!(app.start_airplay_one(Transport::RaopLegacy, r.clone(), ip("127.0.0.1"), &app.hub).is_err());
        assert_eq!(discovery.working_address("0D0000000002"), None);
        match app.start_airplay_one(Transport::RaopLegacy, r, ip("127.0.0.1"), &app.hub) {
            Ok(s) => s.stop(),
            Err(_) => panic!("the second connect works"),
        }
        assert_eq!(discovery.working_address("0D0000000002"), Some(ip("127.0.0.1")));
    }

    /// Starting the AirPlay 2 path with a stored pairing, whatever the
    /// receiver answers to pair-verify: the attempt says why it failed,
    /// the pairing stays as it was (only a new PIN pairing or the user's
    /// Forget pairing changes it) and transient pairing is never tried.
    #[test]
    fn a_failed_pair_verify_leaves_the_stored_pairing_alone() {
        use crate::airplay::test_peers::{self, Peer, M4};
        let app = test_app();
        let creds = test_peers::stored_credentials();
        for (peer, want) in [
            (Peer::StatusAtM1("400 Bad Request"), "not proven"),
            (Peer::Impostor, "not proven"),
            (Peer::OtherDevice, "not proven"),
            (Peer::Genuine(M4::Error(2)), "refused"),
            (Peer::Genuine(M4::Junk), "error"),
            (Peer::CloseAtM1, "error"),
        ] {
            let what = format!("{peer:?}");
            let (port, seen) = test_peers::spawn(peer);
            let receiver = AirPlayRenderer {
                friendly_name: "Den TV".into(),
                mac_id: "AABBCCDDEEFF".into(),
                ip: ip("127.0.0.1"),
                port: 0,
                airplay_port: Some(port),
                encryption_types: vec![],
                codecs: vec![],
                password_protected: false,
                encryption_key_required: false,
                features: None,
                pk: None,
                model: None,
                group: None,
                pair: None,
                raop: Default::default(),
                firmware: None,
            };
            let id = receiver.stable_id();
            app.user_config.lock().unwrap().airplay_pairings.insert(id.clone(), creds.clone());
            let got = match app.start_airplay_one(Transport::AirPlay2, receiver, ip("127.0.0.1"), &app.hub) {
                Ok(_) => "connected",
                Err(AttemptError::NeedsPin(PinReason::NotProven { .. })) => "not proven",
                Err(AttemptError::NeedsPin(PinReason::Refused)) => "refused",
                Err(AttemptError::NeedsPin(other)) => panic!("{what}: {other:?}"),
                Err(AttemptError::Other(_)) => "error",
            };
            assert_eq!(got, want, "{what}");
            assert_eq!(app.user_config.lock().unwrap().airplay_pairings.get(&id), Some(&creds), "{what}");
            let seen = seen.join().unwrap();
            assert!(seen.iter().any(|l| l.starts_with("POST /pair-verify")), "{what}: {seen:?}");
            assert!(!seen.iter().any(|l| l.starts_with("POST /pair-setup")), "{what}: {seen:?}");
        }
    }

    /// Forget pairing removes that device's pairing and no other.
    #[test]
    fn forget_pairing_removes_only_that_devices_pairing() {
        let app = test_app();
        {
            let mut uc = app.user_config.lock().unwrap();
            uc.airplay_pairings.insert("airplay:DEN".into(), some_pairing("den"));
            uc.airplay_pairings.insert("airplay:LOFT".into(), some_pairing("loft"));
        }
        app.forget_airplay_pairing("airplay:DEN");
        assert!(!app.has_airplay_pairing("airplay:DEN"));
        assert!(app.has_airplay_pairing("airplay:LOFT"));
    }

    #[test]
    fn settings_that_cannot_be_saved_are_said_so_until_a_save_works() {
        let app = App::with_settings(App::test_config(), UserConfig::unsaveable(), None, None);
        // From the start: the file couldn't be read, nothing will be kept.
        let (problem, notice) = app.settings_attention();
        assert!(problem.unwrap().contains("changes made now won't be kept"));
        assert_eq!(notice, None);
        // A password or a pairing made now says it won't be remembered.
        app.set_airplay_password("airplay:aa", "hunter2");
        assert!(app.current_error().unwrap().contains("password can't be saved"), "{:?}", app.current_error());
        assert!(!app.store_airplay_pairing("airplay:cc", some_pairing("c")));
        // Removing one is no news.
        app.dismiss_error();
        app.set_airplay_password("airplay:aa", "");
        assert_eq!(app.current_error(), None);
        // Settings that save: no strip, no message.
        let fine = test_app();
        fine.set_airplay_password("airplay:aa", "hunter2");
        assert_eq!(fine.settings_attention(), (None, None));
        assert_eq!(fine.current_error(), None);
        assert!(fine.store_airplay_pairing("airplay:cc", some_pairing("c")));
    }

    #[test]
    fn what_loading_the_settings_found_is_shown_until_dismissed() {
        let dir = std::env::temp_dir().join(format!("sts-app-load-notice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"last_speaker_id":"x","prefer_realtime_airplay":"true"}"#).unwrap();
        let app = App::with_settings(App::test_config(), UserConfig::load_from(&path), None, None);
        let (problem, notice) = app.settings_attention();
        assert_eq!(problem, None);
        let notice = notice.unwrap();
        assert!(notice.starts_with("Some settings couldn't be read and were reset or left out: \
             Never use AirPlay 2’s buffered stream."), "{notice}");
        let load = app.panel_settings_attention(crate::model::text::Lang::English).1.unwrap();
        assert!(load.text.contains("Never use AirPlay 2’s buffered stream"));
        assert_eq!(load.open, Some(crate::model::Open::ShowSettingsCopy));
        app.dismiss_settings_notice();
        assert_eq!(app.panel_settings_attention(crate::model::text::Lang::English), (None, None));
        assert_eq!(app.settings_attention(), (None, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_is_tried_again_while_the_window_is_open() {
        let dir = std::env::temp_dir().join(format!("sts-app-retry-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The settings folder can't be made: a file has its name.
        let folder = dir.join("StreamToSpeaker");
        std::fs::write(&folder, b"in the way").unwrap();
        let app = App::with_settings(App::test_config(), UserConfig::at_path(folder.join("config.json")), None, None);
        app.set_airplay_password("airplay:aa", "hunter2");
        assert!(app.settings_attention().0.is_some(), "the failure shows");
        let save = app.panel_settings_attention(crate::model::text::Lang::English).0.unwrap();
        assert!(save.text.contains("keeps trying"));
        assert_eq!(save.open, Some(crate::model::Open::SettingsFolder));
        let t0 = Instant::now();
        // Tried at once, on a thread of its own (the window doesn't wait).
        let retry = app.retry_settings_save_if_due(t0).expect("tried at once");
        assert_ne!(retry.thread().id(), std::thread::current().id());
        retry.join().unwrap();
        assert!(app.retry_settings_save_if_due(t0 + Duration::from_secs(1)).is_none(), "not again so soon");
        assert!(app.settings_attention().0.is_some());
        // The fault passes; the next try saves and the strip goes.
        std::fs::remove_file(&folder).unwrap();
        app.retry_settings_save_if_due(t0 + Duration::from_secs(6)).expect("tried again").join().unwrap();
        assert_eq!(app.settings_attention().0, None);
        assert_eq!(app.panel_settings_attention(crate::model::text::Lang::English).0, None);
        assert_eq!(UserConfig::load_from(&folder.join("config.json")).airplay_passwords["airplay:aa"], "hunter2");
        // Nothing to try while saves work.
        assert!(app.retry_settings_save_if_due(t0 + Duration::from_secs(60)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
