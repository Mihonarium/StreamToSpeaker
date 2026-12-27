use super::*;
use crate::airplay::fake_raop::{Answer, FakeRaop};
use crate::model::facts::{Applies, Level, Progress, SearchPhase};
use crate::model::situation::{ConnKind, RowState};
use crate::user_config::SpeakerSettings;

#[test]
fn folded_sonos_and_airplay_show_the_figures_for_each_choice() {
    let ap = FakeRaop::start(|_| Answer::Normal);
    let fake =
        FakeRenderer::start(|_| Reply::ok(&renderer_description("Den", &["ZoneGroupTopology"])));
    let found = DiscoveryState::new();
    found.replace(vec![crate::ssdp::fetch_and_parse_device(
        &fake.url("/description.xml"),
        WAIT,
        ServiceUrls::AsGiven,
    )
    .unwrap()]);
    let mut cfg = UserConfig::in_memory();
    cfg.speaker_settings.insert(
        DEN.into(),
        SpeakerSettings {
            delay_change_ms: -35,
            show_as: Some("Kitchen".into()),
            last_played: Some(12),
            ..Default::default()
        },
    );
    let airplay = "airplay:0A1B2C3D4E5F";
    cfg.speaker_settings.insert(
        airplay.into(),
        SpeakerSettings {
            delay_choice: Some(crate::delay::DelayChoice::Steady),
            delay_change_ms: 75,
            steady_delay_change_ms: -150,
            ..Default::default()
        },
    );
    let mut r = connections::airplay_rig(&ap, cfg, Some(found));
    assert_eq!(super::super::speaker_for_pick(&r.app, airplay), id());
    use crate::settings::{real::AppSettings, SettingsPort};
    let rows = AppSettings::new(r.app.clone()).speakers().speakers;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].id.as_str(), &rows[0].kind), (DEN, &SpeakerKind::Sonos));
    for choice in [
        crate::delay::DelayChoice::Steady,
        crate::delay::DelayChoice::Short,
    ] {
        r.app.set_delay_choice(airplay, choice).unwrap();
        let scene = r.driver.scene();
        assert_eq!(scene.speakers.len(), 1);
        let s = &scene.speakers[0];
        assert_eq!(
            (&s.id, &s.kind, s.name.as_str()),
            (&id(), &SpeakerKind::Sonos, "Kitchen")
        );
        assert_eq!(s.address.as_deref(), Some("127.0.0.1"));
        assert!(s.used_here);
        assert_eq!(s.last_used, Some(12));
        assert_eq!(s.way, WayChoice::Native);
        assert_eq!(
            s.airplay,
            Some(if choice == crate::delay::DelayChoice::Short {
                WayChoice::AirPlayShort
            } else {
                WayChoice::AirPlaySteady
            })
        );
        let figures: Vec<_> = s
            .ways
            .iter()
            .map(|w| {
                (
                    w.way,
                    w.delay.own_ms,
                    w.delay.change_ms,
                    w.range.max_removed_ms,
                    w.range.max_added_ms,
                    w.applies,
                )
            })
            .collect();
        // The native Sonos identity determines the AirPlay offset and floor.
        assert_eq!(
            figures,
            [
                (WayChoice::Native, 200, -35, 200, 1000, Applies::Live),
                (
                    WayChoice::AirPlayShort,
                    300,
                    75,
                    100,
                    699,
                    Applies::Reconnect
                ),
                (
                    WayChoice::AirPlaySteady,
                    2000,
                    -150,
                    1000,
                    1000,
                    Applies::Reconnect
                ),
            ]
        );
        let bounds: Vec<_> = s.ways.iter().map(|w| w.bounds()).collect();
        assert_eq!(bounds, [(0, 1200), (200, 999), (1000, 3000)]);
        assert!(s.ways.iter().all(|w| w.delay.from == crate::model::facts::DelayFrom::Asked && w.delay.floor_ms == if w.way == WayChoice::Native { 0 } else { 200 }));
    }
}

/// The offer the engine makes once an AirPlay speaker's sound cut out on
/// its short delay (it stopped responding) reaches the scene, on that way
/// only, until it is closed; with delay removed, the offer adds some back.
#[test]
fn a_cut_out_offer_reaches_the_way_it_was_made_for() {
    use crate::model::facts::CutOutOffer;
    use WayChoice::{AirPlayShort, AirPlaySteady};
    let ap = FakeRaop::start(|_| Answer::Normal);
    let mut r = connections::airplay_rig(&ap, UserConfig::in_memory(), None);
    let office = "airplay:0A1B2C3D4E5F";
    let speaker = SpeakerId::new(office);
    let offers = |r: &mut Rig| -> Vec<(WayChoice, Option<CutOutOffer>)> {
        let scene = r.driver.scene();
        let row = scene.speakers.iter().find(|s| s.id == speaker).expect("Office has a row");
        row.ways.iter().map(|w| (w.way, w.offer)).collect()
    };
    // The fresh RAOP speaker starts on Steady. Select Short to exercise its offer.
    assert_eq!(r.app.delay_status_of(office).choice, Some(crate::delay::DelayChoice::Steady));
    r.app.set_delay_choice(office, crate::delay::DelayChoice::Short).unwrap();
    assert_eq!(offers(&mut r), [(AirPlayShort, None), (AirPlaySteady, None)]);
    r.app.note_cut_out(office);
    assert_eq!(offers(&mut r), [(AirPlayShort, Some(CutOutOffer::UseSteady)), (AirPlaySteady, None)]);
    // Its ×.
    r.send(Command::DelayOffer { speaker: speaker.clone(), take: false });
    assert_eq!(offers(&mut r), [(AirPlayShort, None), (AirPlaySteady, None)]);
    // With 30 ms removed: those 30 ms back.
    r.app.change_delay(Some(office), crate::delay::Request::Remove(30)).unwrap();
    r.app.note_cut_out(office);
    assert_eq!(offers(&mut r), [(AirPlayShort, Some(CutOutOffer::Add { ms: 30 })), (AirPlaySteady, None)]);
    // Taken: the delay is back where it was, and the offer is gone.
    r.send(Command::DelayOffer { speaker: speaker.clone(), take: true });
    assert_eq!(offers(&mut r), [(AirPlayShort, None), (AirPlaySteady, None)]);
    assert_eq!(r.app.delay_status_of(office).change_ms, 0);
}

#[test]
fn the_readmes_back_to_buffered_instruction_works_after_a_listener_checks_the_room() {
    let readme = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../README.md"));
    for paragraph in readme.split("\n\n").filter(|p| p.contains("click **Back to Buffered**")) {
        if !paragraph.contains("30 seconds") && !paragraph.contains("while the button") {
            back_to_buffered_stays_available_while_the_listener_checks_the_room();
        }
    }
}

#[test]
fn back_to_buffered_stays_available_while_the_listener_checks_the_room() {
    use crate::airplay::{discovery::RAOP_SERVICE, AirPlayDiscoveryState};
    use crate::discovery_net::LanTargets;
    use crate::model::panel::{panel, About};
    use WayChoice::{AirPlayShort, AirPlaySteady};
    let lan = LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]);
    let found = AirPlayDiscoveryState::with_lan(lan);
    let office = mdns_sd::ServiceInfo::new(RAOP_SERVICE, "0A1B2C3D4E5F@Office", "office.local.",
        "192.168.1.17", 5000, &[("et", "0,1"), ("cn", "0,1")][..]).unwrap();
    found.ingest_for_tests(RAOP_SERVICE, &office);
    let mut r = Rig::on(App::with_settings(App::test_config(), UserConfig::in_memory(), None, Some(Arc::new(found))));
    let speaker = SpeakerId::new("airplay:0A1B2C3D4E5F");
    r.driver.connect_in_memory(Command::Switch { place: Place::of_speaker(&speaker), way: Some(AirPlaySteady) });
    r.driver.connect_in_memory(Command::ChooseWay { speaker: speaker.clone(), way: AirPlayShort });
    let recovery = |r: &mut Rig| match panel(&r.driver.scene()).about {
        About::Delay(d) => d.recovery.map(|(_, action)| action.command),
        _ => None,
    };
    let back = Command::BackToBuffered(speaker.clone());
    assert_eq!(recovery(&mut r), Some(back.clone()));
    r.send(Command::PanelShown(false));
    r.driver.skip(31_000);
    r.send(Command::PanelShown(true));
    assert_eq!(recovery(&mut r), Some(back.clone()), "the unanswered recovery action expired");
    r.driver.skip(569_000);
    assert_eq!(recovery(&mut r), None);
    assert_eq!(r.driver.command(Surface::Panel, &back), Err(Refusal::ControlChanged));
    r.send(Command::StayOnThisPc);
    assert_eq!(recovery(&mut r), None);
    assert_eq!(r.driver.command(Surface::Panel, &back), Err(Refusal::ControlChanged));
}

#[test]
fn only_the_listener_changes_a_realtime_answer() {
    use crate::airplay::record::{AirPlayWay, Heard};
    use WayChoice::{AirPlayShort, AirPlaySteady};
    let receiver = FakeRaop::start(|_| Answer::Normal);
    let mut r = connections::airplay_rig(&receiver, UserConfig::in_memory(), None);
    let id = SpeakerId::new("airplay:0A1B2C3D4E5F");
    let choose = |way| Command::ChooseWay { speaker: id.clone(), way };
    let facts = |r: &mut Rig| r.driver.scene().speakers.into_iter().find(|s| s.id == id).unwrap().realtime;
    r.send(Command::Switch { place: Place::of_speaker(&id), way: Some(AirPlaySteady) });
    r.settle();
    let connection = r.driver.scene().connection;
    r.send(Command::HeardAirPlay { speaker: id.clone(), connection });
    assert_eq!(facts(&mut r).heard, None, "Buffered uses the same transport on this speaker");
    r.send(choose(AirPlayShort));
    r.settle();
    assert!(facts(&mut r).back_to_buffered);
    r.driver.skip(31_000);
    r.send(Command::BackToBuffered(id.clone()));
    r.settle();
    assert_eq!(r.app.airplay_way_record(id.as_str(), AirPlayWay::AIRPLAY1).unwrap().heard.unwrap().says, Heard::Silent);
    assert_eq!(facts(&mut r).heard, Some(Heard::Silent));
    r.send(choose(AirPlayShort));
    r.settle();
    r.advance(30_000);
    assert!(facts(&mut r).back_to_buffered);
    assert_eq!(facts(&mut r).heard, Some(Heard::Silent));
    let connection = r.driver.scene().connection;
    r.send(Command::HeardAirPlay { speaker: id.clone(), connection });
    assert_eq!(facts(&mut r).heard, Some(Heard::Plays));
    assert!(!facts(&mut r).back_to_buffered);
    r.send(Command::Reconnect(id.clone()));
    assert!(crate::sendspin::server::test_player::eventually(|| {
        r.driver.bound().is_some_and(|(_, number)| number != connection)
    }));
    assert!(!facts(&mut r).back_to_buffered);
    r.app.note_cut_out(id.as_str());
    r.send(Command::UseBufferedOffer(id.clone()));
    r.settle();
    assert_eq!(r.app.delay_status_of(id.as_str()).choice, Some(crate::delay::DelayChoice::Steady));
    assert_eq!(facts(&mut r).heard, Some(Heard::Plays));
}

#[test]
fn reconnecting_does_not_renew_an_expired_real_time_offer() {
    use WayChoice::{AirPlayShort, AirPlaySteady};
    let receiver = FakeRaop::start(|_| Answer::Normal);
    let mut r = connections::airplay_rig(&receiver, UserConfig::in_memory(), None);
    let id = SpeakerId::new("airplay:0A1B2C3D4E5F");
    let switch = |way| Command::Switch { place: Place::of_speaker(&id), way: Some(way) };
    let choose = |way| Command::ChooseWay { speaker: id.clone(), way };
    let offered = |r: &mut Rig| r.driver.scene().speaker(&id).unwrap().realtime.back_to_buffered;
    r.send(switch(AirPlaySteady));
    r.settle();
    r.send(choose(AirPlayShort));
    r.settle();
    assert!(offered(&mut r));
    r.driver.skip(600_000);
    assert!(!offered(&mut r));
    let connection = r.driver.scene().connection;
    r.app.resync_now().unwrap();
    assert_ne!(r.driver.scene().connection, connection);
    assert!(!offered(&mut r));
    r.send(choose(AirPlaySteady));
    r.settle();
    r.send(choose(AirPlayShort));
    r.settle();
    assert!(offered(&mut r));
    r.send(Command::StayOnThisPc);
    r.settle();
    r.send(switch(AirPlayShort));
    r.settle();
    assert!(!offered(&mut r));
}

#[test]
fn hidden_speaker_is_visible_at_its_place_and_while_named() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = UserConfig::in_memory();
    cfg.speaker_settings.insert(
        DEN.into(),
        SpeakerSettings {
            hidden: true,
            ..Default::default()
        },
    );
    let mut r = Rig::new(&fake, cfg);
    assert!(r.driver.scene().speakers.is_empty());
    r.pick();
    r.settle();
    let scene = r.driver.scene();
    assert_eq!(scene.situation.place_speaker(), Some(&id()));
    assert_eq!(scene.speakers[0].id, id());
    r.send(Command::StayOnThisPc);
    r.settle();
    assert_eq!(r.driver.core.named(), Some(&id()));
    assert_eq!(r.driver.scene().speakers[0].id, id());
}

#[test]
fn absent_speakers_follow_their_network_except_for_the_place_and_name() {
    let mut cfg = remembered();
    cfg.sound_place.as_mut().unwrap().named = Some(SpeakerId::new("named"));
    for (key, net) in [(DEN, "old"), ("home", HOME_NET), ("other", "old")] {
        cfg.speaker_settings.insert(
            key.into(),
            SpeakerSettings {
                network: Some(NetId(net.into())),
                show_as: Some(format!("Room {key}")),
                last_played: Some(8),
                ..Default::default()
            },
        );
    }
    let mut r = Rig::on(App::with_settings(App::test_config(), cfg, None, None));
    let scene = r.driver.scene();
    assert_eq!(scene.situation.place_speaker(), Some(&id()));
    assert_eq!(
        scene
            .speakers
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["home", "named", DEN]
    );
    assert!(scene.speakers.iter().all(|s| s.ways.is_empty()));
    assert_eq!(scene.speakers[0].name, "Room home");
    assert_eq!(scene.speakers[0].last_used, Some(8));
    // Never listed with a name: the word for it, never its id.
    assert_eq!(scene.speakers[1].name, "Speaker");
    // Startup grace ends. The rules can now move off the old network's place.
    r.advance(place::numbers::AFTER_WAKE_MS + 1);
    assert_eq!(
        r.driver
            .scene()
            .situation
            .speaker(&SpeakerId::new("home"))
            .unwrap()
            .state,
        RowState::NotFound
    );
}

#[test]
fn enabled_music_assistant_has_its_own_row() {
    let mut r = Rig::on(App::for_tests());
    r.app.set_sendspin_source_enabled(true).unwrap();
    let scene = r.driver.scene();
    assert_eq!(scene.search.phase, SearchPhase::Off);
    let ma = SpeakerId::music_assistant();
    assert!(!scene.situation.speaker(&ma).unwrap().can_chime);
    use crate::sendspin::source::SourceState;
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
    r.driver.look();
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    assert_eq!(r.driver.situation().place_speaker(), Some(&ma));
    // A chime is mixed into what the app sends: Music Assistant can play
    // one only while it plays this PC's sound.
    assert!(!r.driver.scene().situation.speaker(&ma).unwrap().can_chime);
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: true });
    assert!(r.driver.scene().situation.speaker(&ma).unwrap().can_chime);
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.app.user_config.lock().unwrap().delay_shortcuts = true;
    r.driver.look();
    assert_eq!(r.driver.situation().doing, Doing::Playing);
    let keys = crate::platform::DelayKeys::default();
    assert!(r.windows.press_keys(&keys.0[1]));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(crate::sendspin_app::MA_OUTPUT_ID).change_ms, 0);
    r.send(Command::StayOnThisPc);
    r.settle();
    r.app.set_sendspin_source_enabled(false).unwrap();
    assert_eq!(scene.speakers.len(), 1);
    assert_eq!(scene.speakers[0].id, SpeakerId::music_assistant());
    assert_eq!(scene.speakers[0].name, "Music Assistant");
    assert!(scene.speakers[0].ways.is_empty());
    assert!(scene
        .situation
        .speaker(&SpeakerId::music_assistant())
        .is_some());
}

#[test]
fn music_assistant_follows_the_network_it_connected_on() {
    use crate::sendspin::source::SourceState;
    let mut r = Rig::on(App::for_tests());
    r.app.set_sendspin_source_enabled(true).unwrap();
    let ma = SpeakerId::music_assistant();
    let listed = |r: &mut Rig| r.driver.scene().speakers.iter().any(|s| s.id.is_music_assistant());
    let network = |r: &Rig| {
        let cfg = r.app.user_config.lock().unwrap();
        cfg.speaker_settings.get(crate::sendspin_app::MA_OUTPUT_ID).and_then(|s| s.network.clone())
    };
    let join = |r: &mut Rig, net: &str| {
        r.windows.connect_to(vec![crate::platform::NetConnection { id: net.into(), name: None, kind: ConnKind::WiFi, adapter: None, private: None, vpn: false }]);
        r.driver.input(PlaceInput::System(SystemEvent::NetworkChanged));
        r.driver.look();
    };
    let connected = |r: &mut Rig, on: bool| {
        r.app.set_sendspin_source_state(if on {
            SourceState::Connected { server: "Server".into(), streaming: false }
        } else {
            SourceState::Waiting
        });
        r.driver.look();
    };

    // Before it has ever connected, its row is there on any network.
    join(&mut r, "cafe");
    assert!(listed(&mut r));
    assert_eq!(network(&r), None);

    join(&mut r, HOME_NET);
    connected(&mut r, true);
    assert_eq!(network(&r), Some(NetId(HOME_NET.into())));

    // This PC moves and the connection hasn't ended yet: that says nothing
    // about the new network.
    join(&mut r, "cafe");
    assert!(listed(&mut r));
    assert_eq!(network(&r), Some(NetId(HOME_NET.into())));

    // The connection ends. Music Assistant isn't a choice here.
    connected(&mut r, false);
    assert!(!listed(&mut r));

    // At home it is one that isn't found.
    join(&mut r, HOME_NET);
    r.advance(place::numbers::AFTER_WAKE_MS + 1);
    assert_eq!(r.driver.scene().situation.speaker(&ma).unwrap().state, RowState::NotFound);

    // At the cafe it isn't a choice, and a switch asked for some other way
    // doesn't get ready without its server: nothing changes.
    join(&mut r, "cafe");
    assert!(!listed(&mut r));
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    assert_eq!(r.driver.situation().place_speaker(), None);
    assert!(!listed(&mut r));
    assert_eq!(network(&r), Some(NetId(HOME_NET.into())));

    // A Music Assistant that connects at the cafe belongs there from then
    // on. Picked there, it keeps its row after its server has left: it is
    // the place, and after that the speaker the app's device in Windows is
    // named after.
    connected(&mut r, true);
    assert_eq!(network(&r), Some(NetId("cafe".into())));
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    assert_eq!(r.driver.situation().place_speaker(), Some(&ma));
    connected(&mut r, false);
    assert!(listed(&mut r));
    r.send(Command::StayOnThisPc);
    r.settle();
    assert!(listed(&mut r));
    connected(&mut r, true);

    // The same server connecting again before its earlier connection has
    // ended arrives on the network this PC is on by then.
    join(&mut r, HOME_NET);
    assert_eq!(network(&r), Some(NetId("cafe".into())));
    connected(&mut r, true);
    assert_eq!(network(&r), Some(NetId(HOME_NET.into())));
    connected(&mut r, false);
    assert!(listed(&mut r));
    r.app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn music_assistant_without_its_server_is_not_switched_to_and_gives_the_sound_back() {
    use crate::model::situation::{Cause, PickWhy, Standing};
    use crate::sendspin::source::SourceState;
    let mut r = Rig::on(App::for_tests());
    r.app.set_sendspin_source_enabled(true).unwrap();
    let ma = SpeakerId::music_assistant();
    // Past the minute after the start, in which a switch waits for a server
    // that may be about to connect.
    r.advance(place::numbers::AFTER_WAKE_MS + 1);
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    let sit = r.driver.situation();
    assert_eq!(sit.place_speaker(), None, "nothing changed");
    assert_eq!(sit.pick_failed.map(|p| (p.speaker, p.why)), Some((ma.clone(), PickWhy::NotFound)));
    assert_eq!(r.app.session.lock().unwrap().as_ref().map(|s| s.stable_id()), None, "nothing was bound");

    // Its server connects: the switch gets ready, and it says that Music
    // Assistant hasn't started this PC's sound.
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
    r.driver.look();
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.driver.look();
    let sit = r.driver.situation();
    assert_eq!(sit.place_speaker(), Some(&ma));
    assert!(sit.standing.contains(&Standing::MusicAssistantNotStarted), "{:?}", sit.standing);

    // Its server leaves while sound plays: the tries wait for it, then the
    // sound goes on from this PC, with the note that says so.
    r.app.set_sendspin_source_state(SourceState::Waiting);
    r.driver.look();
    for _ in 0..12 {
        r.advance(1_000);
        while let Ok(input) = r.rx.try_recv() {
            r.driver.input(input);
        }
    }
    r.settle();
    let sit = r.driver.situation();
    assert_eq!(sit.place_speaker(), None, "{sit:?}");
    assert!(matches!(sit.note.as_ref().map(|n| &n.cause), Some(Cause::StoppedResponding { speaker, .. }) if *speaker == ma), "{:?}", sit.note);
    assert!(!sit.standing.contains(&Standing::MusicAssistantNotConnected));

    // Its server is back: the note offers the switch, and nothing moves by itself.
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
    r.driver.look();
    for _ in 0..3 {
        r.advance(1_000);
        r.settle();
    }
    let sit = r.driver.situation();
    assert!(sit.note.as_ref().is_some_and(|n| n.available_again), "{:?}", sit.note);
    assert_eq!(sit.place_speaker(), None);
    r.app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn the_other_choice_sends_the_sound_to_music_assistant_before_its_server_connects() {
    use crate::model::situation::Standing;
    use crate::sendspin::source::SourceState;
    let mut r = Rig::on(App::for_tests());
    r.driver.core.without_server(place::numbers::WithoutServer::Waits);
    r.app.set_sendspin_source_enabled(true).unwrap();
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    r.windows.app_plays("Music", OURS, Some(0.5));
    for _ in 0..62 {
        r.advance(1_000);
    }
    let about = |r: &mut Rig| {
        let s = r.driver.scene().situation;
        (s.standing.contains(&Standing::MusicAssistantNotConnected), s.standing.contains(&Standing::MusicAssistantNotStarted))
    };
    assert_eq!(about(&mut r), (true, false));
    assert_eq!(r.driver.scene().situation.speaker(&SpeakerId::music_assistant()).unwrap().state, RowState::NotFound);
    // Its server connects and hasn't started this PC's sound yet.
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
    r.driver.look();
    assert_eq!(about(&mut r), (false, true));
    r.app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: true });
    r.driver.look();
    assert_eq!(about(&mut r), (false, false));
    r.send(Command::StayOnThisPc);
    r.settle();
    r.app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn music_assistant_picked_before_a_server_connects_has_no_network() {
    let mut r = Rig::on(App::for_tests());
    r.driver.core.without_server(place::numbers::WithoutServer::Waits);
    r.app.set_sendspin_source_enabled(true).unwrap();
    r.send(Command::Switch { place: Place::MusicAssistant, way: None });
    r.settle();
    r.send(Command::StayOnThisPc);
    r.settle();
    let network = {
        let cfg = r.app.user_config.lock().unwrap();
        cfg.speaker_settings.get(crate::sendspin_app::MA_OUTPUT_ID).and_then(|s| s.network.clone())
    };
    assert_eq!(network, None);
    r.app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn windows_outputs_and_networks_follow_the_observation() {
    use crate::model::facts::NetworkSeen;
    use crate::platform::fake::HOME_ADAPTER;
    let mut r = Rig::on(App::for_tests());
    r.windows.set_output_on(HEADPHONES, true);
    let scene = r.driver.scene();
    assert_eq!(
        scene
            .outputs
            .iter()
            .map(|o| o.id.clone())
            .collect::<Vec<_>>(),
        [output(SPEAKERS), output(HEADPHONES)]
    );
    // Each network comes with its name, its adapter and what Windows
    // treats it as, for the pages that say where the app looks.
    assert_eq!(
        scene.networks,
        [NetworkSeen { adapter: Some(HOME_ADAPTER.into()), name: Some("Home".into()), private: Some(true), kind: ConnKind::WiFi, vpn: false }]
    );
    let conn = |id: &str, kind| crate::platform::NetConnection {
        id: id.into(),
        name: None,
        kind,
        adapter: None,
        private: None,
        vpn: false,
    };
    r.windows.connect_to(vec![
        conn("wire", ConnKind::Wired),
        conn("vpn", ConnKind::Other),
    ]);
    assert_eq!(r.driver.scene().networks.iter().map(|n| n.kind).collect::<Vec<_>>(), [ConnKind::Wired, ConnKind::Other]);
    let mut cafe = conn("cafe", ConnKind::WiFi);
    cafe.name = Some("Cafe".into());
    cafe.adapter = Some("ad-1".into());
    cafe.private = Some(false);
    r.windows.connect_to(vec![cafe]);
    assert_eq!(
        r.driver.scene().networks,
        [NetworkSeen { adapter: Some("ad-1".into()), name: Some("Cafe".into()), private: Some(false), kind: ConnKind::WiFi, vpn: false }]
    );
}

#[test]
fn the_notice_line_follows_the_app_and_its_links_and_x_reach_it() {
    use crate::model::command::NoticeKind;
    use crate::model::Open;
    let mut r = Rig::on(App::for_tests());
    assert_eq!(r.driver.scene().notices, crate::model::facts::NoticeFacts::default());
    // Advanced settings have no panel notice.
    r.app.user_config.lock().unwrap().delay_at_once = true;
    assert_eq!(r.driver.scene().notices, crate::model::facts::NoticeFacts::default());
    // After an update, until the line is closed or its notes opened (no
    // window opens them here).
    for cmd in [Command::DismissNotice(NoticeKind::Updated), Command::Open(Open::WhatsNew)] {
        r.app.user_config.lock().unwrap().last_version_seen = Some("0.0.1".into());
        assert_eq!(r.driver.scene().notices.updated_to.as_deref(), Some(crate::display_version()));
        let _ = r.driver.command(Surface::Panel, &cmd);
        assert_eq!(r.driver.scene().notices.updated_to, None, "{cmd:?}");
    }
    // An older version than the one seen isn't an update.
    r.app.user_config.lock().unwrap().last_version_seen = Some("999.0.0".into());
    assert_eq!(r.driver.scene().notices.updated_to, None);
    assert!(!r.driver.scene().notices.donation_due);
    r.app.user_config.lock().unwrap().donation_prompt_hidden_until = Some(0);
    r.send(Command::DonationShown);
    assert!(r.driver.scene().notices.donation_due);
    r.send(Command::PanelShown(false));
    assert!(!r.driver.scene().notices.donation_due);
    let until = r.app.user_config.lock().unwrap().donation_prompt_hidden_until.unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(until.abs_diff(now + 30 * 86400) < 60);
    r.send(Command::DismissNotice(NoticeKind::Donation));
    r.app.user_config.lock().unwrap().donation_prompt_hidden_until = Some(0);
    assert!(!r.driver.scene().notices.donation_due);
    // A dev build offers no newer version.
    assert_eq!(r.driver.scene().notices.update, None);
}

#[test]
fn level_and_delay_progress_belong_to_the_place() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = UserConfig::in_memory();
    cfg.speaker_settings.insert(
        DEN.into(),
        SpeakerSettings {
            volume_limit: Some(60),
            ..Default::default()
        },
    );
    let mut r = Rig::new(&fake, cfg);
    assert!(r.app.user_config.lock().unwrap().donation_prompt_hidden_until.is_none());
    r.playing();
    // Playing counts from the first audio the speaker has fetched.
    assert!(r.app.user_config.lock().unwrap().donation_prompt_hidden_until.is_none());
    if let Some(crate::app::ActiveSession::Upnp(room)) = r.app.session.lock().unwrap().as_ref() {
        room.samples.delivered();
    }
    r.driver.look();
    let due = r.app.user_config.lock().unwrap().donation_prompt_hidden_until.unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(due.abs_diff(now + 14 * 86400) < 60);
    r.app.vsync.window_changed(38);
    r.app.vsync.note_muted(true);
    r.app
        .change_delay(Some(DEN), crate::delay::Request::Remove(75))
        .unwrap();
    let s = r.driver.scene();
    assert_eq!(s.volume.pc, Some(Level::at(40)));
    assert_eq!(
        s.volume.place,
        Some(Level {
            value: 38,
            muted: true,
            limit: Some(60)
        })
    );
    assert_eq!(s.progress, Progress::Live { to_go_ms: -75 });
    r.send(Command::StayOnThisPc);
    assert_eq!(r.driver.scene().progress, Progress::Settled);
    assert_eq!(r.driver.scene().volume.place, None);
    r.settle();
}

#[test]
fn discovery_search_times_out_then_clears_on_a_find() {
    let found = DiscoveryState::new();
    let mut r = Rig::on(App::with_settings(
        App::test_config(),
        UserConfig::in_memory(),
        Some(found.clone()),
        None,
    ));
    assert_eq!(r.driver.scene().search.phase, SearchPhase::Looking);
    let app = r.driver.app.clone();
    app.search_status.lock().unwrap().started -= Duration::from_secs(11);
    assert_eq!(r.driver.scene().search.phase, SearchPhase::NoneFound);
    let old = app.search_status.lock().unwrap().started;
    r.windows.connect_to(vec![crate::platform::NetConnection { id: "other-home".into(), name: Some("Other Wi-Fi".into()),
        kind: ConnKind::WiFi, adapter: None, private: None, vpn: false }]);
    r.driver.look();
    app.search_failed(old, "old search".into());
    assert_eq!(r.driver.scene().search.phase, SearchPhase::Looking);
    app.search_status.lock().unwrap().started -= Duration::from_secs(11);
    assert_eq!(r.driver.scene().search.phase, SearchPhase::NoneFound);
    let fake = FakeRenderer::start(answer);
    found.replace(vec![crate::ssdp::fetch_and_parse_device(
        &fake.url("/description.xml"),
        WAIT,
        ServiceUrls::AsGiven,
    )
    .unwrap()]);
    r.advance(1000);
    assert_eq!(r.driver.scene().search, Default::default());
}

#[test]
fn search_again_restarts_the_wait_and_search_all_networks_releases_the_saved_adapter() {
    let mut r = Rig::on(App::with_settings(App::test_config(), UserConfig::in_memory(), Some(DiscoveryState::new()), None));
    let app = r.driver.app.clone();
    app.search_status.lock().unwrap().started -= Duration::from_secs(11);
    assert_eq!(r.driver.scene().search.phase, SearchPhase::NoneFound);
    r.send(Command::SearchAgain);
    assert_eq!(r.driver.scene().search.phase, SearchPhase::Looking);
    app.user_config.lock().unwrap().discovery_adapter = Some(crate::discovery_net::SavedAdapter { key: "wifi".into(), name: "Wi-Fi".into() });
    r.send(Command::SearchAllNetworks);
    assert!(app.user_config.lock().unwrap().discovery_adapter.is_none());
}

#[test]
fn first_run_without_speaker_search_starts_with_search_off() {
    let mut r = Rig::on(App::for_tests());
    let scene = r.driver.scene();
    assert!(scene.speakers.is_empty() && scene.situation.first_run.is_some());
    assert_eq!(scene.search.phase, SearchPhase::Off);
}

#[test]
fn disabled_output_uses_visibility_and_recovers_without_repair() {
    use crate::model::scene::RepairNow;
    let mut r = Rig::on(App::for_tests());
    r.windows.set_output_on(OURS, false);
    r.driver.look();
    assert_eq!(r.driver.scene().repair, RepairNow::TurnedOff);
    r.send(Command::RepairOutput);
    r.windows.set_protected_install(false);
    assert_eq!(r.driver.scene().repair, RepairNow::TurnedOff);
    r.windows.refuse_turn_on(true);
    r.send(Command::TurnOnOutput);
    r.settle();
    assert_eq!(r.driver.scene().repair, RepairNow::TurnOnFailed);
    assert_eq!(r.windows.recovery_calls(), (1, 0));

    r.windows.set_our_output_present(false);
    r.driver.look();
    assert_eq!(r.driver.scene().repair, RepairNow::Unavailable);
    r.windows.set_our_output_present(true);
    r.windows.refuse_turn_on(false);
    r.driver.look();
    r.send(Command::TurnOnOutput);
    r.driver.look();
    let scene = r.driver.scene();
    assert!(!scene.situation.standing.contains(&Standing::OutputMissing));
    assert_eq!(scene.repair, RepairNow::Worked);
    assert_eq!(r.windows.recovery_calls(), (2, 0));
}

#[test]
fn per_app_repair_returns_multimedia_when_windows_refuses_console() {
    use crate::platform::{Outputs, RepairExit, PLAYBACK_ROLES};
    let mut r = Rig::on(App::for_tests());
    r.app.user_config.lock().unwrap().only_some_apps = true;
    r.windows.set_our_output_present(false);
    r.windows.set_repair_exit(RepairExit::Success);
    r.send(Command::RepairOutput);
    r.settle();

    r.windows.set_our_output_present(true);
    r.windows.set_default(&output(OURS), PLAYBACK_ROLES).unwrap();
    r.windows.refuse_role(Some(Role::Console));
    let before = r.windows.switches().len();
    r.driver.look();
    assert_eq!(r.default(), output(OURS));
    assert_eq!(r.windows.default_for(Role::Multimedia), Some(output(SPEAKERS)));
    assert_eq!(r.windows.switches()[before..], [
        (output(SPEAKERS), vec![Role::Console]),
        (output(SPEAKERS), vec![Role::Multimedia]),
    ]);
}

#[test]
fn repair_needs_a_protected_install_and_a_window_and_follows_the_output() {
    use crate::model::scene::RepairNow;
    use crate::platform::RepairExit;
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.set_our_output_present(false);
    r.driver.look();
    assert_eq!(r.driver.situation().speaker(&id()).unwrap().state, RowState::RepairFirst);
    for from in [Surface::Phone, Surface::Api, Surface::CommandLine] {
        assert_eq!(r.driver.command(from, &Command::RepairOutput), Err(Refusal::WindowOnly));
    }
    r.send(Command::TurnOnOutput);
    assert_eq!(r.windows.recovery_calls(), (0, 0));

    r.windows.set_protected_install(false);
    assert_eq!(r.driver.scene().repair, RepairNow::Unavailable);
    r.send(Command::RepairOutput);
    r.settle();
    assert_eq!(r.windows.recovery_calls(), (0, 0));
    r.windows.set_protected_install(true);
    r.windows.set_output_on(HEADPHONES, true);
    r.windows.choose_in_windows(HEADPHONES);
    r.driver.look();
    r.advance(2_000);
    let switches = r.windows.switches();

    r.windows.set_repair_exit(RepairExit::Cancelled);
    r.send(Command::RepairOutput);
    r.send(Command::RepairOutput);
    r.settle();
    assert_eq!(r.driver.scene().repair, RepairNow::NotApproved);
    assert_eq!(r.windows.recovery_calls(), (0, 1));

    r.windows.set_repair_exit(RepairExit::Failed);
    r.send(Command::RepairOutput);
    r.settle();
    assert_eq!(r.driver.scene().repair, RepairNow::DidntWork);

    r.windows.set_repair_exit(RepairExit::Success);
    r.send(Command::RepairOutput);
    assert_eq!(r.driver.scene().repair, RepairNow::NotAsked);
    let approved = r.rx.recv_timeout(WAIT).unwrap();
    assert!(matches!(approved, PlaceInput::Event(Event::RepairApproved(_))));
    r.driver.input(approved);
    assert_eq!(r.driver.scene().repair, RepairNow::Running);
    r.send(Command::RepairOutput);
    r.advance(119_000);
    assert_eq!(r.driver.scene().repair, RepairNow::Running);
    r.advance(1_001);
    assert_eq!(r.driver.scene().repair, RepairNow::DidntWork);
    assert_eq!(r.windows.switches(), switches);
    assert_eq!(r.windows.recovery_calls(), (0, 3));
    let late_exit = r.rx.recv_timeout(WAIT).unwrap();

    r.windows.set_repair_exit(RepairExit::Failed);
    r.send(Command::RepairOutput);
    r.driver.input(late_exit);
    r.windows.set_output_on(OURS, false);
    r.windows.set_our_output_present(true);
    r.settle();
    assert_eq!(r.driver.scene().repair, RepairNow::TurnedOff);
    r.send(Command::TurnOnOutput);
    r.driver.look();
    assert_eq!(r.driver.scene().repair, RepairNow::Worked);
    assert_ne!(r.driver.situation().speaker(&id()).unwrap().state, RowState::RepairFirst);
    r.advance(60_000);
    assert_eq!(r.driver.scene().repair, RepairNow::Worked);
    r.pick();
    assert_eq!(r.driver.scene().repair, RepairNow::NotAsked);
    r.settle();
    assert_eq!(r.windows.recovery_calls(), (1, 4));
}
