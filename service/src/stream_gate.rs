//! The gate for `/stream.raw`: who may pull the audio stream.
//!
//! One rule, applied per request and when pruning open streams:
//!
//! This PC can always fetch. Every network fetch needs streaming enabled
//! and a live speaker grant. Explicit blocks precede grants and the choice
//! for devices outside those grants. The same rule prunes open streams.
//!
//! A grant is a set of addresses handed to a speaker for as long as its
//! session lasts: [`StreamGate::grant`] returns a [`Grant`] that the
//! session owns, and dropping the session drops the grant, which revokes
//! the addresses. That gives three properties:
//!
//! - **No race between overlapping bring-ups.** Two speakers being
//!   selected at once (GUI click racing a tray Enable, a remote
//!   `/api/select`, launch auto-reconnect) each hold their own grant;
//!   neither can clear the other's.
//! - **Nothing to forget to clear.** The grant's lifetime *is* the
//!   session's lifetime — a failed bring-up drops it on the error path
//!   by construction, and a replaced/stopped session revokes on drop.
//! - **Never blocks on the session lock.** The gate has one tiny mutex
//!   of its own, so the HTTP accept thread (which consults it per
//!   request) can't be parked behind a SOAP call that another thread is
//!   making while holding `App::session`.
//!
//! A speaker's grant also carries the devices the person allowed for that
//! speaker (a sub, a surround, the other speaker of a pair that asks for
//! the sound itself): they are admitted exactly while it is, and allowing
//! or no longer allowing one changes the live grant at once (see
//! [`StreamGate::grant_beside`]).
//!
//! Pruning existing connections uses [`StreamGate::snapshot`]: a copy of
//! the allow-set taken under the brief lock, then applied as a pure
//! predicate — so the hub's subscriber lock (taken by the audio thread
//! per packet) is never held while waiting on anything.

use crate::user_config::ListeningMode;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A network peer, including the interface of an IPv6 link-local address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Peer {
    pub ip: IpAddr,
    pub scope: u32,
}

impl From<IpAddr> for Peer {
    fn from(ip: IpAddr) -> Self { Self { ip: canonical_ip(ip), scope: 0 } }
}

impl From<std::net::SocketAddr> for Peer {
    fn from(addr: std::net::SocketAddr) -> Self {
        let mut peer = Self::from(addr.ip());
        if let std::net::SocketAddr::V6(v6) = addr {
            if v6.ip().is_unicast_link_local() { peer.scope = v6.scope_id(); }
        }
        peer
    }
}

impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.ip)?;
        if self.scope != 0 { write!(f, "%{}", self.scope)?; }
        Ok(())
    }
}

impl From<Peer> for String { fn from(peer: Peer) -> Self { peer.to_string() } }
impl TryFrom<String> for Peer {
    type Error = String;
    fn try_from(value: String) -> Result<Self, String> { value.parse() }
}

impl std::str::FromStr for Peer {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ip, scope) = s.split_once('%').unwrap_or((s, "0"));
        let ip = ip.parse().map_err(|_| "invalid address")?;
        let scope = scope.parse().map_err(|_| "invalid interface")?;
        if scope != 0 && !matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local()) {
            return Err("unexpected interface".into());
        }
        Ok(Self { ip: canonical_ip(ip), scope })
    }
}

/// A refusal from the same address is surfaced to the user at most this
/// often — Sonos re-probes a refused URL every few seconds.
pub const REFUSAL_REPORT_INTERVAL: Duration = Duration::from_secs(60);

struct GateState {
    grants: HashMap<u64, Granted>,
    /// Ended offers still identify whose address a refused reader used.
    ended: VecDeque<(u64, String)>,
    mode: ListeningMode,
    blocked: HashSet<Peer>,
}

impl GateState {
    fn end(&mut self, id: u64) {
        if let Some(speaker) = self.grants.remove(&id).and_then(|g| g.speaker) {
            self.ended.push_back((id, speaker));
            if self.ended.len() > ENDED_KEPT { self.ended.pop_front(); }
        }
    }
}

pub struct StreamGate {
    state: Mutex<GateState>,
    /// `App::streaming_enabled` itself (the same `Arc`): a copy could
    /// drift from it and refuse the speaker being played on, or admit
    /// devices after the user stopped streaming.
    streaming: Arc<AtomicBool>,
    /// Whether an address is one of this machine's own, asked at each
    /// check: the PC's addresses change as it moves between networks.
    is_this_pc: fn(IpAddr) -> bool,
    next_id: AtomicU64,
    /// Last time a refusal from each peer was reported (rate limit).
    refusals: Mutex<HashMap<IpAddr, Instant>>,
}

/// What one live grant admits (canonical addresses).
struct Granted {
    /// A superseded setup stops granting even while its SOAP request finishes.
    cancelled: Option<Arc<AtomicBool>>,
    /// The speaker it was issued for, when it belongs to one.
    speaker: Option<String>,
    /// The speaker's own addresses, including rooms admitted for this session.
    ips: Vec<IpAddr>,
    /// A Sonos coordinator handoff keeps the original speaker’s permissions
    /// as well. Each set can still be revoked under the id that granted it.
    permissions: Vec<SpeakerPermissions>,
}

#[derive(Clone)]
struct SpeakerPermissions {
    names: Vec<String>,
    allowed: Vec<Peer>,
}

impl Granted {
    fn admits(&self, peer: Peer) -> bool {
        (peer.scope == 0 && self.ips.contains(&peer.ip)) || self.permissions.iter().any(|p| p.allowed.contains(&peer))
    }

    fn is_for(&self, key: &str) -> bool {
        self.permissions.iter().any(|p| p.names.iter().any(|id| id == key))
    }
}

/// Who a request for the stream asked beside (see [`StreamGate::offered_by`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// The connection of this speaker, with that connection's number: the
    /// one in the request's address, live or ended lately, or the only one
    /// live when the request named none.
    By(String, u64),
    /// No speaker plays, and the request named no connection.
    NoSpeaker,
    /// No speaker can be named: the connection in the address is unknown,
    /// or several are live and the request named none.
    Unknown,
}

/// How many ended grants [`StreamGate::offered_by`] still names.
const ENDED_KEPT: usize = 32;

/// Addresses admitted for as long as this value lives. Owned by the
/// speaker session it was issued for; dropping it revokes them.
pub struct Grant {
    gate: Arc<StreamGate>,
    id: u64,
    ips: Vec<IpAddr>,
}

impl Grant {
    pub fn id(&self) -> u64 { self.id }

    pub fn ips(&self) -> &[IpAddr] {
        &self.ips
    }

    /// Admit rooms named by this speaker until its session ends.
    pub fn include_rooms(&mut self, rooms: &[IpAddr]) {
        self.ips.extend(rooms.iter().copied().map(canonical_ip));
        self.ips.sort();
        self.ips.dedup();
        if let Some(g) = self.gate.state.lock().unwrap().grants.get_mut(&self.id) {
            g.ips.clone_from(&self.ips);
        }
    }

    /// The stream itself continued on another coordinator. Keep the rooms
    /// and permissions of the earlier connection until the person switches.
    pub(crate) fn continue_from(&mut self, earlier: &Grant) {
        self.include_rooms(earlier.ips());
        let mut state = self.gate.state.lock().unwrap();
        let Some(previous) = state.grants.get(&earlier.id).map(|g| g.permissions.clone()) else { return };
        if let Some(g) = state.grants.get_mut(&self.id) {
            for permission in previous {
                if !permission.names.iter().any(|id| g.is_for(id)) {
                    g.permissions.push(permission);
                }
            }
        }
    }

}

impl Drop for Grant {
    fn drop(&mut self) {
        self.gate.state.lock().unwrap().end(self.id);
    }
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant").field("id", &self.id).field("ips", &self.ips).finish()
    }
}

/// Why a device may not pull the stream right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Streaming is disabled: only this PC may listen.
    StreamingOff,
    /// No live speaker, or Always block it refused this reader.
    NotGranted,
    /// An explicit Stop applies to every speaker.
    Blocked,
}

impl Refusal {
    /// The reason in a few words, for the refused device's 403 and the
    /// log, including whether the person explicitly blocked this device.
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::StreamingOff => "streaming is disabled on this PC",
            Refusal::Blocked => "this device is blocked from playing the stream",
            Refusal::NotGranted => "this device is not allowed to play the stream",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission { Expected, TellMe }

fn decide(
    peer: Peer, mode: ListeningMode, streaming: bool, active: bool,
    is_this_pc: fn(IpAddr) -> bool, granted: bool, blocked: bool,
) -> Result<Admission, Refusal> {
    let ip = peer.ip;
    if ip.is_loopback() || (peer.scope == 0 && !ip.is_unspecified() && !ip.is_multicast() && is_this_pc(ip)) {
        return Ok(Admission::Expected);
    }
    if blocked { return Err(Refusal::Blocked); }
    if !streaming { return Err(Refusal::StreamingOff); }
    if !active { return Err(Refusal::NotGranted); }
    if granted { return Ok(Admission::Expected); }
    match mode {
        ListeningMode::AlwaysBlock => Err(Refusal::NotGranted),
        ListeningMode::TellMe => Ok(Admission::TellMe),
        ListeningMode::AlwaysAllow => Ok(Admission::Expected),
    }
}

/// A point-in-time copy of the allow-set: a pure predicate for pruning.
#[derive(Clone, Debug)]
pub struct AllowSnapshot {
    mode: ListeningMode,
    blocked: HashSet<Peer>,
    streaming: bool,
    is_this_pc: fn(IpAddr) -> bool,
    active: bool,
    granted: Vec<Peer>,
}

impl AllowSnapshot {
    pub fn streaming(&self) -> bool {
        self.streaming
    }

    pub fn allows(&self, peer: IpAddr) -> bool {
        self.allows_peer(peer.into())
    }

    pub fn allows_peer(&self, peer: Peer) -> bool {
        decide(peer, self.mode, self.streaming, self.active, self.is_this_pc, self.granted.contains(&peer), self.blocked.contains(&peer)).is_ok()
    }
}

impl StreamGate {
    /// `streaming`: the app's streaming-enabled flag itself.
    /// `is_this_pc`: whether an address (IPv4 as such, not mapped) belongs
    /// to this host; the app passes [`is_local_address`].
    pub fn new(
        mode: ListeningMode,
        streaming: Arc<AtomicBool>,
        is_this_pc: fn(IpAddr) -> bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState { mode, blocked: HashSet::new(), grants: HashMap::new(), ended: VecDeque::new() }),
            streaming,
            is_this_pc,
            next_id: AtomicU64::new(1),
            refusals: Mutex::new(HashMap::new()),
        })
    }

    fn streaming(&self) -> bool {
        self.streaming.load(Ordering::Acquire)
    }

    pub fn mode(&self) -> ListeningMode { self.state.lock().unwrap().mode }

    pub fn set_mode(&self, mode: ListeningMode) { self.state.lock().unwrap().mode = mode; }

    pub fn set_blocked(&self, peers: impl IntoIterator<Item = Peer>) {
        self.state.lock().unwrap().blocked = peers.into_iter().collect();
    }

    /// Admit `ips` until the returned [`Grant`] is dropped. Addresses are
    /// canonicalised and de-duplicated; an empty grant is harmless.
    pub fn grant(self: &Arc<Self>, ips: impl IntoIterator<Item = IpAddr>) -> Grant {
        self.issue(Some(String::new()), ips, [])
    }

    /// [`grant`](Self::grant) for the session of `speaker` (its id): its
    /// own addresses `ips`, and `allowed`, the devices the person allowed
    /// for it, which [`allow_beside`](Self::allow_beside) and
    /// [`stop_allowing_beside`](Self::stop_allowing_beside) change while
    /// the grant lives.
    pub fn grant_beside(
        self: &Arc<Self>,
        speaker: &str,
        ips: impl IntoIterator<Item = IpAddr>,
        allowed: impl IntoIterator<Item = IpAddr>,
    ) -> Grant {
        self.issue(Some(speaker.to_string()), ips, allowed.into_iter().map(Peer::from))
    }

    pub fn issue(
        self: &Arc<Self>,
        speaker: Option<String>,
        ips: impl IntoIterator<Item = IpAddr>,
        allowed: impl IntoIterator<Item = Peer>,
    ) -> Grant {
        self.issue_for(speaker, Vec::new(), ips, allowed, None)
    }

    /// [`issue`](Self::issue) for a speaker that `aliases`, its other ids,
    /// name too: what is allowed or no longer allowed under any of them
    /// changes this grant.
    pub fn issue_for(
        self: &Arc<Self>,
        speaker: Option<String>,
        aliases: Vec<String>,
        ips: impl IntoIterator<Item = IpAddr>,
        allowed: impl IntoIterator<Item = Peer>,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Grant {
        let canonical = |ips: &mut dyn Iterator<Item = IpAddr>| {
            let mut list: Vec<IpAddr> = ips.map(canonical_ip).collect();
            list.sort();
            list.dedup();
            list
        };
        let list = canonical(&mut ips.into_iter());
        let mut allowed: Vec<Peer> = allowed.into_iter().collect();
        allowed.sort();
        allowed.dedup();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        if !cancelled.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
            let names = speaker.iter().cloned().chain(aliases).collect();
            let permissions = vec![SpeakerPermissions { names, allowed }];
            state.grants.insert(id, Granted { speaker, ips: list.clone(), permissions, cancelled });
        }
        Grant { gate: self.clone(), id, ips: list }
    }

    /// Cancelled setup workers may still be waiting on the speaker. Remove
    /// their grants under the same lock that checks cancellation on issue.
    pub(crate) fn revoke_cancelled_setups(&self) {
        let mut state = self.state.lock().unwrap();
        let cancelled: Vec<_> = state.grants.iter().filter_map(|(&id, g)| {
            g.cancelled.as_ref()?.load(Ordering::Acquire).then_some(id)
        }).collect();
        for id in cancelled { state.end(id); }
    }

    /// Admit `peer` beside every live grant of `speaker` (by any of its
    /// ids), for as long as each lives: a device the person allowed while
    /// that speaker plays.
    pub fn allow_beside(&self, speaker: &str, peer: impl Into<Peer>) {
        let peer = peer.into();
        for g in self.state.lock().unwrap().grants.values_mut().flat_map(|g| &mut g.permissions)
            .filter(|p| p.names.iter().any(|id| id == speaker)) {
            if !g.allowed.contains(&peer) {
                g.allowed.push(peer);
            }
        }
    }

    /// No longer admit `peer` as a device allowed beside `speaker` (by any
    /// of its ids). One of the speaker's own addresses stays admitted.
    pub fn stop_allowing_beside(&self, speaker: &str, peer: impl Into<Peer>) {
        let peer = peer.into();
        for g in self.state.lock().unwrap().grants.values_mut().flat_map(|g| &mut g.permissions)
            .filter(|p| p.names.iter().any(|id| id == speaker)) {
            g.allowed.retain(|a| *a != peer);
        }
    }

    /// May `peer` pull the stream right now? Brief lock only.
    pub fn allows(&self, peer: IpAddr) -> bool {
        self.check(peer).is_ok()
    }

    /// [`allows`](Self::allows), saying why not.
    pub fn check(&self, peer: IpAddr) -> Result<(), Refusal> {
        self.check_peer(peer.into())
    }

    pub fn check_peer(&self, peer: Peer) -> Result<(), Refusal> {
        self.admission(peer).map(|_| ())
    }

    pub fn admission(&self, peer: Peer) -> Result<Admission, Refusal> {
        let (mode, blocked, active, granted) = {
            let state = self.state.lock().unwrap();
            let active = state.grants.values().any(|g| g.speaker.is_some());
            let granted = state.grants.values().any(|g| g.admits(peer));
            (state.mode, state.blocked.contains(&peer), active, granted)
        };
        decide(peer, mode, self.streaming(), active, self.is_this_pc, granted, blocked)
    }

    /// Which live speaker to name for a reader playing now, including setup.
    pub fn live_offer(&self, offer: Option<u64>) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let grants = &state.grants;
        offer.filter(|id| grants.get(id).is_some_and(|g| g.speaker.is_some())).or_else(||
            grants.iter().filter(|(_, g)| g.speaker.is_some()).map(|(id, _)| *id).max())
    }

    /// Whose stream a request asked for: the connection whose number
    /// `offer` is (the one in the address the request used, live or ended
    /// lately), or with none the only connection live, including its setup.
    /// A request that names a connection no longer known, or none while
    /// several are live, can't be put beside any speaker; one that names
    /// none while none is live asked while no speaker played.
    pub fn offered_by(&self, offer: Option<u64>) -> Offer {
        let state = self.state.lock().unwrap();
        let grants = &state.grants;
        if let Some(id) = offer {
            if let Some(g) = grants.get(&id) {
                return g.speaker.clone().map_or(Offer::Unknown, |s| Offer::By(s, id));
            }
            return state.ended.iter().find(|(n, _)| *n == id).map_or(Offer::Unknown, |(n, s)| Offer::By(s.clone(), *n));
        }
        let mut owners = grants.iter().filter_map(|(id, g)| Some((g.speaker.as_ref()?, *id)));
        match (owners.next(), owners.next()) {
            (None, _) => Offer::NoSpeaker,
            (Some((speaker, id)), None) => Offer::By(speaker.clone(), id),
            (Some(_), Some(_)) => Offer::Unknown,
        }
    }

    pub fn peer_allowed_for(&self, speaker: &str, peer: Peer) -> bool {
        self.state.lock().unwrap().grants.values().any(|g| g.is_for(speaker) && g.admits(peer))
    }

    /// Addresses the speaker and its group can use independently of any
    /// additional device permission shown in Settings.
    pub(crate) fn speaker_addresses(&self) -> Vec<IpAddr> {
        self.state.lock().unwrap().grants.values().filter(|g| g.speaker.is_some())
            .flat_map(|g| g.ips.iter().copied()).collect()
    }

    pub fn grants_peer(&self, peer: Peer) -> bool {
        self.state.lock().unwrap().grants.values().any(|g| g.speaker.is_some() && g.admits(peer))
    }

    /// Is `peer` one of the addresses a live session granted, whatever
    /// the privacy setting? (The selected speaker, its group and the
    /// devices allowed for it.)
    pub fn is_granted(&self, peer: IpAddr) -> bool {
        self.grants_peer(peer.into())
    }

    pub fn snapshot(&self) -> AllowSnapshot {
        let state = self.state.lock().unwrap();
        let grants = &state.grants;
        let active = grants.values().any(|g| g.speaker.is_some());
        let granted = grants.values().flat_map(|g| g.ips.iter().copied().map(Peer::from).chain(g.permissions.iter().flat_map(|p| p.allowed.iter().copied()))).collect();
        AllowSnapshot {
            mode: state.mode, blocked: state.blocked.clone(),
            streaming: self.streaming(),
            is_this_pc: self.is_this_pc,
            granted,
            active,
        }
    }

    /// Record a refusal from `peer`; true if it should be shown to the
    /// user (first refusal, or the first after
    /// [`REFUSAL_REPORT_INTERVAL`]).
    pub fn note_refusal(&self, peer: IpAddr) -> bool {
        let peer = canonical_ip(peer);
        let now = Instant::now();
        let mut map = self.refusals.lock().unwrap();
        // Keep the map from growing without bound on a hostile LAN.
        map.retain(|_, t| now.duration_since(*t) < REFUSAL_REPORT_INTERVAL * 10);
        match map.get(&peer) {
            Some(t) if now.duration_since(*t) < REFUSAL_REPORT_INTERVAL => false,
            _ => {
                map.insert(peer, now);
                true
            }
        }
    }
}

/// Fold an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) back to plain
/// IPv4 so comparisons work regardless of what family the listening
/// socket handed us the peer in. Discovery records speakers as IPv4, but
/// a dual-stack bind can report v4 peers mapped.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
        IpAddr::V4(_) => ip,
    }
}

/// Does this host own `ip`? Binding a socket to an address succeeds only
/// for addresses assigned to a local interface, on every OS we run on —
/// no interface-enumeration crate needed. A device connecting from such an
/// address is this PC. An address given with `--advertise-ip` that
/// points at a proxy or NAT box is not one, so it can't open the gate to
/// everything behind it.
pub fn is_local_address(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// A gate with streaming enabled; the tests that need the flag keep
    /// their own handle on it.
    fn gate(privacy: bool, is_this_pc: fn(IpAddr) -> bool) -> Arc<StreamGate> {
        StreamGate::new(if privacy { ListeningMode::AlwaysBlock } else { ListeningMode::AlwaysAllow }, Arc::new(AtomicBool::new(true)), is_this_pc)
    }

    /// A PC whose only address besides loopback is 192.168.1.10.
    fn at_ten(peer: IpAddr) -> bool {
        peer == ip("192.168.1.10")
    }

    fn nowhere(_: IpAddr) -> bool {
        false
    }

    #[test]
    fn is_granted_ignores_privacy_setting() {
        let g = gate(false, nowhere);
        assert!(!g.is_granted(ip("192.168.1.50")));
        let grant = g.grant([ip("192.168.1.50")]);
        assert!(g.is_granted(ip("::ffff:192.168.1.50")));
        drop(grant);
        assert!(!g.is_granted(ip("192.168.1.50")));
    }

    /// What Settings, the panel and the service guide say about who can play
    /// the stream is what the gate does: a program on this PC can at any
    /// time; a device elsewhere only while a speaker plays, by the choice in
    /// Settings; the speaker that plays and the devices allowed for it can
    /// while it plays, whatever the choice.
    #[test]
    fn the_words_about_who_can_play_the_stream_are_the_gates_rule() {
        use ListeningMode::*;
        let reads = |peer: &str, mode, streaming, speaker_plays, granted, blocked|
            decide(ip(peer).into(), mode, streaming, speaker_plays, at_ten, granted, blocked).is_ok();
        for mode in [TellMe, AlwaysAllow, AlwaysBlock] {
            for here in ["127.0.0.1", "::1", "192.168.1.10"] {
                for speaker_plays in [false, true] {
                    assert!(reads(here, mode, false, speaker_plays, false, true), "a program on this PC, {mode:?}");
                }
            }
            assert!(!reads("192.168.1.50", mode, true, false, true, false), "no speaker plays, {mode:?}");
            assert!(reads("192.168.1.50", mode, true, true, true, false), "the speaker that plays or a device allowed for it, {mode:?}");
            assert_eq!(reads("192.168.1.60", mode, true, true, false, false), mode != AlwaysBlock, "another device while a speaker plays, {mode:?}");
        }
        // Settings: each sentence names a reader. What it says of the time
        // and of the choice is what the gate does for that reader.
        let said = crate::model::text::t!(crate::model::text::Lang::English, ListeningExplanation);
        let modes = [TellMe, AlwaysAllow, AlwaysBlock];
        for (who, peer, granted) in [("a device on this network", "192.168.1.60", false),
            ("devices you allow", "192.168.1.50", true), ("Programs on this PC", "127.0.0.1", false)] {
            let sentence = said.split(". ").find(|s| s.contains(who)).unwrap_or_else(|| panic!("nothing about {who}: {said}"));
            let with_no_speaker = modes.iter().all(|mode| reads(peer, *mode, true, false, granted, false));
            let whatever_is_chosen = modes.iter().all(|mode| reads(peer, *mode, true, true, granted, false));
            assert_eq!(sentence.contains("at any time"), with_no_speaker, "{sentence}");
            assert_eq!(sentence.contains("While a speaker plays") || sentence.contains("while it plays"), !with_no_speaker, "{sentence}");
            assert!(with_no_speaker || !sentence.contains("always"), "“always” of a reader who needs a speaker that plays: {sentence}");
            assert_eq!(sentence.contains("whatever you choose here"), whatever_is_chosen, "{sentence}");
        }
        // The panel, after “Always block other devices”: the sentence that
        // says who is left names every reader the gate still admits.
        let left = crate::model::text::t!(crate::model::text::Lang::English, ListeningOthersBlocked, speaker = "Kitchen");
        for (who, peer, granted) in [("this PC", "127.0.0.1", false), ("Kitchen", "192.168.1.50", true),
            ("the rooms grouped with it", "192.168.1.50", true), ("devices you allow", "192.168.1.50", true)] {
            assert!(reads(peer, AlwaysBlock, true, true, granted, false), "set-up: the gate admits {who}");
            assert!(left.contains(who), "{who} can still play the stream and isn’t named: {left}");
        }
        assert!(!reads("192.168.1.60", AlwaysBlock, true, true, false, false), "set-up: nobody else is admitted");
        let guide = include_str!("../README.md").replace("\r\n", "\n");
        let example = guide.split("\n\n").find(|p| p.contains("--no-discovery") && p.contains("/stream.raw")).expect("the example");
        assert!(example.contains("a player on this PC at any time") && example.contains("only while a\n# speaker is playing")
            && example.contains("403"), "{example}");
    }

    #[test]
    fn always_allow_needs_a_live_speaker_grant() {
        let g = gate(false, nowhere);
        assert!(!g.allows(ip("10.0.0.9")));
        let _speaker = g.grant([]);
        assert!(g.allows(ip("10.0.0.9")));
        assert!(g.snapshot().allows(ip("10.0.0.9")));
    }

    #[test]
    fn this_pc_can_always_fetch() {
        let g = gate(true, at_ten);
        assert!(g.allows(ip("127.0.0.1")));
        let _speaker = g.grant_beside("room", [], []);
        assert!(g.allows(ip("127.0.0.1")));
        assert!(g.allows(ip("::1")));
        assert!(g.allows(ip("192.168.1.10")));
        // Dual-stack sockets report v4 peers as IPv4-mapped IPv6.
        assert!(g.allows(ip("::ffff:192.168.1.10")));
        assert!(!g.allows(ip("192.168.1.99")));
    }

    #[test]
    fn this_pc_is_whatever_addresses_it_has_at_each_check() {
        static JOINED: AtomicBool = AtomicBool::new(false);
        fn after_joining(peer: IpAddr) -> bool {
            JOINED.load(Ordering::SeqCst) && peer == ip("10.0.0.5")
        }
        let streaming = Arc::new(AtomicBool::new(false));
        let g = StreamGate::new(ListeningMode::AlwaysBlock, streaming, after_joining);
        let _speaker = g.grant_beside("room", [], []);
        assert_eq!(g.check(ip("10.0.0.5")), Err(Refusal::StreamingOff));
        // The PC joins a network as 10.0.0.5 after the gate was made.
        JOINED.store(true, Ordering::SeqCst);
        assert_eq!(g.check(ip("10.0.0.5")), Ok(()));
        assert!(g.snapshot().allows(ip("::ffff:10.0.0.5")));
    }

    #[test]
    fn no_peer_counts_as_this_pc_by_an_address_no_device_has() {
        // Binding to the unspecified address always works, so a check by
        // binding says "local" for it; a peer never has it, nor a multicast one.
        fn binds_anything(_: IpAddr) -> bool {
            true
        }
        let g = StreamGate::new(ListeningMode::AlwaysAllow, Arc::new(AtomicBool::new(false)), binds_anything);
        for odd in ["0.0.0.0", "::", "224.0.0.251", "ff02::fb"] {
            assert_eq!(g.check(ip(odd)), Err(Refusal::StreamingOff), "{odd}");
            assert!(!g.snapshot().allows(ip(odd)), "{odd}");
        }
        assert_eq!(g.check(ip("192.168.1.10")), Ok(()));
    }

    #[test]
    fn grant_admits_until_dropped() {
        let g = gate(true, nowhere);
        let grant = g.grant([ip("192.168.1.50"), ip("192.168.1.51"), ip("192.168.1.50")]);
        assert_eq!(grant.ips(), &[ip("192.168.1.50"), ip("192.168.1.51")]);
        assert!(g.allows(ip("192.168.1.50")));
        assert!(g.allows(ip("::ffff:192.168.1.51")));
        assert!(!g.allows(ip("192.168.1.52")));
        drop(grant);
        assert!(!g.allows(ip("192.168.1.50")));
        assert!(!g.allows(ip("192.168.1.51")));
    }

    #[test]
    fn same_link_local_address_on_two_interfaces_is_two_devices() {
        let gate = gate(true, nowhere);
        let a: Peer = "[fe80::51%3]:4000".parse::<std::net::SocketAddr>().unwrap().into();
        let b: Peer = "fe80::51%4".parse().unwrap();
        let _g = gate.issue(Some("kitchen".into()), [], [a]);
        assert_eq!(a.to_string(), "fe80::51%3");
        assert!(gate.check_peer(a).is_ok() && gate.snapshot().allows_peer(a));
        assert!(gate.check_peer(b).is_err() && !gate.snapshot().allows_peer(b));
    }

    #[test]
    fn overlapping_grants_are_independent() {
        // The race the old single slot had: two bring-ups at once.
        let g = gate(true, nowhere);
        let a = g.grant([ip("192.168.1.50")]);
        let b = g.grant([ip("192.168.1.60"), ip("192.168.1.50")]);
        drop(a);
        // b's addresses survive a's revocation, including the shared one.
        assert!(g.allows(ip("192.168.1.60")));
        assert!(g.allows(ip("192.168.1.50")));
        drop(b);
        assert!(!g.allows(ip("192.168.1.50")));
        assert!(!g.allows(ip("192.168.1.60")));
    }

    #[test]
    fn a_device_allowed_for_a_speaker_is_admitted_exactly_while_that_speaker_is() {
        let g = gate(true, nowhere);
        let (sub, other_sub) = (ip("192.168.1.51"), ip("192.168.1.52"));
        // A device allowed earlier comes with the speaker's grant.
        let kitchen = g.grant_beside("uuid:kitchen", [ip("192.168.1.50")], [ip("::ffff:192.168.1.51")]);
        assert!(g.allows(sub) && g.snapshot().allows(sub));
        // One allowed while it plays is admitted at once, and only beside
        // that speaker's grant.
        let den = g.grant_beside("uuid:den", [ip("192.168.1.60")], []);
        g.allow_beside("uuid:kitchen", other_sub);
        assert!(g.allows(other_sub));
        drop(kitchen);
        assert!(!g.allows(sub) && !g.allows(other_sub), "gone with the speaker's session");
        assert!(!g.snapshot().allows(sub));
        g.allow_beside("uuid:kitchen", sub);
        assert!(!g.allows(sub), "no session of that speaker is live");
        // No longer allowed: refused at once; the speaker's own address
        // stays admitted.
        let kitchen = g.grant_beside("uuid:kitchen", [ip("192.168.1.50")], [sub]);
        g.stop_allowing_beside("uuid:kitchen", sub);
        g.stop_allowing_beside("uuid:kitchen", ip("192.168.1.50"));
        assert!(!g.allows(sub) && g.allows(ip("192.168.1.50")));
        assert!(g.allows(ip("192.168.1.60")));
        drop((kitchen, den));
    }

    #[test]
    fn admission_and_pruning_follow_the_same_table() {
        use ListeningMode::*;
        let at = |n| IpAddr::from([192, 168, 1, n]);
        for mode in [TellMe, AlwaysAllow, AlwaysBlock] {
            for on in [true, false] {
                let g = StreamGate::new(mode, Arc::new(AtomicBool::new(on)), at_ten);
                let mut grant = g.grant_beside("kitchen", [at(20)], [at(30)]);
                grant.include_rooms(&[at(21)]);
                g.set_blocked([at(40).into()]);
                for n in [10, 20, 21, 30, 40, 50] {
                    let expected = match n {
                        10 => Ok(Admission::Expected),
                        40 => Err(Refusal::Blocked),
                        _ if !on => Err(Refusal::StreamingOff),
                        50 if mode == AlwaysBlock => Err(Refusal::NotGranted),
                        50 if mode == TellMe => Ok(Admission::TellMe),
                        _ => Ok(Admission::Expected),
                    };
                    assert_eq!(g.admission(at(n).into()), expected, "{mode:?}, {on}, {n}");
                    assert_eq!(g.snapshot().allows(at(n)), expected.is_ok());
                }
                drop(grant);
                for n in [20, 21, 30, 40, 50] {
                    assert!(!g.allows(at(n)) && !g.snapshot().allows(at(n)));
                }
            }
        }
    }

    #[test]
    fn a_device_allowed_under_another_way_to_the_speaker_is_admitted_beside_it() {
        let g = gate(true, nowhere);
        let sub = ip("192.168.1.51");
        let _airplay = g.issue_for(Some("airplay:kitchen".into()), vec!["uuid:kitchen".into()], [ip("192.168.1.50")], [], None);
        g.allow_beside("uuid:kitchen", sub);
        assert!(g.allows(sub) && g.peer_allowed_for("uuid:kitchen", sub.into()));
        g.stop_allowing_beside("uuid:kitchen", sub);
        assert!(!g.allows(sub));
        g.allow_beside("uuid:den", sub);
        assert!(!g.allows(sub), "another speaker's device");
    }

    #[test]
    fn a_request_is_put_beside_the_speaker_whose_address_it_used() {
        let g = gate(true, nowhere);
        assert_eq!(g.offered_by(None), Offer::NoSpeaker);
        assert_eq!(g.offered_by(Some(77)), Offer::Unknown, "an address no connection gave");
        let den = g.grant_beside("uuid:den", [], []);
        let den_id = den.id();
        assert_eq!(g.offered_by(None), Offer::By("uuid:den".into(), den_id));
        drop(den);
        let kitchen = g.grant_beside("uuid:kitchen", [], []);
        // Den's address, retried after the switch to Kitchen, asked for Den.
        assert_eq!(g.offered_by(Some(den_id)), Offer::By("uuid:den".into(), den_id));
        assert_eq!(g.offered_by(Some(kitchen.id())), Offer::By("uuid:kitchen".into(), kitchen.id()));
        let _office = g.grant_beside("uuid:office", [], []);
        assert_eq!(g.offered_by(None), Offer::Unknown, "two connections and the request named neither");
    }

    #[test]
    fn snapshot_is_a_point_in_time_predicate() {
        let g = gate(true, nowhere);
        let before = g.snapshot();
        let _grant = g.grant([ip("192.168.1.50")]);
        let after = g.snapshot();
        assert!(!before.allows(ip("192.168.1.50")));
        assert!(after.allows(ip("192.168.1.50")));
        assert!(after.allows(ip("127.0.0.1")));
        assert!(!after.allows(ip("192.168.1.99")));
        assert_eq!(after.mode, ListeningMode::AlwaysBlock);
    }

    #[test]
    fn with_streaming_off_only_this_pc_may_listen_in_both_modes() {
        for privacy in [false, true] {
            let streaming = Arc::new(AtomicBool::new(false));
            let g = StreamGate::new(if privacy { ListeningMode::AlwaysBlock } else { ListeningMode::AlwaysAllow }, streaming.clone(), at_ten);
            let _grant = g.grant([ip("192.168.1.50")]);
            let snap = g.snapshot();
            assert!(!snap.streaming());
            for this_pc in ["127.0.0.1", "::1", "192.168.1.10", "::ffff:192.168.1.10"] {
                assert_eq!(g.check(ip(this_pc)), Ok(()), "{this_pc}, privacy {privacy}");
                assert!(snap.allows(ip(this_pc)), "{this_pc}, privacy {privacy}");
            }
            // Strangers, and the speaker the session was granted for.
            for other in ["192.168.1.99", "192.168.1.50", "::ffff:192.168.1.50"] {
                assert_eq!(g.check(ip(other)), Err(Refusal::StreamingOff), "{other}, privacy {privacy}");
                assert!(!snap.allows(ip(other)), "{other}, privacy {privacy}");
            }
        }
    }

    #[test]
    fn with_streaming_on_privacy_decides() {
        let off = gate(false, nowhere);
        let _speaker = off.grant([]);
        assert_eq!(off.check(ip("192.168.1.99")), Ok(()));
        let on = gate(true, nowhere);
        let _grant = on.grant([ip("192.168.1.50")]);
        assert_eq!(on.check(ip("192.168.1.50")), Ok(()));
        assert_eq!(on.check(ip("192.168.1.99")), Err(Refusal::NotGranted));
        assert!(on.snapshot().streaming());
    }

    #[test]
    fn the_gate_follows_the_apps_streaming_flag_itself() {
        // The flag the app flips, not a copy taken at construction.
        let streaming = Arc::new(AtomicBool::new(true));
        let g = StreamGate::new(ListeningMode::AlwaysAllow, streaming.clone(), nowhere);
        let _speaker = g.grant([]);
        assert!(g.allows(ip("192.168.1.99")));
        streaming.store(false, Ordering::Release);
        assert!(!g.allows(ip("192.168.1.99")));
        assert!(!g.snapshot().allows(ip("192.168.1.99")));
        streaming.store(true, Ordering::Release);
        assert!(g.allows(ip("192.168.1.99")));
    }

    #[test]
    fn refusals_are_rate_limited_per_peer() {
        let g = gate(true, nowhere);
        assert!(g.note_refusal(ip("192.168.1.99")));
        assert!(!g.note_refusal(ip("192.168.1.99")));
        assert!(!g.note_refusal(ip("::ffff:192.168.1.99")));
        assert!(g.note_refusal(ip("192.168.1.98")));
    }

    #[test]
    fn canonical_ip_folds_mapped_v6_only() {
        assert_eq!(ip("192.168.1.2"), canonical_ip(ip("::ffff:192.168.1.2")));
        assert_eq!(ip("192.168.1.2"), canonical_ip(ip("192.168.1.2")));
        assert_eq!(ip("fe80::1"), canonical_ip(ip("fe80::1")));
    }

    #[test]
    fn local_address_check_is_bind_based() {
        assert!(is_local_address(ip("127.0.0.1")));
        // TEST-NET-3 is never assigned to a real interface.
        assert!(!is_local_address(ip("203.0.113.7")));
    }
}
