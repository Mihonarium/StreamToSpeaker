//! Announce identifies the clock domain. Sync and Follow_Up identify
//! the transmitting clock, which can be a boundary clock in a pair.
use super::*;
use std::collections::VecDeque;

/// saundo's unicast lease, retry cadence and renewal margin. Shortening
/// the lease or delaying renewal can interrupt the receiver's Sync stream.
const LEASE_SECONDS: u32 = 30;
const RETRY_NS: u64 = 500_000_000;
const RENEW_NS: u64 = 5_000_000_000;
/// saundo's keepalive. macOS asks for delay eight times more frequently.
const DELAY_INTERVAL_NS: u64 = 1_000_000_000;
/// Requested log2 periods. Announce and Delay_Resp use the master Announce
/// cadence and the cadence of our own delay requests respectively.
const SUBSCRIPTIONS: [(u8, i8); 3] = [(MSG_SYNC, -3), (MSG_ANNOUNCE, 0), (MSG_DELAY_RESP, 0)];
/// saundo starts by subscribing. Some((250,248)) sends a single weak
/// Announce (priority1, class), as in the macOS capture.
const FOLLOWER_ADVERTISEMENT: Option<(u8, u8)> = None;
/// homepod-mini-linux's minimum path-delay filter. One disables it.
const FILTER_SAMPLES: usize = 16;
/// saundo's one-eighth contribution of a new one-way offset.
const SMOOTHING: i128 = 8;
/// saundo's bounds for two-way measurements and clock discontinuities.
/// Prefer the least queued of the last five two-way exchanges. One trusts every exchange.
const TWO_WAY_WINDOW: usize = 5;
const MAX_ROUND_TRIP_NS: i128 = 250_000_000;
const TWO_WAY_FRESH_NS: u64 = 2_000_000_000;
const OFFSET_STEP_NS: u64 = 5_000_000;
/// saundo's lock qualification. Relaxing these admits short or stale locks.
const READY_EXCHANGES: u32 = 3;
const READY_SPAN_NS: u64 = 250_000_000;
const STALE_NS: u64 = 3_000_000_000;
/// Measure rate over several seconds to avoid amplifying LAN jitter.
const RATE_BASELINE_NS: u64 = 4_000_000_000;
/// Fraction of a new slope estimate admitted. One follows each measurement.
const RATE_SMOOTHING: f64 = 4.0;
/// tuxplay's rate limit. Zero assumes the receiver runs at host rate.
const MAX_DRIFT_PPM: f64 = 500.0;
/// Follow the common GM, even on the non-leader. False retains saundo's
/// native-pair sender-master policy.
pub(crate) const FOLLOW_SHARED_PAIR_CLOCK: bool = true;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockMode {
    Serve,
    Follow,
}

/// None uses the evidence and remembered order. Some(Serve) keeps the PC
/// as master. Some(Follow) starts and stays on the receiver's clock.
pub const FORCE_HOMEPOD_CLOCK_MODE: Option<ClockMode> = None;
/// Start the next session with the last qualified role for this speaker.
/// False restores a serve-first probe on every automatic session.
pub const REMEMBER_HOMEPOD_CLOCK_MODE: bool = true;
/// saundo allows a HomePod up to 30 seconds to regain lock during SETUP.
pub const FOLLOW_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct ClockStatus {
    pub mode: ClockMode,
    pub ready: bool,
    pub grandmaster: Option<u64>,
    /// Receiver minus session monotonic time, absent until measured.
    pub offset_ns: Option<i64>,
    pub drift_ppm: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ClockMap {
    pub gm: u64,
    pub local: u64,
    /// Origin of the selected measurement, unchanged while extrapolating it.
    pub measured_at: u64,
    pub offset: i64,
    pub ppm: f64,
    pub rate_measured: bool,
}
impl ClockMap {
    pub(crate) fn peer_at(self, local: u64) -> u64 {
        let delta = local as i128 - self.local as i128;
        (local as i128 + self.offset as i128 + (delta as f64 * self.ppm / 1e6).round() as i128)
            .clamp(0, u64::MAX as i128) as u64
    }
    pub(crate) fn local_at(self, peer: u64) -> u64 {
        let delta = peer as i128 - self.peer_at(self.local) as i128;
        (self.local as i128 + (delta as f64 / (1.0 + self.ppm / 1e6)).round() as i128).clamp(0, u64::MAX as i128) as u64
    }
}

#[derive(Default)]
pub(super) struct Estimate {
    pub map: Option<ClockMap>,
    first: u64,
    last: u64,
    count: u32,
    samples: VecDeque<(u64, i64)>,
    rate_base: Option<(u64, i64)>,
    two_way: Option<(u64, i64, u64)>,
    round_trips: VecDeque<(u64, i128, i64)>,
    forward: Option<(u64, i64)>,
}
impl Estimate {
    pub fn ready(&self, now: u64) -> bool {
        self.count >= READY_EXCHANGES
            && self.last.saturating_sub(self.first) >= READY_SPAN_NS
            && now.saturating_sub(self.last) <= STALE_NS
    }
    fn sync(&mut self, gm: u64, at: u64, forward: i64) {
        if self.forward.is_some_and(|(last, _)| at <= last) {
            return;
        }
        if at.saturating_sub(self.last) > STALE_NS {
            *self = Self::default();
        }
        self.forward = Some((at, forward));
        if self.samples.len() == FILTER_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((at, forward));
        let &(best_at, best) = self.samples.iter().max_by_key(|(_, offset)| offset).unwrap();
        let mut ppm = self.map.map_or(0.0, |m| m.ppm);
        let mut rate_measured = self.map.is_some_and(|m| m.rate_measured);
        let (base_at, base) = *self.rate_base.get_or_insert((best_at, best));
        if best_at.saturating_sub(base_at) >= RATE_BASELINE_NS {
            let measured = (best as i128 - base as i128) as f64 * 1e6 / (best_at - base_at) as f64;
            ppm += (measured.clamp(-MAX_DRIFT_PPM, MAX_DRIFT_PPM) - ppm) / RATE_SMOOTHING;
            self.rate_base = Some((best_at, best));
            rate_measured = true;
        }
        let (t, off, measured_at) = self
            .two_way
            .filter(|(t, _, _)| at.saturating_sub(*t) < TWO_WAY_FRESH_NS)
            .unwrap_or((best_at, best, best_at));
        let sample = off.saturating_add(((at as i128 - t as i128) as f64 * ppm / 1e6) as i64);
        let offset = self.map.map_or(sample, |m| {
            let predicted = m.peer_at(at) as i128 - at as i128;
            (predicted + (sample as i128 - predicted) / SMOOTHING) as i64
        });
        self.map = Some(ClockMap {
            gm,
            local: at,
            measured_at,
            offset,
            ppm,
            rate_measured,
        });
        if self.count == 0 {
            self.first = at;
        }
        self.last = at;
        self.count = self.count.saturating_add(1);
    }
    fn delay(&mut self, at: u64, reverse: i64) {
        let Some((t, forward)) = self.forward else { return };
        if at.saturating_sub(t) > TWO_WAY_FRESH_NS {
            return;
        }
        // forward = t1 - t2, reverse = t4 - t3.
        let rtt = reverse as i128 - forward as i128;
        if !(0..=MAX_ROUND_TRIP_NS).contains(&rtt) {
            return;
        }
        let offset = ((forward as i128 + reverse as i128) / 2) as i64;
        if self.round_trips.len() == TWO_WAY_WINDOW { self.round_trips.pop_front(); }
        self.round_trips.push_back((at, rtt, offset));
        let &(best_at, _, best_offset) = self.round_trips.iter().rev().min_by_key(|(_, rtt, _)| rtt).unwrap();
        let ppm = self.map.map_or(0.0, |map| map.ppm);
        let offset = best_offset.saturating_add(((at - best_at) as f64 * ppm / 1e6).round() as i64);
        if self
            .two_way
            .is_some_and(|(_, prev, _)| prev.abs_diff(offset) > OFFSET_STEP_NS)
        {
            self.count = 0;
        }
        if let Some(m) = self.map.as_mut() {
            m.local = at;
            m.measured_at = best_at;
            m.offset = offset;
        }
        self.two_way = Some((at, offset, best_at));
    }
}

#[derive(Default)]
struct Lease {
    retry: u64,
    expires: u64,
    requested: bool,
}

/// Bounded matching window for the event and general sockets. Reducing it
/// to one loses pairs when the next Sync overtakes the preceding Follow_Up.
const PENDING_EXCHANGES: usize = 8;
struct Exchange {
    created: u64,
    seq: u16,
    arrival: Option<(u64, i64)>,
    origin: Option<(u64, i64)>,
}

struct Peer {
    ip: IpAddr,
    gm: u64,
    port: [u8; 10],
    leases: [Lease; 3],
    advertised: bool,
    next_delay: u64,
    delay: Option<(u16, u64)>,
    pending: VecDeque<Exchange>,
    last_sync: Option<(u16, u64)>,
}

impl Peer {
    fn new(ip: IpAddr) -> Self {
        Self {
            ip,
            gm: 0,
            port: [0xff; 10],
            leases: Default::default(),
            advertised: false,
            next_delay: 0,
            delay: None,
            pending: VecDeque::new(),
            last_sync: None,
        }
    }

    /// Event arrival and precise origin can arrive in either order and on
    /// different ports. Sequence numbers are scoped to this source clock.
    fn sync_pair(&mut self, h: &PtpHeader, pkt: &[u8], now: u64, corr: i64) -> Option<(u64, i64)> {
        let timestamp = read_timestamp(pkt, HEADER_LEN)?;
        if self.last_sync.is_some_and(|(seq, at)| {
            now.saturating_sub(at) <= STALE_NS && (h.sequence_id.wrapping_sub(seq) as i16) <= 0
        }) {
            return None;
        }
        self.pending.retain(|ex| now.saturating_sub(ex.created) <= STALE_NS);
        let index = match self.pending.iter().position(|ex| ex.seq == h.sequence_id) {
            Some(i) => i,
            None => {
                if self.pending.len() == PENDING_EXCHANGES {
                    self.pending.pop_front();
                }
                self.pending.push_back(Exchange {
                    created: now,
                    seq: h.sequence_id,
                    arrival: None,
                    origin: None,
                });
                self.pending.len() - 1
            }
        };
        let ex = &mut self.pending[index];
        if h.msg_type == MSG_SYNC {
            ex.arrival.get_or_insert((now, corr));
        } else {
            ex.origin.get_or_insert((timestamp, corr));
        }
        let (Some((at, sc)), Some((origin, fc))) = (ex.arrival, ex.origin) else {
            return None;
        };
        self.pending.remove(index);
        self.last_sync = Some((h.sequence_id, at));
        let forward = i64::try_from(origin as i128 + fc as i128 + sc as i128 - at as i128).ok()?;
        Some((at, forward))
    }

    fn delay_response(&mut self, seq: u16, ours: u64, pkt: &[u8], corr: i64) -> Option<i64> {
        if pkt.get(44..54)? != port_identity(ours) {
            return None;
        }
        let (_, t3) = self.delay.filter(|(sent, _)| *sent == seq)?;
        let t4 = read_timestamp(pkt, HEADER_LEN)?;
        self.delay = None;
        i64::try_from(t4 as i128 - t3 as i128 - corr as i128).ok()
    }
}

pub(super) struct Follower {
    peers: Vec<Peer>,
    election: Option<u64>,
    source: Option<usize>,
    seq: u16,
    pub active: bool,
}
impl Follower {
    pub fn new(ips: &[IpAddr]) -> Self {
        Self {
            peers: ips.iter().copied().map(Peer::new).collect(),
            election: None,
            source: None,
            seq: 0,
            active: false,
        }
    }
    pub fn transmit(&mut self, ours: u64, owned: &[IpAddr], now: u64, mut send: impl FnMut(bool, IpAddr, &[u8])) {
        if !self.active {
            return;
        }
        for p in &mut self.peers {
            if !owned.contains(&p.ip) {
                continue;
            }
            if let Some((priority, class)) = FOLLOWER_ADVERTISEMENT.filter(|_| !p.advertised) {
                let mut announce = build_announce(ours, self.seq);
                self.seq = self.seq.wrapping_add(1);
                announce[47..49].copy_from_slice(&[priority, class]);
                send(false, p.ip, &announce);
                p.advertised = true;
            }
            for (lease, (kind, interval)) in p.leases.iter_mut().zip(SUBSCRIPTIONS) {
                if now < lease.retry || lease.expires.saturating_sub(now) >= RENEW_NS {
                    continue;
                }
                self.seq = self.seq.wrapping_add(1);
                let msg = subscription(ours, self.seq, &p.port, false, kind, interval, LEASE_SECONDS);
                send(false, p.ip, &msg);
                lease.requested = true;
                lease.retry = now.saturating_add(RETRY_NS);
            }
            if now >= p.next_delay {
                self.seq = self.seq.wrapping_add(1);
                send(true, p.ip, &build_delay_req(ours, self.seq));
                p.delay = Some((self.seq, now));
                p.next_delay = now.saturating_add(DELAY_INTERVAL_NS);
            }
        }
    }

    fn announce(&mut self, tl: &PtpTimeline, i: usize, h: &PtpHeader, pkt: &[u8]) {
        let p = &mut self.peers[i];
        let Some((gm, _)) = parse_announce_grandmaster(pkt) else {
            return;
        };
        let new_source = p.port[..8] != h.source_port_identity[..8];
        if p.gm != gm || new_source {
            let (advertised, next_delay) = (p.advertised, p.next_delay);
            *p = Peer::new(p.ip);
            p.next_delay = next_delay;
            p.advertised = advertised;
        }
        p.port = h.source_port_identity;
        p.gm = gm;
        let election = (gm != 0 && gm != tl.clock_id && self.peers.iter().all(|p| p.gm == gm)).then_some(gm);
        if self.election != election || (new_source && self.source == Some(i)) {
            *lock(&tl.estimate) = Estimate::default();
            for p in &mut self.peers {
                p.pending.clear();
                p.last_sync = None;
                p.delay = None;
            }
            self.source = None;
        }
        self.election = election;
        tl.set_peer_clock_id(election.unwrap_or(0));
    }

    pub fn receive(&mut self, tl: &PtpTimeline, ip: IpAddr, h: &PtpHeader, pkt: &[u8], now: u64) {
        if !self.active {
            return;
        }
        let Some(i) = self.peers.iter().position(|p| p.ip == ip) else {
            return;
        };
        let p = &mut self.peers[i];
        if h.msg_type == MSG_ANNOUNCE {
            self.announce(tl, i, h, pkt);
            return;
        }
        if p.port[..8] != h.source_port_identity[..8] {
            return;
        }
        if h.msg_type == MSG_SIGNALING && pkt.get(34..44) == Some(port_identity(tl.clock_id).as_slice()) {
            for (typ, value) in tlvs(pkt) {
                if typ != GRANT || value.len() != 8 {
                    continue;
                }
                if let Some(j) = SUBSCRIPTIONS.iter().position(|(kind, _)| *kind == value[0] >> 4) {
                    let lease = &mut p.leases[j];
                    // Signaling sequences belong to their sender. Grants name
                    // a source, target port and subscription type.
                    if std::mem::take(&mut lease.requested) {
                        let seconds = u32::from_be_bytes(value[2..6].try_into().unwrap()).min(LEASE_SECONDS);
                        lease.expires = now.saturating_add(u64::from(seconds) * 1_000_000_000);
                    }
                }
            }
            return;
        }
        if self.election != Some(p.gm) {
            return;
        }
        // A HomePod can move its port after its first Announce. Renew the
        // grant at its current port while still matching by clock identity.
        p.port = h.source_port_identity;
        let corr = i64::from_be_bytes(pkt[8..16].try_into().unwrap()) / 65536;
        if h.msg_type == MSG_DELAY_RESP {
            if self.source == Some(i) {
                if let Some(reverse) = p.delay_response(h.sequence_id, tl.clock_id, pkt, corr) {
                    lock(&tl.estimate).delay(now, reverse);
                }
            }
            return;
        }
        if !matches!(h.msg_type, MSG_SYNC | MSG_FOLLOW_UP) {
            return;
        }
        let Some((at, forward)) = p.sync_pair(h, pkt, now, corr) else {
            return;
        };
        let gm = p.gm;
        // Prefer a fresh direct path from the GM. Also accept a relay when
        // it is the only source actually delivering the elected clock.
        if let Some(other) = self.source.filter(|j| *j != i) {
            if p.port[..8] != gm.to_be_bytes()
                && self.peers[other]
                    .last_sync
                    .is_some_and(|(_, t)| now.saturating_sub(t) < STALE_NS)
            {
                return;
            }
        }
        let mut estimate = lock(&tl.estimate);
        if self.source != Some(i) {
            *estimate = Estimate::default();
        }
        self.source = Some(i);
        estimate.sync(gm, at, forward);
    }
}
