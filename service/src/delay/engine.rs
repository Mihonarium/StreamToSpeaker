//! The running part of a speaker's delay: the status every surface shows,
//! the acts that change it, and the thread that applies and keeps the
//! changes.
//!
//! The acts return at once. A change is recorded in the settings in
//! memory and handed to the engine's own thread, which saves it and, on a
//! speaker whose change applies by reconnecting, reconnects it (see
//! [`super::reconnect`]); on a UPnP speaker the stream itself catches up
//! (see [`super::catch_up`]).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use log::{info, warn};

use super::catch_up::{CatchUp, CutOut};
use super::reconnect::Schedule;
use super::{setting, Applies, DelayChoice, Family, Figure, Kind, Limits, Live, Request, Setting, Unchangeable};
use crate::airplay::AirPlayRenderer;
use crate::app::{ActiveSession, App};

/// What surfaces show about one speaker's delay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayStatus {
    /// The speaker's id and name.
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// Short delay or Steady, for an AirPlay speaker or a single HomePod.
    pub choice: Option<DelayChoice>,
    /// The delay its session runs at, ms, change and floor included
    /// ([`Setting::delay_ms`]).
    pub delay_ms: u32,
    /// Its own delay, with nothing removed or added, ms: what the change
    /// is counted from.
    pub own_delay_ms: u32,
    /// Its delay as it is shown: what it plays at, its receiver's own
    /// addition and floor included, and what that rests on
    /// ([`Setting::figure`]). With the change: [`Figure::with_change`].
    pub figure: Figure,
    /// Receiver floor for the next change. A running first pin can still have a higher figure.
    pub adjustment_floor_ms: u32,
    /// What was removed (negative) or added (positive), ms.
    pub change_ms: i32,
    /// How far it can be changed; `None` where it can't be.
    pub limits: Option<Limits>,
    /// How a change reaches it, or why it can't.
    pub applies: Result<Applies, Unchangeable>,
    /// Whether a change is still on its way to the speaker.
    pub progress: Progress,
    /// Something to tell about the last change, until the next one.
    pub notice: Option<Notice>,
    /// What the app offers after the speaker's sound cut out while delay
    /// was removed, until it is used, closed or the delay is changed.
    pub offer: Option<DelayOffer>,
    /// The effective negotiated lead on the bound RTP session, including
    /// any provisional floor used for its first pin.
    pub active_lead_ms: Option<u32>,
    /// Cumulative RTP observations for the bound realtime session.
    pub loss: Option<crate::airplay::loss::LossCounts>,
    /// The last lead at which this speaker sustained calm transport.
    pub calm_lead_ms: Option<u32>,
}

/// The app's offer after a speaker's sound cut out, or it stopped
/// responding, while delay was removed: it never changes a delay itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelayOffer {
    /// When it cut out.
    pub at: std::time::SystemTime,
    pub what: Offered,
}

/// What [`DelayOffer`] offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offered {
    /// Add this much within the adjustment range. Transport evidence may
    /// suggest returning to a previously calm lead in a single adjustment.
    Add(u32),
    /// An AirPlay speaker on its short delay: its steady one.
    UseSteady,
}

/// What the offer after a cut-out adds.
pub const OFFER_ADD_MS: u32 = 50;

/// How far the last change has reached the speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// It has what the status says (or isn't playing, and gets it when it
    /// next does).
    Done,
    /// UPnP: the stream is catching up; `ms_to_go` is negative while delay
    /// is being removed, positive while it is being added.
    CatchingUp { ms_to_go: i32 },
    /// It reconnects to apply the change: a few seconds of silence.
    /// Waits for the presses to stop, or for the reconnect before it.
    WillReconnect,
    /// It is reconnecting to apply it. Not a dropout. `from_ms`: what was
    /// removed or added until now.
    Reconnecting { from_ms: i32 },
}

/// Something to tell about a speaker's last change, until the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The speaker didn't accept `tried_ms`, so it plays `back_to_ms`.
    NotAccepted { tried_ms: i32, back_to_ms: i32 },
    /// Some removed delay went back after the speaker ran dry. No longer
    /// made: the app never changes a delay itself (see [`DelayOffer`]).
    DroppedOut { from_ms: i32, to_ms: i32 },
    /// The delay choice was switched to `to`; each choice keeps its own
    /// change: `now_ms` applies, `other_ms` stays with the other choice.
    ChoiceSwitched { to: DelayChoice, now_ms: i32, other_ms: i32 },
}

/// What a change did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeOutcome {
    /// What was removed or added before the change, and after it, ms.
    pub from_ms: i32,
    pub to_ms: i32,
    /// A limit stopped it short of what was asked.
    pub clamped: bool,
    /// The speaker's status with the change.
    pub status: DelayStatus,
}

/// What an AirPlay session asks the receiver for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AirPlayDelay {
    pub legacy_sync_depth: bool,
    /// The delay asked for on the usual path, ms (at least 1000 offers the
    /// AirPlay 2 buffered stream).
    pub latency_ms: u32,
    /// Play a HomePod with its short profile, at `homepod_latency_ms`.
    pub homepod_realtime: bool,
    pub homepod_latency_ms: u32,
}

/// The engine: one per app.
pub struct DelayEngine {
    pub(crate) loss_history: crate::airplay::loss::LossHistory,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    catch_up: Arc<CatchUp>,
    worker: AtomicBool,
    /// What each HomePod, or stereo pair by its id, reported it needs
    /// between a packet's arrival and its playing, ms, the last time it
    /// played in this run: its floor on the connects after that (see
    /// [`super::homepod_floor_ms`]). Locked on its own, never with `state`.
    needs: Mutex<std::collections::HashMap<String, u32>>,
    raop_minima: Mutex<std::collections::HashMap<String, u32>>,
}

#[derive(Default)]
struct State {
    /// The speaker whose newest session began, and the change it began
    /// with (what that speaker has, while that session lasts).
    started: Option<(String, i32)>,
    network: Option<super::network::Observation>,
    /// The UPnP speaker the stream's catch-up is for.
    upnp: Option<String>,
    /// The speaker a reconnect waits or runs for, and its schedule.
    reconnect_for: Option<String>,
    schedule: Schedule,
    /// A way switch owns its delayed reconnect just as it owns a direct
    /// connect. The original session number keeps it off a later binding.
    choice_job: Option<(String, u64, Arc<crate::engine::cancel::Binding>)>,
    /// The reconnect that runs: for whom, from which change.
    reconnecting: Option<(String, i32)>,
    /// What to tell about a speaker's last change.
    notice: Option<(String, Notice)>,
    /// Counts the changes to the settings in memory, which the engine's
    /// thread saves; `saved` is the count it last saved.
    changes: u64,
    saved: u64,
    /// Cut-outs the stream saw, for the engine's thread.
    cut_outs: Vec<CutOut>,
    /// The offer after a cut-out, and for which speaker.
    offer: Option<(String, DelayOffer)>,
}

impl DelayEngine {
    /// The engine; `step` is the catch-up's frames per packet.
    pub fn new(step: Arc<AtomicU32>, config: &crate::user_config::UserConfig) -> Self {
        Self {
            loss_history: crate::airplay::loss::LossHistory::restored(config),
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                catch_up: CatchUp::new(step),
                worker: AtomicBool::new(false),
                needs: Mutex::default(),
                raop_minima: Mutex::default(),
            }),
        }
    }

    /// Note what HomePod (or stereo pair) `id` reported it needs between a
    /// packet's arrival and its playing, ms: its floor from its next
    /// connect on.
    pub(crate) fn note_need(&self, id: &str, need_ms: u32) {
        self.shared.needs.lock().unwrap().insert(id.to_string(), need_ms);
    }

    /// What HomePod (or stereo pair) `id` last reported it needs, ms, if it
    /// has in this run.
    pub(crate) fn need(&self, id: &str) -> Option<u32> {
        self.shared.needs.lock().unwrap().get(id).copied()
    }

    pub(crate) fn note_raop_minimum(&self, id: &str, minimum: Option<u32>) {
        let mut minima = self.shared.raop_minima.lock().unwrap();
        if let Some(ms) = minimum { minima.insert(id.to_owned(), ms); } else { minima.remove(id); }
    }

    /// The UPnP stream's catch-up, which the stream server applies to the
    /// speaker's fetches.
    pub fn catch_up(&self) -> Arc<CatchUp> {
        self.shared.catch_up.clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    fn wake(&self) {
        self.shared.wake.notify_all();
    }

    /// Wait until the engine's thread has done what it was given (saved
    /// every change, made every reconnect), for at most `limit`.
    #[cfg(test)]
    pub(crate) fn wait_idle(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut state = self.state();
        loop {
            let busy = state.saved != state.changes
                || !state.cut_outs.is_empty()
                || state.schedule.waiting()
                || state.schedule.running();
            if !busy {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self.shared.wake.wait_timeout(state, deadline - now).unwrap().0;
        }
    }
}

/// What the app knows of the speaker that plays.
struct Bound {
    id: String,
    name: String,
    kind: Kind,
    live: Live,
}

/// The kind of an AirPlay receiver, and whether on Steady it would take
/// the AirPlay 2 buffered stream: it is reached over AirPlay 2 first (see
/// `App::airplay_route`, or it has no AirPlay 1 path) and is offered that
/// stream there (neither `prefer_realtime_airplay` nor its record keeps it
/// on realtime). A HomePod's, or a stereo pair's, floor follows its model
/// and the need it reported (`route.homepod_need_ms`); another receiver's
/// family follows who makes it and what it announces (see
/// [`airplay_family`]).
pub(crate) fn airplay_kind(r: &AirPlayRenderer, route: &crate::app::AirPlayRoute) -> Kind {
    if let Some(p) = &r.pair {
        let minis = !p.members.is_empty() && p.members.iter().all(AirPlayRenderer::is_homepod_mini);
        return Kind::HomePodPair { floor_ms: super::homepod_floor_ms(minis, route.homepod_need_ms) };
    }
    let over_ap2 = r.supports_airplay2() && (route.airplay2_first || !r.supports_legacy_raop());
    let buffered_on_steady = over_ap2
        && r.expects_ptp()
        && r.offers_buffered_stream()
        && !route.prefer_realtime
        && !route.buffered_refused;
    if r.is_homepod() {
        Kind::HomePod { buffered_on_steady, floor_ms: super::homepod_floor_ms(r.is_homepod_mini(), route.homepod_need_ms) }
    } else {
        Kind::AirPlay { buffered_on_steady, family: route.family }
    }
}

/// Keep previously stored Steady choices eligible for their original stream.
/// Fresh Apple TVs use the realtime stream even at the two-second lead.
pub(crate) fn default_realtime(r: &AirPlayRenderer, config: &crate::user_config::UserConfig) -> bool {
    if !super::APPLE_TV_DEFAULT_REALTIME || !r.is_apple_tv() { return false; }
    let kind = Kind::AirPlay { buffered_on_steady: true, family: Family::AppleTv };
    let stored = config.speaker_settings.get(&r.stable_id()).cloned().unwrap_or_default();
    !super::legacy_sync_depth(kind, &stored, &config.earlier_delays())
}

/// The family of an AirPlay receiver that isn't a HomePod: Apple's by its
/// model, another maker's by whether it announces AirPlay 2. A receiver
/// that announced nothing over AirPlay 1 either (one added by its address)
/// is of no known family, as it is while the search doesn't list it.
pub(crate) fn airplay_family(r: &AirPlayRenderer) -> Family {
    let models = r.model.as_deref().into_iter().chain(r.raop.txt.iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("am")).map(|(_, v)| v.as_str()));
    let makers = r.raop.airplay_manufacturer.as_deref().into_iter().chain(r.raop.txt.iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("manufacturer")).map(|(_, v)| v.as_str()));
    let sonos = |s: &str| s.trim().to_ascii_lowercase().starts_with("sonos");
    let shairport = |s: &str| s.trim().to_ascii_lowercase().starts_with("shairport");
    if makers.clone().any(sonos) || models.clone().any(|s| {
        let model = s.trim().to_ascii_lowercase();
        sonos(s) || model.starts_with("symfonisk") || model == "picture frame" ||
            matches!(model.split_whitespace().next(), Some("one" | "beam" | "arc" | "five" | "move" | "roam" | "era"))
    }) {
        Family::Sonos
    } else if makers.clone().any(shairport) || models.clone().any(shairport) {
        Family::Shairport { airplay2: r.announces_airplay2() }
    } else if r.is_apple_tv() {
        Family::AppleTv
    } else if r.is_apple() || makers.clone().any(|s| ["Apple", "Apple Inc."].iter().any(|m| s.trim().eq_ignore_ascii_case(m))) {
        Family::OtherApple
    } else if r.announces_airplay2() {
        Family::AirPlay2
    } else if r.raop.instance.is_some() {
        Family::AirPlay1Only
    } else {
        Family::Unknown
    }
}

impl App {
    /// The speaker that plays, and what its session tells.
    fn bound_for_delay(&self) -> Option<Bound> {
        let renderer = match self.session.lock().unwrap().as_ref()? {
            ActiveSession::AirPlay(a) => Some(a.renderer.clone()),
            ActiveSession::AirPlay2(a) => Some(a.renderer.clone()),
            _ => None,
        };
        // Read before the session lock is taken again: the route reads the
        // settings, which other paths take before the session.
        let route = renderer.map(|r| self.airplay_route(&r)).unwrap_or_default();
        let guard = self.session.lock().unwrap();
        let s = guard.as_ref()?;
        let (kind, live) = match s {
            ActiveSession::Upnp(_) => (Kind::Upnp, Live::default()),
            ActiveSession::AirPlay(a) => (
                airplay_kind(&a.renderer, &route),
                Live { offset_ms: Some(a.offset_ms()), receiver_min_ms: a.receiver_min_ms(), buffered: Some(false), ..Default::default() },
            ),
            ActiveSession::AirPlay2(a) => (
                airplay_kind(&a.renderer, &route),
                Live { pinned: !a.is_buffered() && a.general_render_floor_ms().is_none(), render_reported: a.receiver_need_ms().is_some(), render_floor_ms: a.general_render_floor_ms(), receiver_min_ms: a.receiver_min_ms(), buffered: Some(a.is_buffered()), ..Default::default() },
            ),
            ActiveSession::Sendspin(p) => {
                let (own, most) = p.delay_bounds();
                (Kind::Sendspin, Live { sendspin_own_ms: Some(own), sendspin_add_max_ms: most, sendspin_running_ms: Some(p.running_delay_ms()), ..Default::default() })
            }
            ActiveSession::MusicAssistant(_) => (Kind::MusicAssistant, Live::default()),
        };
        Some(Bound { id: s.stable_id(), name: s.friendly_name(), kind, live })
    }

    /// What kind of speaker `id` is, from its id and what discovery
    /// announced; an AirPlay speaker discovery doesn't list counts as a
    /// plain one of no known family, and a stereo pair it doesn't list has
    /// the floor of HomePods that aren't minis, or of the need it reported.
    fn delay_kind(&self, id: &str) -> Kind {
        if id == crate::sendspin_app::MA_OUTPUT_ID {
            Kind::MusicAssistant
        } else if crate::sendspin_app::is_sendspin_id(id) {
            Kind::Sendspin
        } else if id.starts_with("airplay:") {
            match self.find_airplay_renderer(id) {
                Some(r) => airplay_kind(&r, &self.airplay_route(&r)),
                None if id.starts_with("airplay:pair:") => {
                    Kind::HomePodPair { floor_ms: super::homepod_floor_ms(false, self.delay.need(id)) }
                }
                None => Kind::AirPlay { buffered_on_steady: false, family: Family::Unknown },
            }
        } else {
            Kind::Upnp
        }
    }

    fn delay_setting(&self, id: &str, kind: Kind, live: &Live) -> Setting {
        self.setting_for_choice(id, kind, live, None, None)
    }

    fn setting_for_choice(&self, id: &str, kind: Kind, live: &Live, preview: Option<DelayChoice>, probed: Option<AirPlayRenderer>) -> Setting {
        let (mut stored, earlier) = {
            let uc = self.user_config.lock().unwrap();
            (uc.speaker_settings.get(id).cloned().unwrap_or_default(), uc.earlier_delays())
        };
        if let Some(choice) = preview {
            stored.airplay_heard_delay = !super::legacy_sync_depth(kind, &stored, &earlier);
            stored.delay_choice = Some(choice);
        }
        let mut live = *live;
        if live.buffered.is_none() && super::is_airplay(kind) {
            if let Some(r) = probed.or_else(|| self.find_airplay_renderer(id)) {
                let route = self.airplay_route(&r);
                let over_ap2 = r.supports_airplay2() && (route.airplay2_first || !r.supports_legacy_raop());
                if over_ap2 || r.pair.is_some() {
                    let (choice, _) = super::choice_and_change(kind, &stored, &earlier);
                    let pinned = r.pair.is_some() || (r.is_homepod() && r.expects_ptp() && choice == Some(DelayChoice::Short));
                    live.render_reported = route.homepod_need_ms.is_some();
                    if !pinned {
                        live.render_floor_ms = Some(route.homepod_need_ms.unwrap_or_else(|| super::model_render_ms(&r))
                            + super::HOMEPOD_NEED_MARGIN_MS);
                    }
                } else {
                    live.receiver_min_ms = self.delay.shared.raop_minima.lock().unwrap().get(id).copied();
                    live.offset_ms = Some(live.receiver_min_ms.filter(|_| super::USE_RAOP_AUDIO_LATENCY)
                        .unwrap_or_else(|| super::frames_to_ms(super::receiver_offset_frames(route.family).into()) as u32));
                }
            }
        }
        setting(kind, &stored, &earlier, &live)
    }

    pub(crate) fn delay_preview(&self, id: &str, kind: Kind, choice: DelayChoice) -> Setting {
        self.setting_for_choice(id, kind, &Live::default(), Some(choice), None)
    }

    /// The figure for an address that just answered the Settings probe.
    pub(crate) fn probed_airplay_delay(&self, r: AirPlayRenderer) -> u32 {
        let kind = airplay_kind(&r, &self.airplay_route(&r));
        let s = self.setting_for_choice(&r.stable_id(), kind, &Live::default(), None, Some(r));
        s.figure().with_change(s.change_ms)
    }

    /// The delay of the speaker that plays; `None` while sound plays on
    /// this PC.
    pub fn delay_status(&self) -> Option<DelayStatus> {
        let bound = self.bound_for_delay()?;
        Some(self.status_with(&bound.id, bound.name.clone(), bound.kind, &bound.live, true))
    }

    /// The delay of speaker `id`, whether or not it plays.
    pub fn delay_status_of(&self, id: &str) -> DelayStatus {
        match self.bound_for_delay().filter(|b| b.id == id) {
            Some(b) => self.status_with(id, b.name.clone(), b.kind, &b.live, true),
            None => {
                let name = self.speaker_name(id).unwrap_or_else(|| id.to_string());
                self.status_with(id, name, self.delay_kind(id), &Live::default(), false)
            }
        }
    }

    fn status_with(&self, id: &str, name: String, kind: Kind, live: &Live, playing: bool) -> DelayStatus {
        let s = self.delay_setting(id, kind, live);
        let transport = if playing { self.transport_sample(id) } else { None };
        let calm_lead_ms = self.user_config.lock().unwrap().speaker_settings.get(id).and_then(|s| s.airplay_calm_lead_ms);
        let state = self.delay.state();
        let switching_way = state.choice_job.as_ref().is_some_and(|(speaker, _, _)| speaker == id);
        let progress = match s.applies {
            Ok(Applies::Live) if playing && state.upnp.as_deref() == Some(id) => {
                match self.delay.shared.catch_up.ms_to_go() {
                    0 => Progress::Done,
                    ms_to_go => Progress::CatchingUp { ms_to_go },
                }
            }
            applies if applies == Ok(Applies::Reconnect) || switching_way => match &state.reconnecting {
                Some((rid, from_ms)) if rid == id => Progress::Reconnecting { from_ms: *from_ms },
                _ if state.reconnect_for.as_deref() == Some(id)
                    && (state.schedule.waiting() || (state.schedule.running() && switching_way)) => Progress::WillReconnect,
                _ => Progress::Done,
            },
            _ => Progress::Done,
        };
        let notice = state.notice.as_ref().filter(|(nid, _)| nid == id).map(|(_, n)| *n);
        let offer = state.offer.as_ref().filter(|(oid, _)| oid == id).map(|(_, o)| *o);
        let mut figure = s.figure();
        if live.pinned && progress == Progress::Done {
            if let Some((lead, _)) = transport.filter(|(lead, _)| *lead > figure.with_change(s.change_ms)) {
                // The first pin may have used the model floor before the reply
                // revealed that this receiver can play with a smaller one.
                figure.floor_ms = lead;
                figure.from = super::FigureFrom::Asked;
            }
        }
        if let Some(runs) = live.sendspin_running_ms.filter(|_| progress == Progress::Done) {
            // A Sendspin stream stays at the delay it runs at when its
            // speaker asks for less during playback: the figure is what
            // runs. The least delay, the range and what a change is
            // counted from stay with what the speaker asks for, which it
            // plays at once it connects again. While a change is on its
            // way the figure is where it ends, as for every speaker.
            figure = figure.while_running_at(runs, s.change_ms);
        }
        DelayStatus {
            id: id.to_string(),
            name,
            kind,
            choice: s.choice,
            delay_ms: s.delay_ms(),
            own_delay_ms: s.own_ms,
            figure,
            adjustment_floor_ms: s.figure().floor_ms,
            change_ms: s.change_ms,
            limits: s.limits,
            applies: s.applies,
            progress,
            notice,
            offer,
            active_lead_ms: transport.map(|(lead, _)| lead),
            loss: transport.map(|(_, counts)| counts),
            calm_lead_ms,
        }
    }

    /// Remove delay from speaker `id` (the one that plays when `None`),
    /// add some, or set exactly what is removed or added. Returns at once
    /// with what was done; the change is saved and applied by the
    /// engine's thread (on a UPnP speaker the stream catches up; elsewhere
    /// the speaker reconnects a moment after the last press). A press past
    /// a limit stops at it (`clamped`).
    pub fn change_delay(self: &Arc<Self>, id: Option<&str>, request: Request) -> Result<ChangeOutcome, Unchangeable> {
        let status = match id {
            Some(id) => self.delay_status_of(id),
            None => self.delay_status().ok_or(Unchangeable::NoSpeaker)?,
        };
        let id = status.id.clone();
        let playing = self.bound_for_delay().is_some_and(|b| b.id == id);
        let live = self.live_for(&id);
        let s = self.delay_setting(&id, status.kind, &live);
        let (to_ms, clamped) = s.after(request).ok_or_else(|| s.applies.err().unwrap_or(Unchangeable::NoSpeaker))?;
        let from_ms = s.change_ms;
        {
            let mut uc = self.user_config.lock().unwrap();
            let earlier = uc.earlier_delays();
            let mut entry = uc.speaker_settings.remove(&id).unwrap_or_default();
            // A HomePod can fall back from Steady to its pinned short profile.
            // Update the adjustment for the profile that the receiver is using.
            let lane = if live.pinned && s.choice == Some(DelayChoice::Steady) { Some(DelayChoice::Short) } else { s.choice };
            super::store(&mut entry, status.kind, &earlier, lane, to_ms);
            if lane != s.choice { entry.delay_choice = s.choice; }
            if !entry.is_default() {
                uc.speaker_settings.insert(id.clone(), entry);
            }
        }
        info!("delay: {} now {:+} ms (was {:+} ms{})", id, to_ms, from_ms, if clamped { ", at its limit" } else { "" });
        {
            let mut state = self.delay.state();
            state.changes += 1;
            state.notice = None;
            state.offer = None;
            if playing {
                match s.applies {
                    Ok(Applies::Live) => self.delay.shared.catch_up.set_target(to_ms),
                    Ok(Applies::Reconnect) => {
                        state.reconnect_for = Some(id.clone());
                        state.schedule.press(Instant::now());
                    }
                    Err(_) => {}
                }
            }
        }
        self.delay_worker();
        Ok(ChangeOutcome { from_ms, to_ms, clamped, status: self.delay_status_of(&id) })
    }

    /// Short delay or Steady for speaker `id` (an AirPlay speaker or a
    /// single HomePod). Each keeps its own change. A speaker that plays
    /// reconnects to apply it. Returns at once.
    pub fn set_delay_choice(self: &Arc<Self>, id: &str, choice: DelayChoice) -> Result<DelayStatus, Unchangeable> {
        self.store_delay_choice(id, choice, true)
    }

    pub(crate) fn store_delay_choice(self: &Arc<Self>, id: &str, choice: DelayChoice, reconnect: bool) -> Result<DelayStatus, Unchangeable> {
        let before = self.delay_status_of(id);
        if before.choice.is_none() {
            return Err(before.applies.err().unwrap_or(Unchangeable::NoSpeaker));
        }
        if before.choice == Some(choice) {
            return Ok(before);
        }
        let (now_ms, other_ms) = {
            let mut uc = self.user_config.lock().unwrap();
            let earlier = uc.earlier_delays();
            let entry = uc.speaker_settings.entry(id.to_string()).or_default();
            // What the speaker had stays with its choice.
            let (had, had_ms) = super::choice_and_change(before.kind, entry, &earlier);
            super::store(entry, before.kind, &earlier, had, had_ms);
            entry.delay_choice = Some(choice);
            let other = if choice == DelayChoice::Short { DelayChoice::Steady } else { DelayChoice::Short };
            (super::stored_change(entry, Some(choice)), super::stored_change(entry, Some(other)))
        };
        let bound = self.session.lock().unwrap().as_ref()
            .filter(|s| reconnect && s.stable_id() == id)
            .map(|_| self.session_number());
        let choice_job = bound.and_then(|number| {
            crate::engine::cancel::binding().map(|job| (id.to_string(), number, job))
        });
        {
            let mut state = self.delay.state();
            state.changes += 1;
            state.notice = Some((id.to_string(), Notice::ChoiceSwitched { to: choice, now_ms, other_ms }));
            if bound.is_some() {
                state.choice_job = choice_job;
                state.reconnect_for = Some(id.to_string());
                state.schedule.press(Instant::now());
            }
        }
        self.delay_worker();
        Ok(self.delay_status_of(id))
    }

    /// Connect the speaker that plays again, keeping its delay (what
    /// Resync was). Returns at once; the reconnect runs on a thread of its
    /// own and says on failure what went wrong.
    pub fn reconnect_speaker(self: &Arc<Self>) {
        let app = self.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-reconnect".into()).spawn(move || {
            if let Err(e) = app.resync_now() {
                app.record_error(format!("Couldn't reconnect: {}", e));
            }
        });
        if spawned.is_err() {
            self.record_fixed_error("Couldn't reconnect (no thread available).");
        }
    }

    /// What the session of `id` tells, if it plays.
    fn live_for(&self, id: &str) -> Live {
        self.bound_for_delay().filter(|b| b.id == id).map(|b| b.live).unwrap_or_default()
    }

    // -------------------------------------------------------------------
    // Today's controls: a positive number removes, a negative one adds
    // -------------------------------------------------------------------

    /// Remove `ms` of the playing speaker's delay (a negative `ms` adds
    /// that much). Returns what is still to apply, in frames: positive
    /// while delay is being removed. Where there is no delay to change (no
    /// speaker plays, or the speaker keeps its own), the refusal `POST
    /// /api/delay` gives, in the same words.
    pub fn adjust_latency(self: &Arc<Self>, ms: i32) -> Result<i64, crate::http_server::Declined> {
        let request = if ms >= 0 { Request::Remove(ms as u32) } else { Request::Add(ms.unsigned_abs()) };
        if let Err(why) = self.change_delay(None, request) {
            return Err(crate::engine::delay_refusal(self, why));
        }
        Ok(super::ms_to_frames(self.pending_latency_ms() as i64))
    }

    /// What of the playing speaker's last change is still to apply, ms:
    /// positive while delay is being removed, negative while added.
    pub fn pending_latency_ms(&self) -> i32 {
        match self.delay_status() {
            Some(DelayStatus { progress: Progress::CatchingUp { ms_to_go }, .. }) => -ms_to_go,
            Some(DelayStatus { progress: Progress::WillReconnect, change_ms, .. }) => {
                let from = self.delay.state().started.as_ref().map_or(0, |(_, c)| *c);
                from - change_ms
            }
            Some(DelayStatus { progress: Progress::Reconnecting { from_ms }, change_ms, .. }) => from_ms - change_ms,
            _ => 0,
        }
    }

    // -------------------------------------------------------------------
    // What sessions ask as they start
    // -------------------------------------------------------------------

    /// A UPnP session to `id` begins: the stream's catch-up starts over
    /// with its change, before the speaker's first fetch.
    pub(crate) fn delay_for_upnp(&self, id: &str) {
        let change = self.delay_setting(id, Kind::Upnp, &Live::default()).change_ms;
        let mut state = self.delay.state();
        state.upnp = Some(id.to_string());
        state.started = Some((id.to_string(), change));
        self.delay.shared.catch_up.begin_session(change);
    }

    /// What an AirPlay session to `r` asks for (its delay choice and
    /// change), noted as what it starts with.
    pub(crate) fn delay_for_airplay(&self, r: &AirPlayRenderer) -> AirPlayDelay {
        let id = r.stable_id();
        let kind = airplay_kind(r, &self.airplay_route(r));
        // The stream it ends up with decides whether the change counts:
        // what is asked for is the same either way.
        let live = Live { buffered: Some(false), ..Default::default() };
        let (stored, earlier) = {
            let uc = self.user_config.lock().unwrap();
            (uc.speaker_settings.get(&id).cloned().unwrap_or_default(), uc.earlier_delays())
        };
        let s = setting(kind, &stored, &earlier, &live);
        let legacy_sync_depth = super::legacy_sync_depth(kind, &stored, &earlier);
        let homepod_short = matches!(kind, Kind::HomePodPair { .. })
            || (matches!(kind, Kind::HomePod { .. }) && s.choice == Some(DelayChoice::Short));
        // The HomePod profile asks for the delay with its floor: no session
        // has told anything yet, so the floor is the HomePod's own.
        let homepod_ms = if homepod_short {
            s.delay_ms()
        } else {
            // On Steady a HomePod's short delay still has its change, in
            // case the session falls back to the short profile.
            setting(kind, &crate::user_config::SpeakerSettings { delay_choice: Some(DelayChoice::Short), ..stored.clone() }, &earlier, &live)
                .delay_ms()
        };
        let (_, raw) = super::choice_and_change(kind, &stored, &earlier);
        let general_ms = if s.choice == Some(DelayChoice::Steady) {
            (i64::from(super::STEADY_BASE_MS) + i64::from(raw)).clamp(super::STEADY_MIN_MS.into(), super::STEADY_MAX_MS.into()) as u32
        } else if homepod_short {
            (i64::from(super::HOMEPOD_BASE_MS) + i64::from(raw)).clamp(super::HOMEPOD_MIN_MS.into(), super::HOMEPOD_MAX_MS.into()) as u32
        } else {
            (i64::from(super::SHORT_BASE_MS) + i64::from(raw)).clamp(super::AIRPLAY_MIN_MS.into(), super::SHORT_MAX_MS.into()) as u32
        };
        self.delay.state().started = Some((id, s.change_ms));
        AirPlayDelay {
            legacy_sync_depth,
            latency_ms: general_ms,
            homepod_realtime: homepod_short,
            homepod_latency_ms: homepod_ms,
        }
    }

    /// What a Sendspin session to `id` adds to the speaker's own delay,
    /// ms, noted as what it starts with.
    pub(crate) fn delay_for_sendspin(&self, id: &str) -> u32 {
        let change = self.delay_setting(id, Kind::Sendspin, &Live::default()).change_ms;
        self.delay.state().started = Some((id.to_string(), change));
        change.max(0) as u32
    }

    /// A connect ended, with a session bound or not. A change made while
    /// it connected is applied: the stream's catch-up follows the UPnP
    /// speaker that plays (and nothing when none does), and another
    /// speaker reconnects if its session began with less or more than it
    /// now has.
    pub(crate) fn delay_session_bound(self: &Arc<Self>) {
        let bound = self.bound_for_delay();
        let s = bound.as_ref().map(|b| self.delay_setting(&b.id, b.kind, &b.live));
        let negotiated = bound.as_ref().and_then(|b| self.transport_sample(&b.id)).map(|(lead, _)| lead);
        let mut state = self.delay.state();
        let bound_id = bound.as_ref().map(|b| b.id.clone());
        if state.reconnect_for.is_some() && state.reconnect_for != bound_id {
            state.schedule.cancel();
            state.reconnect_for = None;
            state.choice_job = None;
        }
        let (Some(bound), Some(s)) = (bound, s) else {
            state.upnp = None;
            self.delay.shared.catch_up.set_target(0);
            return;
        };
        match s.applies {
            Ok(Applies::Live) => {
                if state.upnp.as_deref() != Some(bound.id.as_str()) {
                    // A connect to another speaker began and failed: the
                    // stream's catch-up goes back to this one.
                    state.upnp = Some(bound.id.clone());
                }
                self.delay.shared.catch_up.set_target(s.change_ms);
            }
            Ok(Applies::Reconnect) => {
                state.upnp = None;
                self.delay.shared.catch_up.set_target(0);
                let started = state.started.as_ref().filter(|(sid, _)| *sid == bound.id).map(|(_, c)| *c);
                // A floor learned during SETUP may change the effective adjustment
                // even though the session is already sending exactly that lead.
                // Frame-to-ms rounding of two independently reported depths can
                // differ from rounding their sum by one millisecond.
                if negotiated.is_some_and(|ms| ms.abs_diff(s.figure().with_change(s.change_ms)) <= 1) {
                    state.started = Some((bound.id.clone(), s.change_ms));
                } else if started.is_some_and(|c| c != s.change_ms) && !state.schedule.waiting() {
                    state.reconnect_for = Some(bound.id.clone());
                    state.schedule.press(Instant::now());
                    drop(state);
                    self.delay_worker();
                }
            }
            Err(_) => {
                state.upnp = None;
                self.delay.shared.catch_up.set_target(0);
            }
        }
    }

    /// The stream saw the UPnP speaker run dry soon after delay was
    /// removed: kept by the engine's thread.
    fn delay_cut_out(self: &Arc<Self>, c: CutOut) {
        self.delay.state().cut_outs.push(c);
        self.delay_worker();
    }

    /// Have the stream's cut-outs reach the engine.
    pub(crate) fn delay_watch_cut_outs(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.delay.shared.catch_up.on_cut_out(move |c| {
            if let Some(app) = weak.upgrade() {
                app.delay_cut_out(c);
            }
        });
    }

    /// Called outside the session lock when media workers have stopped, and
    /// at shutdown to include a session still playing when the app quits.
    pub(crate) fn save_airplay_loss(&self) {
        let mut config = self.user_config.lock().unwrap();
        if self.delay.loss_history.save_into(&mut config) { config.save(); }
    }

    fn transport_sample(&self, id: &str) -> Option<(u32, crate::airplay::loss::LossCounts)> {
        let guard = self.session.lock().unwrap();
        match guard.as_ref().filter(|s| s.stable_id() == id && !s.is_newcomer())? {
            ActiveSession::AirPlay(s) if !s.is_dead() => Some((s.latency_ms(), s.loss_counts())),
            ActiveSession::AirPlay2(s) if !s.is_buffered() && !s.is_dead() => Some((s.lead_ms, s.loss_counts())),
            _ => None,
        }
    }

    pub(crate) fn watch_airplay_loss(&self, number: u64, id: &str, now: Instant) {
        let Some((lead, counts)) = self.transport_sample(id) else { return; };
        if number != self.session_number() { return; }
        self.record_airplay_sample(number, id, lead, counts, now);
    }

    fn record_airplay_sample(&self, number: u64, id: &str, lead: u32, counts: crate::airplay::loss::LossCounts, now: Instant) {
        let advice = {
            let mut state = self.delay.state();
            if state.network.as_ref().is_none_or(|n| n.number != number) {
                state.network = Some(super::network::Observation::new(number, now, counts));
            }
            state.network.as_mut().unwrap().sample(now, counts)
        };
        match advice {
            super::network::Advice::Remember => {
                let mut uc = self.user_config.lock().unwrap();
                let entry = uc.speaker_settings.entry(id.to_owned()).or_default();
                if entry.airplay_calm_lead_ms != Some(lead) {
                    entry.airplay_calm_lead_ms = Some(lead);
                    uc.save();
                }
            }
            super::network::Advice::Offer => {
                let status = self.delay_status_of(id);
                if status.progress != Progress::Done { return; }
                let Some(limits) = status.limits else { return; };
                let room = (i64::from(limits.add_ms) - i64::from(status.change_ms)).max(0) as u32;
                let add = status.calm_lead_ms.unwrap_or(lead).saturating_sub(lead).max(OFFER_ADD_MS).min(room);
                let what = if add > 0 { Offered::Add(add) }
                    else if status.choice == Some(DelayChoice::Short) { Offered::UseSteady }
                    else { return; };
                self.delay.state().offer = Some((id.to_owned(), DelayOffer { at: std::time::SystemTime::now(), what }));
            }
            super::network::Advice::None => {}
        }
    }

    /// Speaker `id` stopped responding (its sound cut out): where delay
    /// was removed from it, or it is an AirPlay speaker on its short
    /// delay, the app offers to add some back, or the steady delay.
    pub fn note_cut_out(&self, id: &str) {
        let status = self.delay_status_of(id);
        let what = if status.choice == Some(DelayChoice::Short) && status.change_ms >= 0 {
            Offered::UseSteady
        } else if status.change_ms < 0 {
            Offered::Add(status.change_ms.unsigned_abs().min(OFFER_ADD_MS))
        } else {
            return;
        };
        info!("delay: {} cut out with {:+} ms; offering {:?}", id, status.change_ms, what);
        self.delay.state().offer = Some((id.to_string(), DelayOffer { at: std::time::SystemTime::now(), what }));
    }

    /// Take the offer made for `id` after its sound cut out (*Add 50 ms*,
    /// *Use "About 2 s · steady"*). False when there is none.
    pub fn take_delay_offer(self: &Arc<Self>, id: &str) -> bool {
        let offer = self.delay.state().offer.take_if(|(oid, _)| oid == id);
        match offer {
            Some((_, DelayOffer { what: Offered::Add(ms), .. })) => self.change_delay(Some(id), Request::Add(ms)).is_ok(),
            Some((_, DelayOffer { what: Offered::UseSteady, .. })) => self.set_delay_choice(id, DelayChoice::Steady).is_ok(),
            None => false,
        }
    }

    /// Close the offer made for `id` (its ×).
    pub fn close_delay_offer(&self, id: &str) {
        let mut state = self.delay.state();
        if state.offer.as_ref().is_some_and(|(oid, _)| oid == id) {
            state.offer = None;
        }
    }

    /// Set speaker `id`'s delay itself to `delay_ms`, the delay as it is
    /// shown (its own figure plus what is removed or added, see
    /// [`DelayStatus::figure`]): the field of *Set the delay…*. A figure it
    /// can't play with becomes the nearest it can (`clamped`).
    pub fn set_delay_to(self: &Arc<Self>, id: &str, delay_ms: u32) -> Result<ChangeOutcome, Unchangeable> {
        let own = self.delay_status_of(id).figure.own_ms;
        let change = (delay_ms as i64 - own as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        self.change_delay(Some(id), Request::Set(change))
    }

    /// Does this speaker still inherit the earlier setting for this particular route?
    pub(crate) fn delay_carried_over(&self, id: &str, kind: Kind) -> bool {
        let cfg = self.user_config.lock().unwrap();
        let earlier = cfg.earlier_delays();
        let stored = cfg.speaker_settings.get(id);
        if stored.is_some_and(|s| s.delay_choice.is_some()) { return false; }
        if stored.is_some_and(|s| s.airplay_latency_ms.is_some()) { return super::is_airplay(kind); }
        match kind {
            Kind::HomePod { .. } => earlier.homepod_buffered || earlier.homepod_ms != super::HOMEPOD_BASE_MS,
            Kind::HomePodPair { .. } => earlier.homepod_ms != super::HOMEPOD_BASE_MS,
            Kind::AirPlay { .. } => earlier.buffer_ms != super::STEADY_BASE_MS,
            _ => false,
        }
    }

    /// Adopt this way's current default for one speaker, including when its
    /// inherited value was expressed as a pre-compensation sync depth.
    pub(crate) fn reset_carried_delay(self: &Arc<Self>, id: &str) {
        let status = self.delay_status_of(id);
        if !self.delay_carried_over(id, status.kind) { return; }
        {
            let mut cfg = self.user_config.lock().unwrap();
            let earlier = cfg.earlier_delays();
            let stored = cfg.speaker_settings.entry(id.to_owned()).or_default();
            super::store(stored, status.kind, &earlier, status.choice, 0);
            stored.airplay_heard_delay = true;
            cfg.save();
        }
        if status.applies.is_ok() {
            let _ = self.use_default_delay(id);
        }
    }

    /// Speaker `id` back to its usual delay (*Use it*).
    pub fn use_default_delay(self: &Arc<Self>, id: &str) -> Result<ChangeOutcome, Unchangeable> {
        self.change_delay(Some(id), Request::Set(0))
    }

    // -------------------------------------------------------------------
    // The engine's thread
    // -------------------------------------------------------------------

    /// Wake the engine's thread, starting it the first time.
    fn delay_worker(self: &Arc<Self>) {
        self.delay.wake();
        if self.delay.shared.worker.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let shared = self.delay.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("stream-to-speaker-delay".into())
            .spawn(move || run_worker(weak, shared, &RealConnector));
        if spawned.is_err() {
            warn!("delay: couldn't start the thread that applies delay changes");
            self.delay.shared.worker.store(false, Ordering::Release);
        }
    }
}

/// How the engine's thread sees and connects the speaker that plays: the
/// app's sessions, or a test's stand-in.
trait Connector: Sync {
    /// The speaker that plays.
    fn bound(&self, app: &Arc<App>) -> Option<Bound>;
    /// Connect `id` again with what its settings hold now. `Err(None)`
    /// when another connect is under way; `Err(Some(why))` when it failed.
    fn connect_again(&self, app: &Arc<App>, id: &str) -> Result<(), Option<String>>;
}

struct RealConnector;

impl Connector for RealConnector {
    fn bound(&self, app: &Arc<App>) -> Option<Bound> {
        app.bound_for_delay()
    }

    fn connect_again(&self, app: &Arc<App>, id: &str) -> Result<(), Option<String>> {
        app.connect_again(id)
    }
}

/// How often the thread looks whether the app is quitting.
const IDLE_CHECK: Duration = Duration::from_millis(500);

fn run_worker(app: Weak<App>, shared: Arc<Shared>, connector: &dyn Connector) {
    loop {
        let Some(app) = app.upgrade() else { return };
        if app.is_shutting_down() {
            return;
        }
        let mut state = shared.state.lock().unwrap();
        // Cut-outs the stream saw: an offer for the UPnP speaker that plays.
        let cut_outs = std::mem::take(&mut state.cut_outs);
        let upnp = state.upnp.clone();
        if let (Some(cut), Some(id)) = (cut_outs.last(), upnp.as_ref()) {
            let ms = cut.removed_ms.min(OFFER_ADD_MS);
            state.offer = Some((id.clone(), DelayOffer { at: std::time::SystemTime::now(), what: Offered::Add(ms) }));
        }
        if state.saved != state.changes {
            let changes = state.changes;
            drop(state);
            app.user_config.lock().unwrap().save();
            state = shared.state.lock().unwrap();
            state.saved = changes;
            shared.wake.notify_all();
        }
        let now = Instant::now();
        let due = state.schedule.due_at();
        if !due.is_some_and(|at| now >= at) {
            let wait = due.map_or(IDLE_CHECK, |at| at.saturating_duration_since(now).min(IDLE_CHECK));
            drop(app);
            let _ = shared.wake.wait_timeout(state, wait).unwrap();
            continue;
        }
        let Some(id) = state.reconnect_for.clone() else {
            state.schedule.cancel();
            continue;
        };
        state.schedule.begin(now);
        let choice = state.choice_job.clone().filter(|(speaker, _, _)| *speaker == id);
        drop(state);
        if let Some((_, number, job)) = &choice {
            let _scope = job.enter();
            if !crate::engine::cancel::cancelled() && *number == app.session_number() {
                reconnect_for_delay(&app, &shared, connector, &id);
            }
            if crate::engine::cancel::cancelled() {
                if let Some(t) = app.release_job(job).1 {
                    let _ = t.join();
                }
            }
        } else {
            reconnect_for_delay(&app, &shared, connector, &id);
        }
        let mut state = shared.state.lock().unwrap();
        state.schedule.finished();
        if !state.schedule.waiting() {
            state.choice_job = None;
        }
        shared.wake.notify_all();
    }
}

/// Reconnect `id` to apply its delay change. If it doesn't accept the new
/// session, try once more with what it had; if that fails too, it is a
/// dropout.
fn reconnect_for_delay(app: &Arc<App>, shared: &Shared, connector: &dyn Connector, id: &str) {
    let Some(bound) = connector.bound(app).filter(|b| b.id == id) else {
        // It stopped playing meanwhile: the change applies when it next does.
        return;
    };
    if !app.is_streaming_enabled() {
        return;
    }
    let to_ms = app.delay_setting(id, bound.kind, &bound.live).change_ms;
    let from_ms = {
        let state = shared.state.lock().unwrap();
        state.started.as_ref().filter(|(sid, _)| sid == id).map_or(to_ms, |(_, c)| *c)
    };
    // Short and Steady can both have zero adjustment and still need
    // different sessions for a switch of way.
    if to_ms == from_ms && crate::engine::cancel::binding().is_none() {
        return;
    }
    info!("delay: reconnecting {} to apply {:+} ms (had {:+} ms)", bound.name, to_ms, from_ms);
    shared.state.lock().unwrap().reconnecting = Some((id.to_string(), from_ms));
    let result = connector.connect_again(app, id);
    if crate::engine::cancel::cancelled() {
        shared.state.lock().unwrap().reconnecting = None;
        return;
    }
    let failed = match result {
        Ok(()) => None,
        Err(None) => {
            // Another connect runs: try again once it is over.
            let mut state = shared.state.lock().unwrap();
            state.reconnecting = None;
            state.schedule.press(Instant::now());
            return;
        }
        Err(Some(why)) => Some(why),
    };
    let Some(why) = failed else {
        shared.state.lock().unwrap().reconnecting = None;
        return;
    };
    warn!("delay: {} didn't accept {:+} ms ({}); trying {:+} ms again", bound.name, to_ms, why, from_ms);
    // What it had goes back into the settings: the stored change returns.
    {
        let choice = app.delay_setting(id, bound.kind, &bound.live).choice;
        let mut uc = app.user_config.lock().unwrap();
        let earlier = uc.earlier_delays();
        let mut entry = uc.speaker_settings.remove(id).unwrap_or_default();
        super::store(&mut entry, bound.kind, &earlier, choice, from_ms);
        if !entry.is_default() {
            uc.speaker_settings.insert(id.to_string(), entry);
        }
    }
    let again_at = {
        let mut state = shared.state.lock().unwrap();
        state.changes += 1;
        state.notice = Some((id.to_string(), Notice::NotAccepted { tried_ms: to_ms, back_to_ms: from_ms }));
        state.schedule.again_at()
    };
    if let Some(at) = again_at {
        while Instant::now() < at {
            if app.is_shutting_down() || crate::engine::cancel::cancelled() {
                shared.state.lock().unwrap().reconnecting = None;
                return;
            }
            std::thread::sleep(at.saturating_duration_since(Instant::now()).min(IDLE_CHECK));
        }
    }
    shared.state.lock().unwrap().schedule.began_again(Instant::now());
    let again = connector.connect_again(app, id);
    if let Err(Some(why)) = again {
        let msg = format!("Couldn't connect to {}: {}", bound.name, why);
        if let Some(job) = crate::engine::cancel::binding() {
            let _ = job.delay_failure.set(why);
        }
        app.record_fault(&msg);
        app.record_error(msg);
    }
    shared.state.lock().unwrap().reconnecting = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_config::SpeakerSettings;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_speaker_that_doesnt_play_shows_its_stored_delay() {
        let app = App::for_tests();
        app.user_config
            .lock()
            .unwrap()
            .speaker_settings
            .insert("uuid:kitchen".into(), SpeakerSettings { delay_change_ms: -50, ..Default::default() });
        let s = app.delay_status_of("uuid:kitchen");
        assert_eq!((s.kind, s.delay_ms, s.own_delay_ms, s.change_ms), (Kind::Upnp, 150, 200, -50));
        assert_eq!(s.limits, Some(Limits { remove_ms: 200, add_ms: 1000 }));
        assert_eq!((s.applies, s.progress, s.notice), (Ok(Applies::Live), Progress::Done, None));
        assert_eq!(app.delay_status(), None, "nothing plays");
    }

    /// A cut-out while delay was removed (the speaker re-buffered, or it
    /// stopped responding) changes nothing: the app offers *Add 50 ms*
    /// (never past the speaker's own delay), or the steady delay for an
    /// AirPlay speaker on its short one, until it is used, closed or the
    /// delay is changed.
    #[test]
    fn a_cut_out_offers_fifty_ms_and_changes_nothing() {
        let app = App::for_tests();
        app.change_delay(Some("uuid:kitchen"), Request::Remove(120)).unwrap();
        app.delay_for_upnp("uuid:kitchen");
        // The stream saw it run dry.
        app.delay_cut_out(CutOut { removed_ms: 120 });
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        let s = app.delay_status_of("uuid:kitchen");
        assert_eq!(s.change_ms, -120, "nothing went back");
        assert_eq!(s.offer.map(|o| o.what), Some(Offered::Add(OFFER_ADD_MS)));
        assert_eq!(app.delay.catch_up().target_ms(), -120);
        // Taken: 50 ms added, and the offer goes.
        assert!(app.take_delay_offer("uuid:kitchen"));
        let s = app.delay_status_of("uuid:kitchen");
        assert_eq!((s.change_ms, s.offer), (-70, None));
        assert!(!app.take_delay_offer("uuid:kitchen"));
        // Less removed than 50 ms: only that much is offered.
        app.change_delay(Some("uuid:kitchen"), Request::Set(-20)).unwrap();
        app.note_cut_out("uuid:kitchen");
        assert_eq!(app.delay_status_of("uuid:kitchen").offer.map(|o| o.what), Some(Offered::Add(20)));
        // A change of the delay ends it; so does its ×.
        app.change_delay(Some("uuid:kitchen"), Request::Remove(10)).unwrap();
        assert_eq!(app.delay_status_of("uuid:kitchen").offer, None);
        app.note_cut_out("uuid:kitchen");
        app.close_delay_offer("uuid:kitchen");
        assert_eq!(app.delay_status_of("uuid:kitchen").offer, None);
        // Nothing removed: nothing offered.
        app.change_delay(Some("uuid:kitchen"), Request::Set(0)).unwrap();
        app.note_cut_out("uuid:kitchen");
        assert_eq!(app.delay_status_of("uuid:kitchen").offer, None);
        // An AirPlay speaker on its short delay: the steady one.
        app.user_config
            .lock()
            .unwrap()
            .speaker_settings
            .insert(OFFICE.into(), SpeakerSettings { delay_choice: Some(DelayChoice::Short), ..Default::default() });
        app.note_cut_out(OFFICE);
        assert_eq!(app.delay_status_of(OFFICE).offer.map(|o| o.what), Some(Offered::UseSteady));
        assert!(app.take_delay_offer(OFFICE));
        assert_eq!(app.delay_status_of(OFFICE).choice, Some(DelayChoice::Steady));
        app.request_shutdown();
    }

    /// *Set the delay…* sets the delay itself: the speaker's own delay
    /// plus what is removed or added. A figure it can't play with becomes
    /// the nearest it can; *Use it* goes back to its own delay.
    #[test]
    fn set_delay_sets_the_delay_itself() {
        let app = App::for_tests();
        // A UPnP speaker's own delay is 200 ms here.
        assert_eq!(app.delay_status_of("uuid:kitchen").own_delay_ms, 200);
        let out = app.set_delay_to("uuid:kitchen", 150).unwrap();
        assert!(!out.clamped);
        let s = app.delay_status_of("uuid:kitchen");
        assert_eq!((s.delay_ms, s.change_ms), (150, -50));
        app.set_delay_to("uuid:kitchen", 450).unwrap();
        assert_eq!(app.delay_status_of("uuid:kitchen").delay_ms, 450);
        // More than it can play with: the most it can.
        let out = app.set_delay_to("uuid:kitchen", 60_000).unwrap();
        let s = app.delay_status_of("uuid:kitchen");
        assert!(out.clamped);
        assert_eq!(s.delay_ms, 200 + s.limits.unwrap().add_ms);
        app.use_default_delay("uuid:kitchen").unwrap();
        let s = app.delay_status_of("uuid:kitchen");
        assert_eq!((s.delay_ms, s.change_ms), (200, 0));
        app.request_shutdown();
    }

    /// A Sendspin speaker's figure is the delay its stream runs at. What a
    /// change is counted from, the least delay and the room to add are
    /// what the speaker asks for (what it plays at once it connects
    /// again), whatever the stream runs at.
    #[test]
    fn a_sendspin_figure_follows_the_running_stream_and_its_limits_what_the_speaker_asks_for() {
        const DESK: &str = "sendspin:desk";
        let status = |app: &App, own: u32, added: i32, runs: Option<u32>| {
            app.user_config.lock().unwrap().speaker_settings
                .insert(DESK.into(), SpeakerSettings { delay_change_ms: added, ..Default::default() });
            let live = Live { sendspin_own_ms: Some(own), sendspin_add_max_ms: Some(1500), sendspin_running_ms: runs, ..Default::default() };
            app.status_with(DESK, "Desk".into(), Kind::Sendspin, &live, runs.is_some())
        };
        for (own, added, runs, shown) in [
            // The stream runs at what the speaker asks for.
            (200, 0, Some(200), 200),
            (200, 300, Some(500), 500),
            // The speaker asked for 800 ms and, during playback, for 200.
            (200, 0, Some(800), 800),
            (200, 300, Some(1100), 1100),
            // It asked for more and the sender has yet to take that up.
            (800, 0, Some(200), 800),
            // Nothing is known of a stream.
            (200, 300, None, 500),
        ] {
            let app = App::for_tests();
            let s = status(&app, own, added, runs);
            let case = format!("asks for {own} ms, {added} ms added, runs at {runs:?}");
            assert_eq!(s.figure.with_change(s.change_ms), shown, "{case}");
            assert_eq!((s.own_delay_ms, s.figure.own_ms, s.change_ms), (own, own, added), "{case}");
            assert_eq!((s.adjustment_floor_ms, s.limits), (0, Some(Limits { remove_ms: 0, add_ms: 1500 })), "{case}");
        }
        // While a change is on its way the figure is where it ends, as for
        // every speaker that connects again to apply one.
        let app = App::for_tests();
        {
            let mut state = app.delay.state();
            state.reconnect_for = Some(DESK.into());
            state.schedule.press(Instant::now());
        }
        let s = status(&app, 200, 100, Some(800));
        assert_eq!((s.progress, s.figure.with_change(s.change_ms)), (Progress::WillReconnect, 300));
    }

    #[test]
    fn each_session_starts_with_the_speakers_stored_change() {
        let app = App::for_tests();
        {
            let mut uc = app.user_config.lock().unwrap();
            uc.speaker_settings.insert("uuid:kitchen".into(), SpeakerSettings { delay_change_ms: -125, ..Default::default() });
            uc.speaker_settings.insert("sendspin:desk".into(), SpeakerSettings { delay_change_ms: 300, ..Default::default() });
            uc.speaker_settings.insert(
                OFFICE.into(),
                SpeakerSettings {
                    steady_delay_change_ms: -300,
                    delay_change_ms: 50,
                    delay_choice: Some(DelayChoice::Steady),
                    ..Default::default()
                },
            );
        }
        // UPnP: the stream's catch-up, from the speaker's first fetch.
        app.delay_for_upnp("uuid:kitchen");
        let catch_up = app.delay.catch_up();
        assert_eq!((catch_up.target_ms(), catch_up.ms_to_go()), (-125, -125));
        // Sendspin: the lead it is given.
        assert_eq!(app.delay_for_sendspin("sendspin:desk"), 300);
        // AirPlay: the delay asked for, on each choice.
        let office = crate::airplay::raop_transcripts::receiver_at("192.168.1.9".parse().unwrap(), 5000, "0D0000000042", &[0, 1]);
        assert_eq!(app.delay_for_airplay(&office).latency_ms, 1700);
        app.user_config.lock().unwrap().speaker_settings.get_mut(OFFICE).unwrap().delay_choice = Some(DelayChoice::Short);
        assert_eq!(app.delay_for_airplay(&office).latency_ms, 350);
        assert_eq!(app.delay.state().started, Some((OFFICE.to_string(), 50)));
    }

    #[test]
    fn a_receivers_requests_offer_its_saved_calm_lead_on_the_next_session() {
        use crate::airplay::{ap2_resend::Retransmitter, timing::ResendStats};
        let app = App::for_tests();
        let start = Instant::now();
        let addr: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let mut now = start;
        let old = Arc::new(ResendStats::default());
        app.record_airplay_sample(1, OFFICE, 400, old.loss(), now);
        for _ in 0..30 {
            now += Duration::from_secs(1);
            old.originals.fetch_add(126, Ordering::Relaxed);
            old.sounding.fetch_add(126, Ordering::Relaxed);
            app.record_airplay_sample(1, OFFICE, 400, old.loss(), now);
        }
        assert_eq!(app.speaker_settings(OFFICE).airplay_calm_lead_ms, Some(400));
        let counts = Arc::new(ResendStats::default());
        let mut receiver = Retransmitter::new(addr.ip(), counts.clone(), OFFICE.into());
        app.set_delay_choice(OFFICE, DelayChoice::Short).unwrap();
        app.record_airplay_sample(2, OFFICE, 300, counts.loss(), now);
        for _ in 0..2 {
            now += Duration::from_secs(1);
            counts.originals.fetch_add(125, Ordering::Relaxed);
            counts.sounding.fetch_add(125, Ordering::Relaxed);
            assert!(receiver.intake(&[0x80,0xd5,0,1,0,10,0,2], addr));
            app.record_airplay_sample(2, OFFICE, 300, counts.loss(), now);
        }
        let status = app.delay_status_of(OFFICE);
        assert_eq!(status.offer.map(|o| o.what), Some(Offered::Add(100)));
        assert_eq!(status.calm_lead_ms, Some(400));
        assert_eq!(app.delay_status_of("airplay:another").offer, None);
        assert_eq!(app.delay_status_of("airplay:another").calm_lead_ms, None);
        app.close_delay_offer(OFFICE);
        app.record_airplay_sample(2, OFFICE, 300, counts.loss(), now);
        assert_eq!(app.delay_status_of(OFFICE).offer, None);
        app.request_shutdown();
    }

    /// A HomePod's connect asks for at least its floor: its model's until it
    /// has reported what it needs, then that need plus the margin. A change
    /// stored below the floor stays as stored. A stereo pair of minis has a
    /// mini's floor.
    #[test]
    fn a_homepod_connect_asks_for_at_least_its_floor() {
        use crate::airplay::discovery::{StereoPair, FEAT_AUDIO, FEAT_PTP, FEAT_TRANSIENT_PAIRING};
        let app = App::for_tests();
        let homepod = |mac: &str, model: &str| AirPlayRenderer {
            friendly_name: "Kitchen".into(),
            mac_id: mac.into(),
            ip: "192.168.1.40".parse().unwrap(),
            port: 7000,
            airplay_port: Some(7000),
            encryption_types: vec![0],
            codecs: vec![0, 1],
            password_protected: false,
            encryption_key_required: false,
            features: Some(FEAT_AUDIO | FEAT_PTP | FEAT_TRANSIENT_PAIRING),
            pk: None,
            model: Some(model.into()),
            group: None,
            pair: None,
            raop: Default::default(),
            firmware: None,
        };
        let mini = homepod("0E0000000061", "AudioAccessory5,1");
        let id = mini.stable_id();
        let store = |change: i32, choice| {
            app.user_config.lock().unwrap().speaker_settings.insert(
                id.clone(),
                SpeakerSettings { delay_change_ms: change, delay_choice: Some(choice), ..Default::default() },
            );
        };
        store(-150, DelayChoice::Short);
        let d = app.delay_for_airplay(&mini);
        assert_eq!((d.homepod_realtime, d.homepod_latency_ms), (true, super::super::HOMEPOD_MINI_FLOOR_MS));
        assert_eq!(app.delay.state().started, Some((id.clone(), -80)), "the session begins with the change that applies");
        // It said it needs 100 ms.
        app.delay.note_need(&id, 100);
        assert_eq!(app.delay_for_airplay(&mini).homepod_latency_ms, 150);
        assert_eq!(app.user_config.lock().unwrap().speaker_settings[&id].delay_change_ms, -150, "what was stored stays");
        // On Steady, the profile it may fall back to keeps the floor too.
        store(-150, DelayChoice::Steady);
        let d = app.delay_for_airplay(&mini);
        assert_eq!((d.homepod_realtime, d.homepod_latency_ms), (false, 150));
        // Above the floor nothing is raised.
        store(-25, DelayChoice::Short);
        assert_eq!(app.delay_for_airplay(&mini).homepod_latency_ms, 175);
        // Another HomePod's floor, before it reports.
        let other = homepod("0E0000000062", "AudioAccessory6,1");
        app.user_config.lock().unwrap().speaker_settings.insert(
            other.stable_id(),
            SpeakerSettings { delay_change_ms: -150, delay_choice: Some(DelayChoice::Short), ..Default::default() },
        );
        assert_eq!(app.delay_for_airplay(&other).homepod_latency_ms, super::super::HOMEPOD_OTHER_FLOOR_MS);
        // A pair of minis.
        let pair = AirPlayRenderer {
            pair: Some(StereoPair {
                tsid: "kitchen-pair".into(),
                members: vec![homepod("0E0000000063", "AudioAccessory5,1"), homepod("0E0000000064", "AudioAccessory5,1")],
                expected: 2,
            }),
            ..homepod("0E0000000063", "AudioAccessory5,1")
        };
        app.user_config.lock().unwrap().speaker_settings.insert(
            pair.stable_id(),
            SpeakerSettings { delay_change_ms: -190, delay_choice: Some(DelayChoice::Short), ..Default::default() },
        );
        assert_eq!(app.delay_for_airplay(&pair).homepod_latency_ms, super::super::HOMEPOD_MINI_FLOOR_MS);
        app.request_shutdown();
    }

    /// A speaker added by its address announced nothing over AirPlay 1, so
    /// its connect and its row agree: no known family, Steady by default,
    /// whatever its `/info` said of AirPlay 2.
    #[test]
    fn a_speaker_added_by_its_address_is_of_no_known_family() {
        use crate::manual_speakers::{airplay_renderer, ManualKind, ManualSpeaker};
        let entry = ManualSpeaker { kind: ManualKind::AirPlay, name: "Garage".into(), host: "192.0.2.40".into(), port: 7000 };
        let r = airplay_renderer(&entry, "192.0.2.40".parse().unwrap(), None);
        assert_eq!(airplay_family(&r), Family::Unknown);
        let app = App::for_tests();
        let s = app.delay_status_of(&r.stable_id());
        assert_eq!((s.kind, s.choice), (Kind::AirPlay { buffered_on_steady: false, family: Family::Unknown }, Some(DelayChoice::Steady)));
        app.request_shutdown();
    }

    #[test]
    fn resetting_an_inherited_delay_adopts_the_current_default_for_one_speaker() {
        let app = App::for_tests();
        app.user_config.lock().unwrap().airplay_latency_ms = 500;
        let first = "airplay:0A0000000001";
        let second = "airplay:0A0000000002";
        let before = app.delay_status_of(first);
        let other = app.delay_status_of(second);
        assert!(app.delay_carried_over(first, before.kind));
        app.reset_carried_delay(first);
        let after = app.delay_status_of(first);
        assert!(!app.delay_carried_over(first, after.kind));
        assert_eq!((after.choice, after.figure.with_change(after.change_ms)), (before.choice, super::super::SHORT_BASE_MS));
        assert!(app.delay_carried_over(second, other.kind));
        assert_eq!(app.delay_status_of(second), other);
        app.request_shutdown();
    }

    #[test]
    fn a_change_is_stored_at_once_and_stops_at_the_limit() {
        let app = App::for_tests();
        let out = app.change_delay(Some("uuid:kitchen"), Request::Remove(150)).unwrap();
        assert_eq!((out.from_ms, out.to_ms, out.clamped), (0, -150, false));
        let out = app.change_delay(Some("uuid:kitchen"), Request::Remove(100)).unwrap();
        assert_eq!((out.from_ms, out.to_ms, out.clamped), (-150, -200, true));
        assert_eq!(out.status.change_ms, -200);
        assert_eq!(app.user_config.lock().unwrap().speaker_settings["uuid:kitchen"].delay_change_ms, -200);
        // Back to the speaker's own delay: nothing is kept for it.
        app.change_delay(Some("uuid:kitchen"), Request::Set(0)).unwrap();
        assert!(!app.user_config.lock().unwrap().speaker_settings.contains_key("uuid:kitchen"));
        // No speaker plays: nothing to change.
        assert_eq!(app.change_delay(None, Request::Remove(25)), Err(Unchangeable::NoSpeaker));
        assert_eq!(
            app.change_delay(Some(crate::sendspin_app::MA_OUTPUT_ID), Request::Remove(25)),
            Err(Unchangeable::MusicAssistant)
        );
        app.request_shutdown();
    }

    #[test]
    fn each_choice_keeps_its_change_and_the_switch_says_so() {
        let app = App::for_tests();
        let id = "airplay:AA0000000001";
        assert_eq!(app.delay_status_of(id).choice, Some(DelayChoice::Steady));
        app.change_delay(Some(id), Request::Remove(300)).unwrap();
        let s = app.set_delay_choice(id, DelayChoice::Short).unwrap();
        assert_eq!((s.choice, s.change_ms, s.delay_ms), (Some(DelayChoice::Short), 0, 300));
        assert_eq!(s.notice, Some(Notice::ChoiceSwitched { to: DelayChoice::Short, now_ms: 0, other_ms: -300 }));
        app.change_delay(Some(id), Request::Remove(100)).unwrap();
        assert_eq!(app.delay_status_of(id).notice, None, "a change ends the notice");
        let s = app.set_delay_choice(id, DelayChoice::Steady).unwrap();
        assert_eq!((s.change_ms, s.delay_ms), (-300, 1700));
        // Speakers without a choice refuse one.
        assert!(app.set_delay_choice("uuid:kitchen", DelayChoice::Short).is_err());
        app.request_shutdown();
    }

    const OFFICE: &str = "airplay:0D0000000042";

    /// A speaker that plays, as far as the engine's thread can tell, whose
    /// connects the test scripts: each takes `hold`, and those numbered in
    /// `fails` aren't accepted.
    struct ScriptedSpeaker {
        hold: Duration,
        fails: Vec<usize>,
        /// Each connect: when it began, and what was removed or added then.
        connects: Mutex<Vec<(Instant, i32)>>,
        running: AtomicBool,
        overlapped: AtomicBool,
    }

    impl ScriptedSpeaker {
        fn new(hold: Duration, fails: &[usize]) -> Arc<Self> {
            Arc::new(Self {
                hold,
                fails: fails.to_vec(),
                connects: Mutex::new(Vec::new()),
                running: AtomicBool::new(false),
                overlapped: AtomicBool::new(false),
            })
        }

        fn connects(&self) -> Vec<(Instant, i32)> {
            self.connects.lock().unwrap().clone()
        }
    }

    impl Connector for ScriptedSpeaker {
        fn bound(&self, _: &Arc<App>) -> Option<Bound> {
            Some(Bound {
                id: OFFICE.into(),
                name: "Office".into(),
                kind: Kind::AirPlay { buffered_on_steady: false, family: Family::Unknown },
                live: Live::default(),
            })
        }

        fn connect_again(&self, app: &Arc<App>, id: &str) -> Result<(), Option<String>> {
            if self.running.swap(true, Ordering::AcqRel) {
                self.overlapped.store(true, Ordering::Release);
            }
            let change = app.user_config.lock().unwrap().speaker_settings.get(id).map_or(0, |s| s.steady_delay_change_ms);
            let n = {
                let mut c = self.connects.lock().unwrap();
                c.push((Instant::now(), change));
                c.len() - 1
            };
            // The connect itself: seconds on a real speaker.
            std::thread::sleep(self.hold);
            self.running.store(false, Ordering::Release);
            if self.fails.contains(&n) {
                return Err(Some("the speaker refused the session".into()));
            }
            // A session that came up began with the stored change.
            app.delay.state().started = Some((id.to_string(), change));
            Ok(())
        }
    }

    /// The app, with Office playing since a session that began with
    /// nothing removed, and the engine's thread running with `speaker`
    /// and short waits.
    fn with_office(speaker: &Arc<ScriptedSpeaker>) -> Arc<App> {
        let app = App::for_tests();
        {
            let mut state = app.delay.state();
            state.schedule = Schedule::with(Duration::from_millis(40), Duration::from_millis(150));
            state.started = Some((OFFICE.into(), 0));
        }
        let (weak, shared, speaker) = (Arc::downgrade(&app), app.delay.shared.clone(), speaker.clone());
        std::thread::spawn(move || run_worker(weak, shared, &*speaker));
        app
    }

    /// A press on Office while it plays (what `change_delay` does then).
    fn press(app: &App, change_ms: i32) {
        {
            let mut uc = app.user_config.lock().unwrap();
            let entry = uc.speaker_settings.entry(OFFICE.into()).or_default();
            entry.delay_choice = Some(DelayChoice::Steady);
            entry.steady_delay_change_ms = change_ms;
        }
        let mut state = app.delay.state();
        state.changes += 1;
        state.notice = None;
        state.reconnect_for = Some(OFFICE.into());
        state.schedule.press(Instant::now());
        drop(state);
        app.delay.wake();
    }

    #[test]
    fn a_change_reconnects_once_the_presses_stop() {
        let speaker = ScriptedSpeaker::new(Duration::from_millis(20), &[]);
        let app = with_office(&speaker);
        let pressed = Instant::now();
        press(&app, -100);
        assert_eq!(app.delay_status_of(OFFICE).progress, Progress::WillReconnect);
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        let connects = speaker.connects();
        assert_eq!(connects.len(), 1);
        assert!(connects[0].0 >= pressed + Duration::from_millis(40));
        assert_eq!(connects[0].1, -100);
        assert_eq!(app.delay_status_of(OFFICE).progress, Progress::Done);
        app.request_shutdown();
    }

    #[test]
    fn presses_during_a_reconnect_make_one_more_after_it() {
        let speaker = ScriptedSpeaker::new(Duration::from_millis(100), &[]);
        let app = with_office(&speaker);
        press(&app, -100);
        // Once it runs, two more presses.
        while speaker.connects().is_empty() {
            app.delay.wait_idle(Duration::from_millis(10));
        }
        assert_eq!(app.delay_status_of(OFFICE).progress, Progress::Reconnecting { from_ms: 0 });
        press(&app, -125);
        press(&app, -150);
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        let connects = speaker.connects();
        assert_eq!(connects.iter().map(|c| c.1).collect::<Vec<_>>(), [-100, -150]);
        assert!(connects[1].0 >= connects[0].0 + Duration::from_millis(150), "too soon after the one before");
        assert!(!speaker.overlapped.load(Ordering::Acquire));
        app.request_shutdown();
    }

    #[test]
    fn a_value_the_speaker_refuses_goes_back_to_the_one_it_had() {
        let speaker = ScriptedSpeaker::new(Duration::from_millis(10), &[0]);
        let app = with_office(&speaker);
        press(&app, -200);
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        // Once more with what it had, after the usual spacing.
        let connects = speaker.connects();
        assert_eq!(connects.iter().map(|c| c.1).collect::<Vec<_>>(), [-200, 0]);
        assert!(connects[1].0 >= connects[0].0 + Duration::from_millis(150));
        let s = app.delay_status_of(OFFICE);
        assert_eq!(s.change_ms, 0);
        assert_eq!(s.notice, Some(Notice::NotAccepted { tried_ms: -200, back_to_ms: 0 }));
        // Not a dropout: nothing was said.
        assert_eq!(app.current_error(), None);
        // The next change ends the notice.
        press(&app, -25);
        assert_eq!(app.delay_status_of(OFFICE).notice, None);
        app.request_shutdown();
    }

    #[test]
    fn when_neither_value_is_accepted_it_is_a_dropout() {
        let speaker = ScriptedSpeaker::new(Duration::from_millis(10), &[0, 1]);
        let app = with_office(&speaker);
        press(&app, -200);
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        assert_eq!(speaker.connects().len(), 2, "no third try");
        let said = app.current_error().unwrap_or_default();
        assert!(said.starts_with("Couldn't connect to Office"), "{said}");
        app.request_shutdown();
    }

    #[test]
    fn a_change_back_before_the_reconnect_needs_none() {
        let speaker = ScriptedSpeaker::new(Duration::from_millis(10), &[]);
        let app = with_office(&speaker);
        press(&app, -25);
        press(&app, 0);
        assert!(app.delay.wait_idle(Duration::from_secs(5)));
        assert!(speaker.connects().is_empty());
        app.request_shutdown();
    }

    #[test]
    fn the_engine_thread_saves_what_changed() {
        let dir = std::env::temp_dir().join(format!("sts-delay-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let app = App::with_settings(
            App::test_config(),
            crate::user_config::UserConfig::at_path(path.clone()),
            None,
            None,
        );
        app.change_delay(Some("uuid:kitchen"), Request::Add(100)).unwrap();
        assert!(app.delay.wait_idle(Duration::from_secs(5)), "the change wasn't saved");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        app.request_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("\"delay_change_ms\": 100"), "{text}");
    }
}
