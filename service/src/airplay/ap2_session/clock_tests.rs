use super::*;
use crate::airplay::ap2_ptp::clock_peer::WirePod;
use crate::airplay::test_peers::{read_request_headers, reply};
use plist::{Dictionary, Value};
use std::io::{BufReader, Cursor};
use std::net::TcpListener;

#[test]
fn serving_starts_the_stream_then_remembers_the_clock_and_limits_failed_locks() {
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    let remote: IpAddr = "127.0.0.29".parse().unwrap();
    let pod = Arc::new(WirePod::bind(local, remote));
    let ports = pod.ports;
    let (gm, origin, boot) = pod.clock();
    let control = TcpListener::bind((remote, 0)).unwrap();
    let events = TcpListener::bind((remote, 0)).unwrap();
    let media = UdpSocket::bind((remote, 0)).unwrap();
    let media_port = media.local_addr().unwrap().port();
    let port = control.local_addr().unwrap().port();
    let renderer = AirPlayRenderer {
        friendly_name: "Clock test mini".into(),
        mac_id: "001122334455".into(),
        ip: remote,
        port,
        airplay_port: Some(port),
        encryption_types: vec![0],
        codecs: vec![0, 1],
        password_protected: false,
        encryption_key_required: false,
        features: Some(crate::airplay::discovery::FEAT_PTP),
        pk: None,
        model: Some("AudioAccessory5,1".into()),
        group: Some(crate::airplay::discovery::GroupTxt { tsid: "solo-group".into(), name: None, leader: true }),
        pair: None,
        raop: Default::default(),
        firmware: None,
    };
    let still_announcing = pod.clone();
    let receiver = std::thread::spawn(move || {
        // First serve, a successful follower, then two followers that never lock
        // and their last-resort servers. After forgetting Follow the receiver
        // adopts our clock once it has the stream and SETPEERSX.
        for attempt in 0..8 {
            let (mut sock, _) = control.accept().unwrap();
            let mut r = BufReader::new(sock.try_clone().unwrap());
            let mut sender_id = None;
            let mut events_up = None;
            let mut clock_ready = false;
            let mut stream_up = false;
            while let Some((line, seq, _, body)) = read_request_headers(&mut r) {
                let method = line.split_whitespace().next().unwrap();
                let mut answer = Dictionary::new();
                match method {
                    "SETUP" if sender_id.is_none() => {
                        let req = Value::from_reader(Cursor::new(body)).unwrap();
                        assert!(req.as_dictionary().unwrap().get("groupUUID").is_none());
                        let peer = req.as_dictionary().unwrap()["timingPeerInfo"].as_dictionary().unwrap();
                        sender_id = peer["ClockID"].as_unsigned_integer();
                        answer.insert("eventPort".into(), events.local_addr().unwrap().port().into());
                    }
                    "RECORD" => {
                        pod.announce(); // before a stream exists a mini keeps announcing itself
                        events_up = Some(events.accept().unwrap());
                    }
                    "SETPEERSX" if matches!(attempt, 0 | 3 | 5 | 6 | 7) => {
                        assert!(stream_up);
                        if attempt == 6 { pod.follow_sender(); } else { pod.announce(); }
                    }
                    "SETPEERS" | "SETPEERSX" => panic!("peer list on follower attempt {attempt}"),
                    "SETUP" => {
                        assert!(events_up.is_some());
                        assert!(matches!(attempt, 0 | 3 | 5 | 6 | 7) || clock_ready);
                        let mut p = Dictionary::new();
                        for k in ["controlPort", "dataPort"] {
                            p.insert(k.into(), media_port.into());
                        }
                        answer.insert("streams".into(), Value::Array(vec![Value::Dictionary(p)]));
                        stream_up = true;
                    }
                    _ => {}
                }
                let mut bytes = Vec::new();
                plist::to_writer_binary(&mut bytes, &Value::Dictionary(answer)).unwrap();
                reply(&mut sock, seq, "200 OK", &bytes);
                if method == "RECORD" && attempt == 1 {
                    pod.grant_and_sync(&sock, sender_id.unwrap());
                    clock_ready = true;
                }
            }
            assert_eq!(stream_up, !matches!(attempt, 2 | 4));
            drop(events_up);
        }
    });

    use crate::{app::App, user_config::UserConfig};
    let dir = std::env::temp_dir().join(format!("sts-homepod-clock-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("config.json");
    let id = renderer.stable_id();
    let mut starts = vec![];
    for connect in 0..6 {
        let settings = if connect == 0 { UserConfig::at_path(path.clone()) } else { UserConfig::load_at_path(path.clone()) };
        let app = App::with_settings(App::test_config(), settings, None, None);
        let (capture, samples_rx) = crossbeam_channel::unbounded();
        let cfg = AirPlay2SessionConfig {
            family: crate::delay::Family::OtherApple,
            loss_history: Default::default(),
            legacy_sync_depth: false,
            prior_need_ms: None,
            renderer: renderer.clone(),
            local_ip: local,
            samples_rx,
            initial_volume: Some(25),
            volume_limit: None, initially_muted: false, adopt_volume_up_to: None,
            prefer_realtime: true,
            latency_ms: 200,
            stored_pairing: None,
            homepod_realtime: true,
            homepod_latency_ms: 200,
            buffered_refused_before: false,
            preferred_clock: app.speaker_settings(&id).airplay_clock_mode,
            clock_observer: app.homepod_clock_observer(&renderer),
        };
        let tried = Mutex::new(Vec::new());
        let start = Instant::now();
        let session = AirPlay2Session::start_homepod_realtime(
            cfg,
            Duration::from_secs(1),
            |_, _, _| Ok([8; 32]),
            |ips, local, name, mode| {
                tried.lock().unwrap().push(mode);
                let clock = spawn_clock_on(ips, local, ports, name, true, mode)?;
                // Elapse the first-stage evidence window without a five-second sleep.
                clock
                    .timeline
                    .clone()
                    .served_since(ips, Instant::now() - crate::airplay::evidence::KEEPS_OWN_CLOCK_AFTER);
                Ok(clock)
            },
        )
        .unwrap();
        starts.push(tried.into_inner().unwrap());
        if connect != 1 {
            let timeline = &session.ptp_session.as_ref().unwrap().timeline;
            assert_eq!(timeline.mode(), ClockMode::Serve);
            if connect != 4 {
                assert_eq!(timeline.peer_contact(Instant::now()), crate::airplay::evidence::PtpContact::Neither);
            }
            if connect == 0 || connect == 5 {
                assert!(start.elapsed() < crate::airplay::evidence::KEEPS_OWN_CLOCK_AFTER);
            }
            if connect != 4 {
                timeline.stream_setup(Instant::now() - crate::airplay::evidence::KEEPS_OWN_CLOCK_AFTER);
                still_announcing.announce();
            }
            std::thread::sleep(Duration::from_millis(350));
            let memory = UserConfig::load_from(&path).speaker_settings.remove(&id).unwrap_or_default();
            if connect == 4 {
                assert!(session.fault().is_none());
                assert_eq!(memory.airplay_clock_mode, Some(ClockMode::Serve));
            } else if connect == 0 || connect == 5 {
                assert_eq!(session.fault().unwrap().code, crate::airplay::ap2_realtime::PTP_FOLLOW_RECEIVER);
                assert_eq!(memory.airplay_clock_mode, Some(ClockMode::Follow));
            } else {
                assert!(session.fault().is_none(), "last-resort serving runs through own-clock evidence");
                assert_eq!(memory.airplay_clock_mode, (connect == 2).then_some(ClockMode::Follow));
                assert_eq!(memory.airplay_follow_timeouts, u8::from(connect == 2));
            }
            session.stop();
            // Discard the serving stream before decoding the next session.
            media.set_nonblocking(true).unwrap();
            while media.recv(&mut [0; 2048]).is_ok() {}
            media.set_nonblocking(false).unwrap();
            continue;
        }
        let status = session.clock_status().unwrap();
        assert!(status.ready && status.mode == ClockMode::Follow);
        assert!(session.evidence_probe().read().came_up());
        // Feed the normal capture entry point. The receiver counts decoded
        // frames only while the RTP anchor is on its own boot clock.
        media.set_read_timeout(Some(Duration::from_millis(8))).unwrap();
        let block = Arc::new([123i16.to_le_bytes(), (-123i16).to_le_bytes()].concat().repeat(441));
        let mut heard = 0;
        let mut anchor = None;
        let end = Instant::now() + Duration::from_secs(2);
        let mut next_capture = Instant::now();
        let mut decoder = alac::Decoder::new(
            alac::StreamInfo::from_sdp_format_parameters("352 0 16 40 10 14 2 255 0 0 44100").unwrap(),
        );
        let mut buf = [0; 2048];
        while heard < 352 * 6 && Instant::now() < end {
            while next_capture <= Instant::now() {
                capture.send(PcmFrame(block.clone())).unwrap();
                next_capture += Duration::from_millis(10);
            }
            let Ok(n) = media.recv(&mut buf) else { continue };
            let head = u32::from_be_bytes(buf[4..8].try_into().unwrap());
            if buf[1] == 0xd7 {
                assert_eq!(n, 28);
                assert_eq!(buf[16..20], head.wrapping_sub(8820).to_be_bytes());
                assert_eq!(buf[20..28], gm.to_be_bytes());
                anchor = Some((head, u64::from_be_bytes(buf[8..16].try_into().unwrap())));
                continue;
            }
            let Some((first, stamp)) = anchor else { continue };
            let due = stamp + head.wrapping_sub(first) as u64 * 1_000_000_000 / 44_100;
            if due.abs_diff(origin + boot.elapsed().as_nanos() as u64) < 50_000_000 {
                let payload = crate::airplay::test_audio::open_audio(&[8; 32], &buf[..n]);
                let mut pcm = [0i16; 704];
                let decoded = decoder.decode_packet(&payload, &mut pcm).unwrap();
                assert!(decoded.chunks_exact(2).all(|stereo| stereo == [123, -123]));
                heard += decoded.len() / 2;
            }
        }
        assert_eq!(heard, 352 * 6, "a connected HomePod must hear the marked audio");

        session.stop();
    }
    assert_eq!(
        starts,
        [vec![ClockMode::Serve], vec![ClockMode::Follow], vec![ClockMode::Follow, ClockMode::Serve], vec![ClockMode::Follow, ClockMode::Serve], vec![ClockMode::Serve], vec![ClockMode::Serve]]
    );
    receiver.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stream_setup_requires_fresh_lock_and_times_out_on_the_bound() {
    use crate::airplay::ap2_ptp::clock_peer::ClockPod;
    let mut pod = ClockPod::new(false, 0);
    let deadline = pod.timeline.instant_at(0) + FOLLOW_SETUP_TIMEOUT;
    assert_eq!(
        clock_setup(&pod.timeline, deadline - Duration::from_nanos(1), deadline),
        ClockSetup::Wait
    );
    assert_eq!(
        clock_setup(&pod.timeline, deadline, deadline),
        ClockSetup::RetryOtherMode
    );
    for i in 0..=2 {
        pod.tick(i * 125_000_000);
        let at = pod.timeline.instant_at(i * 125_000_000 + 100_000);
        assert_eq!(
            clock_setup(&pod.timeline, at, deadline),
            if i == 2 { ClockSetup::Proceed } else { ClockSetup::Wait }
        );
    }
    assert_eq!(
        clock_setup(&pod.timeline, pod.timeline.instant_at(3_300_000_000), deadline),
        ClockSetup::Wait
    );
}
