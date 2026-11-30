//! What a session learns about its speaker's clock from what the speaker
//! does by itself. Nothing is sent to provoke it, and nothing here says
//! that a speaker plays: a speaker can keep perfect time with this PC and
//! make no sound, and resend requests come from silent sessions too, so
//! neither counts. Whether a speaker plays is only ever what a person says
//! (`airplay::record::Heard`).
//!
//! An AirPlay speaker times its audio by a clock it shares with the
//! sender. Three things can be seen of that:
//!
//! - it follows this PC's clock: over PTP it sends Delay_Req, the request a
//!   PTP follower makes of its grandmaster; over NTP it keeps asking this PC
//!   for the time. A good sign, not proof;
//! - over PTP it keeps a clock of its own: it announces itself as
//!   grandmaster and sends no Delay_Req. On a session that times its audio
//!   on this PC's clock, that is what a session that plays nothing looks
//!   like on HomePods that keep their own clock (reported by several
//!   senders): this way of sending failed, so a caller can choose another.
//!   On the general AirPlay 2 path to a receiver other than a HomePod, once
//!   this PC has the speaker's clock and times the audio on it, it is the
//!   arrangement working as meant. A HomePod isn't known to play on its own
//!   clock followed that way, so there it is a failed way of sending too
//!   ([`FOLLOWED_HOMEPOD_CLOCK_COMES_UP`]);
//! - neither.
//!
//! The buffered stream's outcome is its anchor, not the clock: it comes up
//! with an accepted anchor and fails when the speaker refuses every one.
//!
//! [`EvidenceProbe`] is what the rest of the app keeps of a session to read
//! this, while the session runs and after it has ended.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::airplay::ap2_ptp::{ClockMode, ClockStatus, PtpTimeline};
use crate::airplay::record::AirPlayWay;

/// How long a speaker that announces a PTP clock of its own has, from when
/// its stream SETUP completes on the HomePod profile, to send a Delay_Req before the
/// session counts it as keeping its own clock. A PTP follower sends one
/// within its first exchange with a grandmaster; 5 s is how long the sender
/// with the reports behind this waits before it stops leading such a
/// HomePod. Longer: a speaker that keeps its own clock is reported later;
/// shorter: a slow follower is more likely to be reported as keeping its
/// own clock first (it is reported as following once its Delay_Req comes).
pub const KEEPS_OWN_CLOCK_AFTER: Duration = Duration::from_secs(5);

/// How many NTP timing requests show that a speaker keeps time with this
/// PC. One can be a probe sent while SETUP is in flight; a speaker that
/// follows this PC's clock goes on asking. Raising it reports following
/// later; 1 reports it at the first request.
pub const NTP_REQUESTS_FOR_FOLLOWING: u32 = 2;

/// Whether a HomePod that keeps its own clock counts as the general AirPlay
/// 2 realtime path coming up once this PC has that clock (the session's
/// syncs then name it), as it does for other receivers. This app plays
/// HomePods on this PC's clock; following a HomePod's own clock is not
/// known to make one play, and a HomePod that keeps its own clock is what
/// silent sessions look like. So it stays a failed way of sending there, as
/// on the HomePod profile, and a general-path session can't clear what the
/// profile noted by locking onto the HomePod's clock. Going back (true): a
/// HomePod whose clock this PC has counts as the way coming up on the
/// general path.
pub const FOLLOWED_HOMEPOD_CLOCK_COMES_UP: bool = false;

/// What a session has seen of its speaker's clock (see the module notes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockContact {
    /// Nothing either way, yet.
    Neither,
    /// The speaker follows this PC's clock: a PTP Delay_Req came from it
    /// (from every member of a stereo pair), or over NTP it asked this PC
    /// for the time at least [`NTP_REQUESTS_FOR_FOLLOWING`] times.
    FollowsThisPcsClock,
    /// Over PTP the speaker (a member of a stereo pair, for a pair)
    /// announced a clock other than this PC's and sent no Delay_Req within
    /// [`KEEPS_OWN_CLOCK_AFTER`]. `followed`: the session times its audio
    /// on the speaker's clock, which this PC has, and that is a way of
    /// sending known to work for this speaker; otherwise the session times
    /// it on this PC's clock, which the speaker doesn't follow, or on a
    /// HomePod's own (see [`FOLLOWED_HOMEPOD_CLOCK_COMES_UP`]), and this way
    /// of sending failed.
    KeepsItsOwnClock { followed: bool },
}

/// Why a session couldn't use the buffered stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferedRefusal {
    /// The speaker answered the buffered stream's SETUP with a refusal (a
    /// status other than 200); the session runs the realtime stream
    /// instead. No answer, or a 200 this app can't read, isn't one.
    Setup,
    /// The speaker took the SETUP and refused every anchor
    /// (SETRATEANCHORTIME) for as long as the session tried, while its
    /// clock and this PC's reached each other; the session ended. Anchors
    /// that failed because of this PC (its PTP ports, a firewall), or that
    /// went unanswered, aren't this.
    Anchor,
}

/// What a session shows of its way of sending, at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionEvidence {
    /// The way of sending the session uses.
    pub way: AirPlayWay,
    pub clock: ClockContact,
    /// The buffered stream was tried in this session and couldn't be used.
    pub buffered_refused: Option<BufferedRefusal>,
    /// On the buffered stream: the speaker accepted an anchor, so the
    /// stream is set up.
    pub anchored: bool,
}

impl SessionEvidence {
    /// This realtime way of sending failed: the speaker keeps its own clock
    /// while the session times its audio on a clock that doesn't work for
    /// it. Never for the buffered stream, whose outcome is its anchor
    /// (`buffered_refused`, `anchored`): before this PC has the speaker's
    /// clock, its anchors are still being tried.
    pub fn way_failed(&self) -> bool {
        match self.way.stream {
            crate::airplay::record::Stream::Realtime => {
                matches!(self.clock, ClockContact::KeepsItsOwnClock { followed: false })
            }
            crate::airplay::record::Stream::Buffered => false,
        }
    }

    /// The way's clock arrangement came up: the speaker follows this PC's
    /// clock, or the session follows the speaker's.
    pub fn clock_came_up(&self) -> bool {
        matches!(self.clock, ClockContact::FollowsThisPcsClock | ClockContact::KeepsItsOwnClock { followed: true })
    }

    /// The session's way of sending came up: on a realtime stream its
    /// clock arrangement ([`Self::clock_came_up`]); on the buffered stream
    /// an accepted anchor.
    pub fn came_up(&self) -> bool {
        match self.way.stream {
            crate::airplay::record::Stream::Realtime => self.clock_came_up(),
            crate::airplay::record::Stream::Buffered => self.anchored,
        }
    }
}

/// First-time policy. Follow uses the receiver's grandmaster from the outset.
pub const FIRST_HOMEPOD_CLOCK: ClockMode = ClockMode::Serve;
/// Forget a previously learned follower after consecutive readiness timeouts.
const FORGET_FOLLOW_AFTER: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockEvent { Learned(ClockMode), FollowTimeout }

pub type ClockObserver = Arc<dyn Fn(ClockEvent) + Send + Sync>;

impl ClockEvent {
    pub(crate) fn record(self, settings: &mut crate::user_config::SpeakerSettings) -> bool {
        let before = (settings.airplay_clock_mode, settings.airplay_follow_timeouts);
        match self {
            Self::Learned(mode) => {
                settings.airplay_clock_mode = Some(mode);
                settings.airplay_follow_timeouts = 0;
            }
            Self::FollowTimeout if settings.airplay_clock_mode == Some(ClockMode::Follow) => {
                settings.airplay_follow_timeouts = settings.airplay_follow_timeouts.saturating_add(1);
                if settings.airplay_follow_timeouts >= FORGET_FOLLOW_AFTER {
                    settings.airplay_clock_mode = None;
                    settings.airplay_follow_timeouts = 0;
                }
            }
            Self::FollowTimeout => {}
        }
        before != (settings.airplay_clock_mode, settings.airplay_follow_timeouts)
    }
}

/// A live or just-ended serving attempt can get its first Announce after
/// stream SETUP. Its reconnect uses that evidence immediately, also for
/// a newcomer whose identity cannot have a persistent record.
pub fn next_homepod_clock(previous: Option<SessionEvidence>, saved: Option<ClockMode>) -> Option<ClockMode> {
    if previous.is_some_and(|e| e.way == AirPlayWay::AIRPLAY2_REALTIME && e.way_failed()) {
        Some(ClockMode::Follow)
    } else {
        saved.filter(|_| crate::airplay::ap2_ptp::REMEMBER_HOMEPOD_CLOCK_MODE)
    }
}

/// What became of the buffered stream's anchor (SETRATEANCHORTIME): set by
/// the buffered sender, read through the session's evidence.
#[derive(Clone, Debug, Default)]
pub struct AnchorWatch(Arc<AtomicU8>);

const ANCHOR_ACCEPTED: u8 = 1;
const ANCHOR_REFUSED: u8 = 2;

impl AnchorWatch {
    /// The speaker accepted an anchor.
    pub fn accepted(&self) {
        self.0.store(ANCHOR_ACCEPTED, Ordering::Release);
    }

    /// The speaker refused every anchor for as long as the sender tried,
    /// while its clock and this PC's reached each other (see
    /// [`BufferedRefusal::Anchor`]).
    pub fn refused(&self) {
        self.0.store(ANCHOR_REFUSED, Ordering::Release);
    }

    pub fn is_accepted(&self) -> bool {
        self.0.load(Ordering::Acquire) == ANCHOR_ACCEPTED
    }

    pub fn is_refused(&self) -> bool {
        self.0.load(Ordering::Acquire) == ANCHOR_REFUSED
    }
}

/// What one receiver of a PTP session did about the clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerClock {
    /// It sent a Delay_Req.
    pub delay_req: bool,
    /// It announced a grandmaster other than this PC's clock.
    pub own_clock: bool,
}

/// What the receivers of a PTP session did about the clock, judged
/// `served_for` after this PC began serving its clock to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtpContact {
    Neither,
    /// Every receiver sent a Delay_Req.
    Follows,
    /// A receiver announced its own clock and sent no Delay_Req within
    /// [`KEEPS_OWN_CLOCK_AFTER`].
    KeepsOwn,
}

pub fn ptp_contact(peers: &[PeerClock], served_for: Duration) -> PtpContact {
    if served_for >= KEEPS_OWN_CLOCK_AFTER && peers.iter().any(|p| p.own_clock && !p.delay_req) {
        PtpContact::KeepsOwn
    } else if !peers.is_empty() && peers.iter().all(|p| p.delay_req) {
        PtpContact::Follows
    } else {
        PtpContact::Neither
    }
}

/// The receivers of one PTP session, and what each did about the clock;
/// shared by the PTP service, which notes what arrives, and whoever reads
/// the session's evidence.
#[derive(Clone, Debug)]
pub struct PeerClocks {
    /// Start of the observation window, reset when the HomePod stream is set up.
    since: Instant,
    peers: Vec<(IpAddr, PeerClock)>,
}

impl PeerClocks {
    pub fn new(members: &[IpAddr], since: Instant) -> Self {
        Self { since, peers: members.iter().map(|ip| (*ip, PeerClock::default())).collect() }
    }

    /// A Delay_Req came from `ip`; hosts that aren't receivers of the
    /// session don't count.
    pub fn note_delay_req(&mut self, ip: IpAddr) {
        for (_, p) in self.peers.iter_mut().filter(|(m, _)| *m == ip) {
            p.delay_req = true;
        }
    }

    /// An Announce from `ip` names `grandmaster`, which is not `ours`.
    pub fn note_announce(&mut self, ip: IpAddr, grandmaster: u64, ours: u64) {
        if grandmaster == 0 || grandmaster == ours {
            return;
        }
        for (_, p) in self.peers.iter_mut().filter(|(m, _)| *m == ip) {
            p.own_clock = true;
        }
    }

    pub(crate) fn stream_setup(&mut self, at: Instant) {
        self.since = at;
        // A mini can announce itself and ignore our clock until a stream exists.
        for (_, peer) in &mut self.peers {
            *peer = PeerClock::default();
        }
    }

    pub fn contact(&self, now: Instant) -> PtpContact {
        let peers: Vec<PeerClock> = self.peers.iter().map(|(_, p)| *p).collect();
        ptp_contact(&peers, now.saturating_duration_since(self.since))
    }
}

/// Where a session's clock evidence comes from.
#[derive(Clone)]
enum ClockSource {
    /// The count of NTP timing requests the session answered.
    Ntp(Arc<AtomicU32>),
    HomePod(PtpTimeline),
    /// The session's PTP timeline. `follows_receiver`: the session times
    /// its audio on the receiver's clock once it has it (the general path's
    /// sync packets, the buffered stream's anchor), and that counts as the
    /// way working for this receiver; otherwise the way works only on this
    /// PC's clock (the HomePod profile, a HomePod on the general path).
    Ptp { timeline: PtpTimeline, follows_receiver: bool },
}

/// What the app keeps of a session to read its evidence: the counters the
/// session's threads update, so it stays readable once the session has
/// ended (reading then gives the evidence as it stood at the end).
#[derive(Clone)]
pub struct EvidenceProbe {
    way: AirPlayWay,
    clock: ClockSource,
    setup_refused: bool,
    /// What became of the buffered stream's anchor.
    anchor: Option<AnchorWatch>,
    ended: Arc<Mutex<Option<Instant>>>,
}

impl EvidenceProbe {
    /// A session timed over NTP; `requests` counts the timing requests it
    /// answered.
    pub fn ntp(way: AirPlayWay, requests: Arc<AtomicU32>) -> Self {
        Self::with_clock(way, ClockSource::Ntp(requests))
    }

    /// A session timed over PTP on `timeline` (see [`ClockSource::Ptp`]).
    pub fn ptp(way: AirPlayWay, timeline: PtpTimeline, follows_receiver: bool) -> Self {
        Self::with_clock(way, ClockSource::Ptp { timeline, follows_receiver })
    }

    pub fn homepod(timeline: PtpTimeline) -> Self {
        Self::with_clock(AirPlayWay::AIRPLAY2_REALTIME, ClockSource::HomePod(timeline))
    }

    pub fn homepod_clock_status(&self) -> Option<ClockStatus> {
        let ClockSource::HomePod(timeline) = &self.clock else { return None };
        let at = self.ended.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_else(Instant::now);
        Some(timeline.clock_status(at))
    }

    /// A general-path session timed over PTP on `timeline`: its syncs and
    /// its anchor name the receiver's clock once this PC has it, which
    /// counts as the way working except for a HomePod
    /// ([`FOLLOWED_HOMEPOD_CLOCK_COMES_UP`]).
    pub fn general_path(way: AirPlayWay, timeline: PtpTimeline, homepod: bool) -> Self {
        Self::ptp(way, timeline, FOLLOWED_HOMEPOD_CLOCK_COMES_UP || !homepod)
    }

    fn with_clock(way: AirPlayWay, clock: ClockSource) -> Self {
        Self { way, clock, setup_refused: false, anchor: None, ended: Arc::new(Mutex::new(None)) }
    }

    /// The speaker refused the buffered stream's SETUP and the session runs
    /// the realtime one instead.
    pub fn buffered_setup_refused(mut self) -> Self {
        self.setup_refused = true;
        self
    }

    /// The buffered stream's sender tells `anchor` what became of it.
    pub fn watching_anchor(mut self, anchor: AnchorWatch) -> Self {
        self.anchor = Some(anchor);
        self
    }

    /// The session ended: from now on the evidence reads as it stood then.
    pub fn end(&self) {
        self.ended.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Instant::now);
    }

    pub fn read(&self) -> SessionEvidence {
        self.read_at(Instant::now())
    }

    /// The evidence as it stands at `now` (or at the session's end, if it
    /// ended before).
    pub fn read_at(&self, now: Instant) -> SessionEvidence {
        let now = self.ended.lock().unwrap_or_else(|e| e.into_inner()).map_or(now, |end| end.min(now));
        let clock = match &self.clock {
            ClockSource::Ntp(requests) if requests.load(Ordering::Acquire) >= NTP_REQUESTS_FOR_FOLLOWING => {
                ClockContact::FollowsThisPcsClock
            }
            ClockSource::Ntp(_) => ClockContact::Neither,
            ClockSource::HomePod(timeline) => {
                let status = timeline.clock_status(now);
                match (status.mode, status.ready, timeline.peer_contact(now)) {
                    (ClockMode::Follow, true, _) => ClockContact::KeepsItsOwnClock { followed: true },
                    (ClockMode::Serve, _, PtpContact::Follows) => ClockContact::FollowsThisPcsClock,
                    (ClockMode::Serve, _, PtpContact::KeepsOwn) => ClockContact::KeepsItsOwnClock { followed: false },
                    _ => ClockContact::Neither,
                }
            }
            ClockSource::Ptp { timeline, follows_receiver } => match timeline.peer_contact(now) {
                PtpContact::Neither => ClockContact::Neither,
                PtpContact::Follows => ClockContact::FollowsThisPcsClock,
                PtpContact::KeepsOwn => ClockContact::KeepsItsOwnClock {
                    followed: *follows_receiver && timeline.receiver_now_ns().is_some(),
                },
            },
        };
        let refused = self.anchor.as_ref().is_some_and(AnchorWatch::is_refused);
        let buffered_refused = if self.setup_refused {
            Some(BufferedRefusal::Setup)
        } else if refused {
            Some(BufferedRefusal::Anchor)
        } else {
            None
        };
        let anchored = self.anchor.as_ref().is_some_and(AnchorWatch::is_accepted);
        SessionEvidence { way: self.way, clock, buffered_refused, anchored }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(delay_req: bool, own_clock: bool) -> PeerClock {
        PeerClock { delay_req, own_clock }
    }

    /// The three readings, for one receiver and for a stereo pair: a
    /// Delay_Req makes a follower whenever it comes; a clock of its own
    /// counts only once the receiver has had its time to ask.
    #[test]
    fn what_the_receivers_did_reads_as_one_of_three() {
        let before = KEEPS_OWN_CLOCK_AFTER - Duration::from_millis(1);
        let after = KEEPS_OWN_CLOCK_AFTER;
        use PtpContact::*;
        for (peers, served_for, want) in [
            (vec![], after, Neither),
            (vec![peer(false, false)], after, Neither),
            (vec![peer(true, false)], Duration::ZERO, Follows),
            (vec![peer(true, true)], after, Follows),
            (vec![peer(false, true)], before, Neither),
            (vec![peer(false, true)], after, KeepsOwn),
            (vec![peer(true, false), peer(true, false)], after, Follows),
            (vec![peer(true, false), peer(false, false)], after, Neither),
            (vec![peer(true, false), peer(false, true)], after, KeepsOwn),
        ] {
            assert_eq!(ptp_contact(&peers, served_for), want, "{peers:?} after {served_for:?}");
        }
    }

    /// Only the session's receivers count, and only a grandmaster that
    /// isn't this PC's clock is one of their own.
    #[test]
    fn peer_clocks_count_only_the_receivers_and_their_own_clocks() {
        let (a, b, stranger): (IpAddr, IpAddr, IpAddr) =
            ("10.0.0.2".parse().unwrap(), "10.0.0.3".parse().unwrap(), "10.0.0.9".parse().unwrap());
        let start = Instant::now();
        let later = start + KEEPS_OWN_CLOCK_AFTER;
        let mut pair = PeerClocks::new(&[a, b], start);
        pair.note_announce(a, 0x42, 0x42);
        pair.note_announce(a, 0, 0x42);
        assert_eq!(pair.contact(later), PtpContact::Neither, "this PC's own clock re-announced is not the receiver's");
        pair.note_delay_req(stranger);
        pair.note_delay_req(a);
        assert_eq!(pair.contact(later), PtpContact::Neither, "one member follows, the other said nothing");
        pair.note_delay_req(b);
        assert_eq!(pair.contact(later), PtpContact::Follows);
        let mut solo = PeerClocks::new(&[a], start);
        solo.note_announce(stranger, 0x99, 0x42);
        assert_eq!(solo.contact(later), PtpContact::Neither);
        solo.note_announce(a, 0x99, 0x42);
        assert_eq!(solo.contact(later), PtpContact::KeepsOwn);
        solo.stream_setup(later);
        assert_eq!(solo.contact(later + KEEPS_OWN_CLOCK_AFTER), PtpContact::Neither);
        solo.note_announce(a, 0x99, 0x42);
        assert_eq!(solo.contact(later), PtpContact::Neither);
        assert_eq!(solo.contact(later + KEEPS_OWN_CLOCK_AFTER), PtpContact::KeepsOwn);
    }

    /// Over NTP a receiver follows once it has asked for the time often
    /// enough; it never counts as keeping its own clock. What a session
    /// showed stays readable, as it stood at its end.
    #[test]
    fn ntp_requests_make_a_follower_and_the_evidence_outlives_the_session() {
        let requests = Arc::new(AtomicU32::new(0));
        let probe = EvidenceProbe::ntp(AirPlayWay::AIRPLAY1, requests.clone());
        assert_eq!(probe.read().clock, ClockContact::Neither);
        requests.store(NTP_REQUESTS_FOR_FOLLOWING - 1, Ordering::Release);
        assert_eq!(probe.read().clock, ClockContact::Neither);
        requests.store(NTP_REQUESTS_FOR_FOLLOWING, Ordering::Release);
        let ev = probe.read();
        assert_eq!((ev.way, ev.clock, ev.buffered_refused), (AirPlayWay::AIRPLAY1, ClockContact::FollowsThisPcsClock, None));
        assert!(ev.clock_came_up() && !ev.way_failed());
    }

    /// A PTP receiver that keeps its own clock: the way failed where the
    /// session times its audio on this PC's clock, and is followed where it
    /// times it on the receiver's, which it has. A session that ended
    /// before the receiver's time to ask was up reads as it stood.
    #[test]
    fn a_receiver_keeping_its_own_clock_fails_only_a_session_on_this_pcs_clock() {
        use crate::airplay::ap2_ptp::{PtpMasterClock, PtpTimeline};
        let receiver: IpAddr = "10.0.0.2".parse().unwrap();
        let timeline = PtpTimeline::new(PtpMasterClock::new(), 0x42).serving(&[receiver]);
        timeline.note_receiver_announce(receiver, 0x77);
        let profile = EvidenceProbe::ptp(AirPlayWay::AIRPLAY2_REALTIME, timeline.clone(), false);
        let general = EvidenceProbe::general_path(AirPlayWay::AIRPLAY2_REALTIME, timeline.clone(), false);
        let homepod_general = EvidenceProbe::general_path(AirPlayWay::AIRPLAY2_REALTIME, timeline.clone(), true);
        let later = Instant::now() + KEEPS_OWN_CLOCK_AFTER;
        assert_eq!(profile.read().clock, ClockContact::Neither, "the receiver still has time to ask");
        assert_eq!(profile.read_at(later).clock, ClockContact::KeepsItsOwnClock { followed: false });
        assert!(profile.read_at(later).way_failed());
        // Without the receiver's clock, the general path's syncs name this
        // PC's: the same failure.
        assert_eq!(general.read_at(later).clock, ClockContact::KeepsItsOwnClock { followed: false });
        timeline.note_receiver_clock_for_tests(0x77);
        let followed = general.read_at(later);
        assert_eq!(followed.clock, ClockContact::KeepsItsOwnClock { followed: true });
        assert!(followed.clock_came_up() && !followed.way_failed());
        assert!(profile.read_at(later).way_failed(), "the profile's syncs name this PC's clock whatever it knows");
        // A HomePod on the general path isn't known to play on its own
        // clock followed: still a failed way of sending.
        let homepod = homepod_general.read_at(later);
        assert_eq!(homepod.clock, ClockContact::KeepsItsOwnClock { followed: false });
        assert!(homepod.way_failed() && !homepod.came_up());

        let ended = EvidenceProbe::ptp(AirPlayWay::AIRPLAY2_REALTIME, timeline, false);
        ended.end();
        assert_eq!(ended.read_at(later).clock, ClockContact::Neither, "it ended before the receiver's time was up");
    }

    /// What became of the buffered stream is part of the evidence; the
    /// buffered stream comes up with an accepted anchor, whatever the
    /// clock shows, a realtime one with its clock arrangement.
    #[test]
    fn the_buffered_stream_is_part_of_the_evidence() {
        let requests = Arc::new(AtomicU32::new(0));
        let refused = EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_REALTIME, requests.clone()).buffered_setup_refused();
        assert_eq!(refused.read().buffered_refused, Some(BufferedRefusal::Setup));
        let watch = AnchorWatch::default();
        let buffered = EvidenceProbe::ntp(AirPlayWay::AIRPLAY2_BUFFERED, requests.clone()).watching_anchor(watch.clone());
        requests.store(NTP_REQUESTS_FOR_FOLLOWING, Ordering::Release);
        let waiting = buffered.read();
        assert_eq!((waiting.buffered_refused, waiting.anchored), (None, false));
        assert!(waiting.clock_came_up() && !waiting.came_up(), "the clock came up, the stream not yet");
        watch.accepted();
        assert!(buffered.read().came_up());
        watch.refused();
        let ev = buffered.read();
        assert_eq!((ev.buffered_refused, ev.anchored), (Some(BufferedRefusal::Anchor), false));
        assert!(!ev.came_up());
        assert!(refused.read().came_up(), "the realtime stream it went on with came up with its clock");
    }

    /// A buffered session whose speaker keeps its own clock, before this PC
    /// has that clock, is still trying its anchors: the clock reading is no
    /// failure of the buffered stream.
    #[test]
    fn a_speaker_keeping_its_own_clock_is_no_failure_of_the_buffered_stream() {
        use crate::airplay::ap2_ptp::{PtpMasterClock, PtpTimeline};
        let receiver: IpAddr = "10.0.0.2".parse().unwrap();
        let since = Instant::now().checked_sub(KEEPS_OWN_CLOCK_AFTER).unwrap();
        let timeline = PtpTimeline::new(PtpMasterClock::new(), 0x42).served_since(&[receiver], since);
        timeline.note_receiver_announce(receiver, 0x77);
        let buffered = EvidenceProbe::general_path(AirPlayWay::AIRPLAY2_BUFFERED, timeline.clone(), false)
            .watching_anchor(AnchorWatch::default())
            .read();
        assert_eq!(buffered.clock, ClockContact::KeepsItsOwnClock { followed: false });
        assert!(!buffered.way_failed() && !buffered.came_up() && buffered.buffered_refused.is_none());
        let realtime = EvidenceProbe::general_path(AirPlayWay::AIRPLAY2_REALTIME, timeline, false).read();
        assert!(realtime.way_failed(), "the realtime stream's syncs name this PC's clock until it has the speaker's");
    }
}
