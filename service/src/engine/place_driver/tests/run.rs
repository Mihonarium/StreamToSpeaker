use super::*;
use crate::engine::place_driver::run::{spawn, Outlet};
use crate::model::command::{NoticeKind, Open};
use crate::model::view::View;
use crate::platform::fake::MONITOR;

struct Running {
    windows: Arc<FakePlatform>,
    input: Sender<PlaceInput>,
    thread: JoinHandle<()>,
    views: Receiver<Arc<View>>,
    levels: Receiver<f32>,
    current: Arc<Mutex<Option<Arc<View>>>>,
}

impl Running {
    fn on(app: Arc<App>) -> Self {
        let windows = FakePlatform::new();
        let (views_tx, views) = unbounded();
        let (meter, levels) = unbounded();
        let current = Arc::new(Mutex::new(None));
        let published = current.clone();
        let out = Outlet {
            publish: Box::new(move |v| {
                let v = Arc::new(v);
                *published.lock().unwrap() = Some(v.clone());
                let _ = views_tx.send(v.clone());
                v
            }),
            level: Box::new(move |peak| {
                let _ = meter.send(peak);
            }),
        };
        let (input, thread) = spawn(
            app,
            windows.platform(),
            Arc::new(Mutex::new(None)),
            StartKind::Normal,
            out,
        )
        .unwrap();
        Self {
            windows,
            input,
            thread,
            views,
            levels,
            current,
        }
    }

    fn command(&self, cmd: Command) -> (Result<Effect, Refusal>, Arc<View>) {
        let current = self.current.clone();
        let (sent, answer) = bounded(1);
        self.input
            .send(PlaceInput::Command(
                Surface::Panel,
                cmd,
                Some(Box::new(move |result, view| {
                    assert!(Arc::ptr_eq(
                        current.lock().unwrap().as_ref().unwrap(),
                        &view
                    ));
                    sent.send((result, view)).unwrap();
                })),
            ))
            .unwrap();
        answer.recv_timeout(WAIT).unwrap()
    }

    fn wait_view(&self, matches: impl Fn(&View) -> bool) -> Arc<View> {
        let end = Instant::now() + WAIT;
        loop {
            let view = self.views.recv_deadline(end).unwrap();
            if matches(&view) {
                return view;
            }
        }
    }

    fn finish(self, stop: bool) {
        if stop {
            self.input.send(PlaceInput::Stop).unwrap();
        } else {
            drop(self.input);
        }
        let end = Instant::now() + WAIT;
        while !self.thread.is_finished() {
            assert!(Instant::now() < end, "loop didn't stop");
            std::thread::sleep(Duration::from_millis(2));
        }
        self.thread.join().unwrap();
        assert!(self.windows.passing_to().is_none());
    }
}

#[test]
fn only_changed_views_publish_and_commands_answer_with_the_current_arc() {
    let app = App::for_tests();
    app.user_config.lock().unwrap().last_version_seen = Some("0.0.1".into());
    let r = Running::on(app);
    let v = r.views.recv_timeout(WAIT).unwrap();
    assert_eq!(v.version, 1);
    assert!(v.scene.notices.updated_to.is_some());
    assert!(v.scene.apps_on_ours.is_none());
    // The first session poll distinguishes "no apps" from "not checked yet".
    let mut polled = (*v).clone();
    polled.version += 1;
    polled.scene.apps_on_ours = Some(Vec::new());
    assert_eq!(*r.views.recv_timeout(WAIT).unwrap(), polled);
    for _ in 0..4 {
        assert_eq!(r.levels.recv_timeout(WAIT).unwrap(), 0.0);
    }
    assert!(r.views.is_empty());
    r.windows.set_output_on(MONITOR, true);
    let next = r.views.recv_timeout(WAIT).unwrap();
    assert_eq!(next.version, polled.version + 1);
    assert!(next.scene.outputs.iter().any(|o| o.id == output(MONITOR)));
    let (result, reset) = r.command(Command::DismissNotice(NoticeKind::Updated));
    assert_eq!(result, Ok(Effect::Done));
    assert!(reset.scene.notices.updated_to.is_none());
    assert_eq!(reset.version, next.version + 1);
    assert!(Arc::ptr_eq(&reset, &r.views.recv_timeout(WAIT).unwrap()));
    assert!(Arc::ptr_eq(
        &reset,
        &r.command(Command::DismissNotice(NoticeKind::Updated)).1
    ));
    assert_eq!(
        r.command(Command::Open(Open::SoundSettings)).0,
        Err(Refusal::WindowOnly)
    );
    assert!(r.views.is_empty());
    r.finish(true);
}

#[test]
fn names_and_handback_follow_only_changes_of_their_inputs() {
    let app = App::for_tests();
    let r = Running::on(app.clone());
    r.wait_view(|_| true);
    assert_eq!(r.windows.names(), ["Stream To Speaker"]);
    assert_eq!(
        r.windows.handback(),
        Some(crate::platform::HandbackPlan {
            original: Default::default(),
            our_output: Some(output(OURS)),
            playback: Some(output(SPEAKERS)), calls: Some(output(SPEAKERS)), name: "Stream To Speaker (not running)".into()
        })
    );
    assert_eq!(r.windows.preparations(), 1);
    r.windows.set_our_output_present(false);
    r.wait_view(|v| v.device_name.is_none());
    assert_eq!(r.windows.handback().unwrap().our_output, None);
    assert_eq!(r.windows.names(), ["Stream To Speaker"]);
    r.windows.set_our_output_present(true);
    r.wait_view(|v| v.device_name.is_some());
    assert_eq!(
        r.windows.names(),
        ["Stream To Speaker", "Stream To Speaker"]
    );
    assert_eq!(r.windows.preparations(), 3);
    r.command(Command::SwitchOutput(output(HEADPHONES)))
        .0
        .unwrap();
    assert_eq!(
        r.windows.handback(),
        Some(crate::platform::HandbackPlan {
            original: Default::default(),
            our_output: Some(output(OURS)),
            playback: Some(output(HEADPHONES)), calls: Some(output(HEADPHONES)), name: "Stream To Speaker (not running)".into()
        })
    );
    // A command that changes none of their inputs prepares nothing.
    r.command(Command::DismissNotice(NoticeKind::Updated)).0.unwrap();
    assert_eq!(r.windows.preparations(), 4);
    app.user_config.lock().unwrap().only_some_apps = true;
    r.wait_view(|v| v.scene.situation.only_some_apps);
    let plan = r.windows.handback().unwrap();
    assert_eq!(plan.playback, Some(output(HEADPHONES)));
    assert_eq!(plan.calls, Some(output(HEADPHONES)));
    use crate::platform::{Handback, Outputs};
    r.windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    r.windows.hand_back_now();
    assert_eq!(r.windows.calls_output(), Some(output(HEADPHONES)));
    r.finish(true);
}

#[test]
fn the_level_meter_shows_only_sound_that_reaches_the_place() {
    use crate::engine::place_driver::run::sends_to_place;
    use crate::model::samples;
    let kitchen = samples::kitchen();
    let playing = samples::named("kitchen-playing").situation;
    assert!(sends_to_place(&playing, Some(&kitchen)));
    // Connected to another speaker than the place, or to none.
    assert!(!sends_to_place(&playing, Some(&id())));
    assert!(!sends_to_place(&playing, None));
    // Still connecting to it.
    assert!(!sends_to_place(&samples::named("kitchen-connecting").situation, Some(&kitchen)));
    // Music Assistant is the place and no server is connected: nothing of
    // this PC's sound is heard, so the meter stays still.
    let ma = SpeakerId::music_assistant();
    let mut sit = samples::named("music-assistant-not-connected").situation;
    assert!(sit.standing.contains(&Standing::MusicAssistantNotConnected));
    assert!(!sends_to_place(&sit, Some(&ma)));
    // Its server connected and hasn't started this PC's sound.
    sit.standing = vec![Standing::MusicAssistantNotStarted];
    assert!(!sends_to_place(&sit, Some(&ma)));
    // It started the sound.
    sit.standing.clear();
    assert!(sends_to_place(&sit, Some(&ma)));
}

fn receive_pcm(app: &App) {
    use std::io::{Read, Write};
    let mut socket = std::net::TcpStream::connect(app.config.bind).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(socket, "GET {} HTTP/1.0\r\n\r\n", crate::stream_profile::StreamProfile::Legacy.path()).unwrap();
    let end = Instant::now() + WAIT;
    while !app.hub.has_listener_from(&[app.config.bind.ip()]) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    let pcm = 12345i16.to_le_bytes().repeat(882);
    app.hub.publish(crate::http_server::PcmFrame(Arc::new(pcm.clone())));
    let mut bytes = Vec::new();
    while !bytes.ends_with(&pcm) {
        let mut buf = [0; 4096];
        let n = socket.read(&mut buf).unwrap();
        assert!(n > 0 && Instant::now() < end);
        bytes.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn the_level_and_last_played_follow_the_speaker_that_became_the_place() {
    let fake = FakeRenderer::start(answer);
    let host = TestApp::with_speaker(&fake, UserConfig::in_memory());
    let r = Running::on(host.app.clone());
    r.wait_view(|_| true);
    assert_eq!(r.levels.recv_timeout(WAIT).unwrap(), 0.0);
    assert_eq!(host.app.speaker_settings(DEN).last_played, None);
    r.command(Command::Switch {
        place: Place::Speaker(id()),
        way: None,
    })
    .0
    .unwrap();
    r.wait_view(|v| v.scene.situation.place_speaker() == Some(&id()));
    assert_eq!(host.app.speaker_settings(DEN).last_played, None);
    receive_pcm(&host.app);
    let v = r.wait_view(|v| v.scene.speakers[0].last_used.is_some());
    let stamp = host.app.speaker_settings(DEN).last_played.unwrap();
    assert_eq!(v.scene.speakers[0].last_used, Some(stamp));
    assert_eq!(
        r.windows.names(),
        ["Stream To Speaker", "Den (Stream To Speaker)"]
    );
    for (sample, expected) in [(0.7, 0.7), (0.02, 0.05)] {
        r.windows.app_plays("Music", OURS, Some(sample));
        let deadline = Instant::now() + WAIT;
        while r.levels.recv_deadline(deadline).unwrap() != expected {}
    }
    r.command(Command::Quit).0.unwrap();
    assert_eq!(host.app.speaker_settings(DEN).last_played, Some(stamp));
    r.finish(true);
}

#[test]
fn a_silent_renderer_does_not_hold_open_cancel_or_quit() {
    use crate::model::Port;
    for from in [Surface::Tray, Surface::Panel] {
        for leave in [Command::CancelSwitch, Command::Quit] {
            let (fake, reached, resume) = held_renderer("Play");
            let host = TestApp::with_speaker(&fake, UserConfig::in_memory());
            let engine = crate::engine::Engine::start(host.app.clone(), FakePlatform::new().platform()).unwrap();
            let (opened, pages) = unbounded();
            engine.on_open(Box::new(move |page| { opened.send(page).unwrap(); }));
            let pick = Command::Switch { place: Place::Speaker(id()), way: None };
            engine.send(from, pick.clone());
            reached.recv_timeout(WAIT).unwrap();
            engine.send(from, Command::Open(Open::Panel));
            assert_eq!(pages.recv_timeout(Duration::from_secs(1)), Ok(Open::Panel));
            let outcome = engine.send(from, leave.clone()).wait(Duration::from_secs(1)).expect("waiting for Play held the command queue");
            outcome.result.unwrap();
            assert!(outcome.snapshot.scene.situation.picking.is_none());
            resume.send(()).unwrap();
            if leave == Command::CancelSwitch {
                engine.send(from, pick);
                let until = Instant::now() + WAIT;
                while engine.snapshot().scene.situation.place_speaker() != Some(&id()) {
                    assert!(Instant::now() < until, "the next pick did not play");
                    std::thread::sleep(Duration::from_millis(5));
                }
                engine.quit();
            }
        }
    }
}

#[test]
fn a_successful_script_selection_has_already_published_the_new_volume_target() {
    use crate::model::Port;
    // A speaker that says what its level is: one that doesn't has no volume control to show.
    let (fake, playing, finish_play) = held_renderer_with_level("Play");
    let host = TestApp::with_speaker(&fake, UserConfig::in_memory());
    let engine = crate::engine::Engine::start(host.app.clone(), FakePlatform::new().platform()).unwrap();
    let remote = crate::remote::for_app(host.app.clone());
    let (sent, received) = bounded(1);
    let client = std::thread::spawn(move || {
        let selected = remote.select(DEN, false);
        let place = remote.status().unwrap().place;
        sent.send((selected, place)).unwrap();
    });
    playing.recv_timeout(WAIT).unwrap();
    // Hold the engine in its current turn while the renderer finishes Play.
    let (entered, in_opener) = bounded(1);
    let (resume, paused) = bounded(1);
    engine.on_open(Box::new(move |_| {
        entered.send(()).unwrap();
        paused.recv_timeout(WAIT).unwrap();
    }));
    engine.send(Surface::Panel, Command::Open(Open::Panel));
    in_opener.recv_timeout(WAIT).unwrap();
    finish_play.send(()).unwrap();
    let early = received.recv_timeout(Duration::from_secs(1)).ok();
    resume.send(()).unwrap();
    let (selected, place) = early.unwrap_or_else(|| received.recv_timeout(WAIT).unwrap());
    client.join().unwrap();
    engine.quit();
    selected.unwrap();
    assert_eq!(place.id, DEN, "status immediately after successful selection: {}", place.name);
    assert!(place.volume.is_some_and(|v| v.enabled && v.owner == DEN));
}

/// The rule behind the test above, where the status is slowest to follow:
/// the speaker is the place, and its answer about its level isn't in yet.
/// The selecting client is answered once the status has the volume control.
#[test]
fn a_selection_succeeds_once_the_status_has_the_speakers_volume_control() {
    let (fake, asked_for_level, give_level) = held_renderer_with_level("GetVolume");
    let host = TestApp::with_speaker(&fake, UserConfig::in_memory());
    let engine = crate::engine::Engine::start(host.app.clone(), FakePlatform::new().platform()).unwrap();
    let remote = crate::remote::for_app(host.app.clone());
    let (sent, received) = bounded(1);
    let selecting = remote.clone();
    let client = std::thread::spawn(move || {
        let selected = selecting.select(DEN, false);
        sent.send((selected, selecting.status().unwrap().place)).unwrap();
    });
    asked_for_level.recv_timeout(WAIT).unwrap();
    // The connection gets ready, and the status follows: Den, with no volume control yet.
    let until = Instant::now() + WAIT;
    loop {
        let place = remote.status().unwrap().place;
        if place.id == DEN && host.app.engine_view().is_some_and(|v| v.scene.connection != 0) {
            assert!(place.volume.is_none(), "the level isn't known yet");
            break;
        }
        assert!(Instant::now() < until, "Den never became the place");
        std::thread::sleep(Duration::from_millis(5));
    }
    // More than one of the engine's own turns later, the client still waits.
    assert!(received.recv_timeout(Duration::from_millis(600)).is_err(), "answered before a volume command could be taken");
    give_level.send(()).unwrap();
    let (selected, place) = received.recv_timeout(WAIT).unwrap();
    client.join().unwrap();
    engine.quit();
    selected.unwrap();
    assert_eq!(place.id, DEN);
    let volume = place.volume.unwrap();
    assert!(volume.enabled && volume.owner == DEN && volume.level == 32, "{volume:?}");
}

#[test]
fn the_selecting_client_gets_the_named_reason_for_an_unreachable_speaker() {
    let app = App::for_tests();
    // A speaker saved by address is still listed when its description server goes away.
    let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let speaker = app.add_manual_speaker(crate::manual_speakers::ManualKind::Upnp, "Kitchen",
        &format!("http://{address}/description.xml"), "").unwrap();
    let engine = crate::engine::Engine::start(app.clone(), FakePlatform::new().platform()).unwrap();
    let remote = crate::remote::for_app(app);
    let refusal = remote.select(&speaker, false).unwrap_err().into_text();
    let until = Instant::now() + WAIT;
    let reason = loop {
        if let Some(title) = remote.status().unwrap().message.and_then(|m| m.title) {
            if title.contains("Kitchen") { break title; }
        }
        assert!(Instant::now() < until, "the failure never appeared in status");
        std::thread::sleep(Duration::from_millis(5));
    };
    engine.quit();
    assert!(refusal.contains("Kitchen") && ["reach", "respond", "answer", "network", "switched on"]
        .iter().any(|word| refusal.contains(word)), "status says {reason:?}, selection says {refusal:?}");
}

#[test]
fn a_second_pick_answers_with_the_connection_it_joined() {
    for from in [Surface::CommandLine, Surface::Api] {
        let (fake, reached, go) = held_renderer("Play");
        let host = TestApp::with_speaker(&fake, UserConfig::in_memory());
        let r = Running::on(host.app.clone());
        let (first, view) = r.command(Command::Switch { place: Place::Speaker(id()), way: None });
        first.unwrap();
        assert_eq!(view.scene.situation.picking.as_ref().unwrap().speaker, id());
        reached.recv_timeout(WAIT).unwrap();

        // Release Play once the second pick has been handled, while its view
        // still shows the first pick connecting.
        let input = r.input.clone();
        host.app.set_command_sink(Box::new(move |from, cmd| {
            let (reply, ticket) = crate::model::command::ticket();
            let go = go.clone();
            input.send(PlaceInput::Command(from, cmd, Some(Box::new(move |result, snapshot| {
                assert_eq!(snapshot.scene.situation.picking.as_ref().unwrap().speaker, id());
                reply.send(crate::model::Outcome { result, snapshot });
                go.send(()).unwrap();
            })))).unwrap();
            ticket
        }));
        assert_eq!(host.app.select_speaker_from(from, DEN), Ok(()));
        assert_eq!(fake.soap_actions().iter().filter(|a| *a == "Play").count(), 1);
        r.wait_view(|v| v.scene.situation.place_speaker() == Some(&id()));
        r.command(Command::Quit).0.unwrap();
        r.finish(true);
    }
}

#[test]
fn dropping_the_last_caller_joins_even_with_windows_subscribed() {
    let r = Running::on(App::for_tests());
    r.wait_view(|_| true);
    let end = Instant::now() + WAIT;
    while r.windows.passing_to().is_none() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(2));
    }
    r.finish(false);
}

#[test]
fn levels_set_outside_the_panel_settle_and_song_titles_follow_other_sound() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    receive_pcm(&r.app);
    // The stream server notes a delivery just after it wrote the sound, so
    // the reader can have the sound first.
    let end = Instant::now() + WAIT;
    let played = loop {
        r.driver.look();
        if let Some(played) = r.app.speaker_settings(DEN).last_played {
            break played;
        }
        assert!(Instant::now() < end, "the sound that reached the speaker was never noted");
        std::thread::sleep(Duration::from_millis(2));
    };
    r.app.vsync.window_changed(47);
    r.windows.app_plays("Music", OURS, None);
    let track = crate::now_playing::NowPlaying { title: "Song".into(), ..Default::default() };
    let spotify = crate::app::TitleSource {
        app: Some("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify".into()),
        playing: true,
        title: Some(track.clone()),
    };
    let title = || crate::app::title_to_send(std::slice::from_ref(&spotify), &r.app.sounding_apps.lock().unwrap());
    r.windows.app_plays(r"C:\Music\Spotify.exe", OURS, Some(0.5));
    r.windows.app_plays("Browser", SPEAKERS, Some(0.6));
    r.driver.look();
    assert_eq!(title(), Some(track.clone()));
    r.windows.app_plays(r"C:\Music\TIDAL.exe", OURS, Some(0.5));
    r.driver.look();
    assert_eq!(title(), None);
    r.windows.app_plays(r"C:\Music\TIDAL.exe", OURS, None);
    r.windows.app_plays("Browser", OURS, Some(0.4));
    r.driver.look();
    assert_eq!(title(), None);
    r.advance(place::numbers::LEVEL_SAVED_AFTER_MS + 1);
    let saved = r.app.speaker_settings(DEN);
    assert_eq!(saved.level, Some(47));
    assert_eq!(saved.last_played, Some(played));
    assert_eq!(r.driver.core.kept().levels[&id()].level, 47);
    r.send(Command::StayOnThisPc);
    r.settle();
}

#[test]
fn an_app_on_another_output_is_named_as_windows_names_it() {
    use crate::model::situation::{Situation, Standing};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.windows.app_plays(r"C:\Apps\Browser.exe", SPEAKERS, Some(0.6));
    for _ in 0..20 {
        r.advance(250);
    }
    let named = |s: &Situation| {
        s.standing.iter().find_map(|s| match s {
            Standing::AppElsewhere { app, .. } => Some(app.clone()),
            _ => None,
        })
    };
    // The rules know the app by the name of its program's file; what
    // people read is the name Windows shows for it.
    let key = named(&r.driver.situation()).expect("the rules see the app on the other output");
    let shown = named(&r.driver.scene().situation).expect("the scene names it");
    assert_eq!(key, crate::platform::app_key(r"C:\Apps\Browser.exe"));
    assert_eq!(shown, r.windows.platform().sessions.sessions().iter().find(|s| s.key == key).unwrap().app);
    assert_ne!(shown, key);
    r.send(Command::StayOnThisPc);
    r.settle();
}

#[test]
fn window_commands_send_the_requested_page_to_the_opener() {
    let mut r = Rig::on(App::for_tests());
    let (opened, pages) = unbounded();
    *r.driver.opener.lock().unwrap() = Some(Box::new(move |_, page| opened.send(page).unwrap()));
    for page in [
        Open::Panel,
        Open::Settings,
        Open::SoundSettings,
        Open::Pair(id()),
        Open::SpeakerSettings(id()),
        Open::MusicAssistantHowTo,
    ] {
        r.send(Command::Open(page.clone()));
        assert_eq!(pages.recv_timeout(WAIT).unwrap(), page);
    }
    assert!(pages.is_empty());
}

#[test]
fn handback_uses_playback_when_the_call_device_leaves() {
    use crate::platform::{Handback, Outputs};
    let app = App::for_tests();
    let r = Running::on(app.clone());
    r.wait_view(|_| true);
    r.windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    app.user_config.lock().unwrap().calls_back = Some(output(HEADPHONES));
    // Any command: the answer comes after the driver has looked again.
    r.command(Command::DismissNotice(NoticeKind::Updated)).0.unwrap();
    let prepared = r.windows.handback().unwrap();
    assert_eq!(prepared.calls, Some(output(HEADPHONES)));
    r.windows.set_output_on(HEADPHONES, false);
    r.command(Command::DismissNotice(NoticeKind::Updated)).0.unwrap();
    assert_eq!(r.windows.handback().unwrap().calls, Some(output(SPEAKERS)));
    r.finish(true);
    // Unplugging after preparation leaves the old headset in the plan.
    let windows = FakePlatform::new();
    windows.set_output_on(HEADPHONES, false);
    windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    windows.prepare(&prepared);
    windows.refuse_switches(true);
    windows.hand_back_now();
    assert_eq!(windows.calls_output(), Some(output(OURS)));
    windows.refuse_switches(false);
    windows.hand_back_now();
    assert_eq!(windows.calls_output(), Some(output(SPEAKERS)));
}
