//! A HomePod clock exercised with simulated UDP receipt times.
use super::*;

const GM: u64 = 0x1234_0088_0000_0008;
const ORIGIN: u64 = 987_654_000_000;
const PATH_NS: u64 = 60_000;
const RELAY_NS: u64 = 113_000_000;

pub(crate) struct ClockPod {
    pub timeline: PtpTimeline,
    follower: Follower,
    members: Vec<IpAddr>,
    pub gm: u64,
    source: u64,
    epoch: u64,
    ppm: u64,
    seq: u16,
    expiry: [u64; 3],
    pub requests: [usize; 3],
    pub delays: usize,
    last_delay: Option<u64>,
}

impl ClockPod {
    pub fn new(pair: bool, ppm: u64) -> Self {
        let mut members = vec!["127.0.0.2".parse().unwrap()];
        if pair {
            members.push("127.0.0.3".parse().unwrap());
        }
        let mut timeline = PtpTimeline::new(PtpMasterClock::new(), 0x1111).serving(&members);
        timeline.mode = ClockMode::Follow;
        let mut follower = Follower::new(&members);
        follower.active = true;
        let mut pod = Self {
            timeline,
            follower,
            members,
            gm: GM,
            source: GM,
            epoch: ORIGIN,
            ppm,
            seq: 0,
            expiry: [0; 3],
            requests: [0; 3],
            delays: 0,
            last_delay: None,
        };
        pod.announce(0);
        pod
    }

    pub fn time(&self, local: u64) -> u64 {
        self.epoch + local + local * self.ppm / 1_000_000
    }
    fn deliver(&mut self, member: usize, bytes: &[u8], now: u64) {
        let header = parse_header(bytes).unwrap();
        self.follower
            .receive(&self.timeline, self.members[member], &header, bytes, now);
    }
    fn announce(&mut self, now: u64) {
        for i in 0..self.members.len() {
            // For a pair both name one GM, which lives on the non-leader.
            let mut a = build_announce(self.from_member(i), self.seq);
            a[53..61].copy_from_slice(&self.gm.to_be_bytes());
            a[28..30].copy_from_slice(&1u16.to_be_bytes());
            self.deliver(i, &a, now);
        }
    }
    fn from_member(&self, i: usize) -> u64 {
        if i + 1 == self.members.len() {
            self.source
        } else {
            0xaaaa
        }
    }
    pub fn change_clock(&mut self, now: u64) {
        self.gm += 1;
        self.source = self.gm;
        self.epoch += 3_000_000_000_000;
        self.announce(now);
        self.expiry = [0; 3];
        self.last_delay = None;
    }

    /// Each tick can deliver one two-step exchange. The receiver answers a
    /// Delay_Req but never asks the PC for delay. It emits no Sync without
    /// the negotiated unicast subscription.
    pub fn tick(&mut self, at: u64) {
        let mut sent = Vec::new();
        self.follower
            .transmit(self.timeline.clock_id, &self.members, at, |event, ip, msg| {
                sent.push((event, ip, msg.to_vec()));
            });
        let selected = self.members.len() - 1;
        for (event, ip, msg) in sent {
            assert_eq!(msg[0] >> 4, 1);
            assert_eq!(&msg[28..30], &[0x80, 5]);
            assert_eq!(msg.len(), u16::from_be_bytes(msg[2..4].try_into().unwrap()) as usize);
            let i = self.members.iter().position(|m| *m == ip).unwrap();
            let source = self.from_member(i);
            let seq = u16::from_be_bytes(msg[30..32].try_into().unwrap());
            if event {
                assert_eq!(msg[0] & 15, 1);
                if i == selected {
                    if let Some(t) = self.last_delay {
                        assert_eq!(at - t, 1_000_000_000);
                    }
                    self.last_delay = Some(at);
                    self.delays += 1;
                }
                let resp = build_delay_resp(source, seq, self.time(at + PATH_NS), &msg[20..30].try_into().unwrap());
                self.deliver(i, &resp, at + 2 * PATH_NS);
            } else {
                assert_eq!(msg[0] & 15, 12);
                assert_eq!(&msg[44..48], &[0, 4, 0, 6]);
                assert_eq!(u32::from_be_bytes(msg[50..54].try_into().unwrap()), 30);
                let kind = msg[48] >> 4;
                let j = [0, 11, 9].iter().position(|k| *k == kind).unwrap();
                if kind == 0 {
                    assert_eq!(msg[49] as i8, -3);
                }
                if i == selected {
                    self.requests[j] += 1;
                    self.expiry[j] = at + 30_000_000_000;
                }
                let mut grant = msg.clone();
                grant[2..4].copy_from_slice(&56u16.to_be_bytes());
                grant[34..44].copy_from_slice(&msg[20..30]);
                grant[20..28].copy_from_slice(&source.to_be_bytes());
                grant[44..48].copy_from_slice(&[0, 5, 0, 8]);
                grant.extend_from_slice(&[0, 1]);
                self.deliver(i, &grant, at + PATH_NS);
            }
        }
        assert!(at < self.expiry[0], "HomePod has stopped sending Sync");
        self.seq = self.seq.wrapping_add(1);
        let relay = if self.source == self.gm { 0 } else { RELAY_NS };
        let mut sync = build_sync(self.source, self.seq, 0);
        let mut fup = build_follow_up(self.source, self.seq, self.time(at) - relay);
        // Half the residence time is carried by each packet. The PTP port
        // changes after Announce. Follow_Up can overtake Sync.
        for pkt in [&mut sync, &mut fup] {
            pkt[28..30].copy_from_slice(&2u16.to_be_bytes());
            pkt[8..16].copy_from_slice(&((relay as i64 / 2) << 16).to_be_bytes());
        }
        self.deliver(selected, &fup, at + PATH_NS);
        self.deliver(selected, &sync, at + PATH_NS);
    }
}

#[test]
fn follower_renews_grants_and_requests_delay_once_per_second() {
    let mut pod = ClockPod::new(false, 0);
    for i in 0..=480 {
        pod.tick(i * 125_000_000);
    }
    assert_eq!(pod.delays, 61);
    assert_eq!(pod.requests, [3; 3]);
    let mut requests = vec![];
    let mut f = Follower::new(&pod.members);
    f.active = true;
    for t in [0, 125_000_000, 499_999_999, 500_000_000] {
        f.transmit(1, &pod.members, t, |event, _, _| {
            if !event {
                requests.push(t)
            }
        });
    }
    assert_eq!(requests, [0, 0, 0, 500_000_000, 500_000_000, 500_000_000]);
}

#[test]
fn only_matched_corrected_exchanges_count_toward_lock() {
    let mut pod = ClockPod::new(false, 0);
    pod.source = 0xabc; // member relaying its partner
    pod.announce(0);
    pod.tick(0);
    pod.tick(125_000_000);
    let at = 250_000_000;
    let sync = build_sync(pod.source, 45, 0);
    pod.deliver(0, &sync, at);
    pod.deliver(0, &build_follow_up(pod.gm, 45, pod.time(at)), at);
    pod.deliver(0, &build_follow_up(pod.source, 4, pod.time(at)), at);
    assert!(!pod.timeline.clock_status(pod.timeline.instant_at(at)).ready);
    pod.tick(at);
    let when = at + PATH_NS;
    let status = pod.timeline.clock_status(pod.timeline.instant_at(when));
    assert!(status.ready);
    assert_eq!(status.grandmaster, Some(pod.gm));
    assert!(status.offset_ns.unwrap().abs_diff(ORIGIN as i64) <= PATH_NS);
    // A 90 ms Wi-Fi queue on the next Sync must not move the media clock.
    let at = 375_000_000;
    pod.deliver(0, &build_sync(pod.source, 4, 0), at + 90_000_000);
    pod.deliver(0, &build_follow_up(pod.source, 4, pod.time(at)), at + 90_000_000);
    assert_eq!(
        pod.timeline
            .clock_status(pod.timeline.instant_at(at + 90_000_000))
            .offset_ns,
        status.offset_ns
    );
    assert!(
        !pod.timeline
            .clock_status(pod.timeline.instant_at(at + 4_000_000_000))
            .ready
    );
}

/// Real UDP ports for a scripted RTSP receiver. Its boot clock starts at
/// ORIGIN. The long evidence and lease periods are simulated in ClockPod.
pub(crate) struct WirePod {
    pub ports: PtpPorts,
    local: IpAddr,
    general: UdpSocket,
    event: UdpSocket,
    boot: Instant,
}
impl WirePod {
    pub fn bind(local: IpAddr, remote: IpAddr) -> Self {
        let a = UdpSocket::bind((local, 0)).unwrap();
        let b = UdpSocket::bind((local, 0)).unwrap();
        let event = UdpSocket::bind((remote, 0)).unwrap();
        let general = UdpSocket::bind((remote, 0)).unwrap();
        general.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let ports = PtpPorts {
            local_event: a.local_addr().unwrap().port(),
            local_general: b.local_addr().unwrap().port(),
            peer_event: event.local_addr().unwrap().port(),
            peer_general: general.local_addr().unwrap().port(),
        };
        Self {
            ports,
            local,
            general,
            event,
            boot: Instant::now(),
        }
    }
    pub fn clock(&self) -> (u64, u64, Instant) {
        (GM, ORIGIN, self.boot)
    }

    pub fn announce(&self) {
        self.general
            .send_to(&build_announce(GM, 0), (self.local, self.ports.local_general))
            .unwrap();
    }
    pub fn follow_sender(&self) {
        self.event.send_to(&build_delay_req(GM, 42), (self.local, self.ports.local_event)).unwrap();
    }
    pub fn grant_and_sync(&self, conn: &std::net::TcpStream, sender_id: u64) {
        self.announce();
        let mut grants = [false; 3];
        let mut buf = [0; 256];
        while grants != [true; 3] {
            let (n, _) = self.general.recv_from(&mut buf).unwrap();
            if n != 54 || buf[0] != 0x1c || buf[44..48] != [0, 4, 0, 6] {
                continue;
            }
            if buf[20..28] != sender_id.to_be_bytes() {
                continue;
            } // datagram from the preceding session
            let kind = buf[48] >> 4;
            let i = [0, 11, 9].iter().position(|k| *k == kind).unwrap();
            let grant = subscription(GM, i as u16, &port_identity(sender_id), true, kind, buf[49] as i8, 30);
            self.general
                .send_to(&grant, (self.local, self.ports.local_general))
                .unwrap();
            grants[i] = true;
        }
        // The first subscription proves the receiver can now announce to an
        // active sender. Keep sending until its stream SETUP arrives.
        self.announce();
        conn.set_read_timeout(Some(Duration::from_millis(130))).unwrap();
        for seq in 0..12 {
            let origin = ORIGIN + self.boot.elapsed().as_nanos() as u64;
            self.event
                .send_to(&build_sync(GM, seq, 0), (self.local, self.ports.local_event))
                .unwrap();
            self.general
                .send_to(
                    &build_follow_up(GM, seq, origin),
                    (self.local, self.ports.local_general),
                )
                .unwrap();
            match conn.peek(&mut [0]) {
                Ok(n) => {
                    assert!(n > 0 && seq >= 2, "stream SETUP overtook the clock exchange");
                    conn.set_read_timeout(None).unwrap();
                    return;
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => panic!("RTSP receive failed: {e}"),
            }
        }
        panic!("the stream SETUP never arrived");
    }
}

#[test]
fn two_way_offset_needs_our_request_and_a_bounded_round_trip() {
    let mut pod = ClockPod::new(false, 0);
    for i in 0..3 {
        pod.tick(i * 125_000_000);
    }
    let status = |pod: &ClockPod, at| pod.timeline.clock_status(pod.timeline.instant_at(at));
    let initial = status(&pod, 250_100_000).offset_ns;
    let request = |pod: &mut ClockPod, at| {
        let mut delay = None;
        pod.follower
            .transmit(pod.timeline.clock_id, &pod.members, at, |event, _, msg| {
                if event {
                    delay = Some(msg.to_vec());
                }
            });
        parse_header(&delay.unwrap()).unwrap()
    };
    let at = 1_000_000_000;
    let h = request(&mut pod, at);
    let origin = pod.time(at) + PATH_NS;
    for (seq, peer, t4) in [
        (h.sequence_id.wrapping_sub(1), h.source_port_identity, origin),
        (h.sequence_id, [0xff; 10], origin),
        (h.sequence_id, h.source_port_identity, origin + 251_000_000),
    ] {
        pod.deliver(0, &build_delay_resp(pod.source, seq, t4, &peer), at + 2 * PATH_NS);
        assert_eq!(status(&pod, at + 2 * PATH_NS).offset_ns, initial);
    }
    // A good response recovers both directions of LAN propagation delay.
    pod.tick(at + 125_000_000);
    let at = 2_000_000_000;
    let h = request(&mut pod, at);
    let reply = build_delay_resp(
        pod.source,
        h.sequence_id,
        pod.time(at) + PATH_NS,
        &h.source_port_identity,
    );
    pod.deliver(0, &reply, at + 2 * PATH_NS);
    assert_eq!(status(&pod, at + 2 * PATH_NS).offset_ns, Some(ORIGIN as i64));
    // A busy reverse path must not displace the shorter two-way measurement.
    pod.tick(at + 125_000_000);
    let at = 3_000_000_000;
    let h = request(&mut pod, at);
    let reply = build_delay_resp(
        pod.source,
        h.sequence_id,
        pod.time(at) + PATH_NS + 100_000_000,
        &h.source_port_identity,
    );
    pod.deliver(0, &reply, at + 100_000_000 + 2 * PATH_NS);
    let filtered = status(&pod, at + 100_000_000 + 2 * PATH_NS);
    assert!(filtered.ready);
    assert_eq!(filtered.offset_ns, Some(ORIGIN as i64));
}
