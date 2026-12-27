//! A stepped driver, Windows in memory and a speaker on loopback.

use crate::user_config::ListeningMode;
use super::*;
use crate::app::AppConfig;
use crate::fake_renderer::{renderer_description, FakeRenderer, Reply, AV_TRANSPORT};
use crate::model::facts::{Presence, SpeakerKind};
use crate::model::situation::{Cause, Doing, Spot, Standing, Situation};
use crate::model::state::Place;
use crate::platform::fake::{Asked, FakePlatform, Passed, HEADPHONES, HOME_NET, OURS, SPEAKERS};
use crate::platform::{PassThrough, PlayerStatus as Status, Role};
use crate::ssdp::{DiscoveryState, ServiceUrls};
use crate::user_config::UserConfig;
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};
use crossbeam_channel::{bounded, unbounded, Receiver};
use std::sync::atomic::{AtomicBool, AtomicU64};

const WAIT: Duration = Duration::from_secs(20);
const DEN: &str = "uuid:fake-den";

fn id() -> SpeakerId {
    SpeakerId::new(DEN)
}
/// Settings of a person who turned the delay's keyboard shortcuts on.
fn with_shortcuts() -> UserConfig {
    let mut cfg = UserConfig::in_memory();
    cfg.delay_shortcuts = true;
    cfg
}
fn output(s: &str) -> PcOutputId {
    PcOutputId::new(s)
}

struct Rig {
    app: Arc<App>,
    windows: Arc<FakePlatform>,
    driver: PlaceDriver,
    rx: Receiver<PlaceInput>,
    _host: TestApp,
}

struct TestApp {
    app: Arc<App>,
    server: Option<JoinHandle<()>>,
}

impl TestApp {
    fn with_speaker(fake: &FakeRenderer, cfg: UserConfig) -> Self {
        let found = DiscoveryState::new();
        let r = crate::ssdp::fetch_and_parse_device(&fake.url("/description.xml"), WAIT, ServiceUrls::AsGiven).unwrap();
        assert_eq!(r.stable_id(), DEN);
        found.replace(vec![r]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap();
        let app = App::with_settings(AppConfig { bind, ..App::test_config() }, cfg, Some(found), None);
        let config = crate::http_server::HttpServerConfig::minimal(bind, app.hub.clone());
        let stopped = app.clone();
        let server = crate::http_server::serve_on(listener, config, move || stopped.is_shutting_down()).unwrap();
        Self { app, server: Some(server) }
    }
}

impl Rig {
    fn new(fake: &FakeRenderer, cfg: UserConfig) -> Self {
        let windows = FakePlatform::new();
        Self::with_host(TestApp::with_speaker(fake, cfg), windows.clone(), windows.platform())
    }

    fn on(app: Arc<App>) -> Self {
        let windows = FakePlatform::new();
        let platform = windows.platform();
        Self::with_platform(app, windows, platform)
    }

    fn with_platform(app: Arc<App>, windows: Arc<FakePlatform>, platform: Platform) -> Self {
        Self::with_host(TestApp { app, server: None }, windows, platform)
    }

    fn with_host(host: TestApp, windows: Arc<FakePlatform>, platform: Platform) -> Self {
        Self::start_host(host, windows, platform, StartKind::Normal)
    }

    fn start_host(host: TestApp, windows: Arc<FakePlatform>, platform: Platform, start: StartKind) -> Self {
        let app = host.app.clone();
        app.capture_tap.get_or_init(|| tap::Tap::with_frames(WIRE_SAMPLE_RATE as usize / 2));
        windows.set_output_on(HEADPHONES, false);
        let mut driver = PlaceDriver::new(app.clone(), platform, Arc::new(Mutex::new(None)), Instant::now());
        let rx = driver.events.clone();
        driver.start(start);
        Self { _host: host, app, windows, driver, rx }
    }

    fn send(&mut self, cmd: Command) {
        self.driver.command(Surface::Panel, &cmd).unwrap();
    }

    fn pick(&mut self) {
        self.send(Command::Switch { place: Place::Speaker(id()), way: None });
    }

    fn default(&self) -> PcOutputId {
        self.windows.default_for(Role::Console).unwrap()
    }

    /// One first answer, followed by the end of this same connect.
    fn answered_connect(&mut self) -> PlaceInput {
        let PlaceInput::Answered(gen) = self.rx.recv_timeout(WAIT).unwrap() else { panic!("expected the first answer") };
        self.driver.input(PlaceInput::Answered(gen));
        let end = self.rx.recv_timeout(WAIT).unwrap();
        assert!(matches!(end, PlaceInput::Connected { gen: n, .. } if n == gen));
        end
    }

    /// Pump completions until the work they started has ended too.
    fn settle(&mut self) {
        let end = Instant::now() + WAIT;
        loop {
            while let Ok(input) = self.rx.try_recv() {
                self.driver.input(input);
            }
            if self.driver.threads.iter().all(|t| t.is_finished()) {
                for t in self.driver.threads.drain(..) {
                    t.join().unwrap();
                }
                if let Ok(input) = self.rx.try_recv() {
                    self.driver.input(input);
                    continue;
                }
                break;
            }
            assert!(Instant::now() < end, "worker didn't finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(worker) = &self.driver.pass {
            worker.settle(WAIT);
        }
    }

    fn advance(&mut self, ms: u64) {
        self.driver.skip(ms);
        self.driver.look();
    }

    fn playing(&mut self) {
        self.pick();
        self.settle();
        self.windows.app_plays("Music", OURS, Some(0.5));
        self.windows.player("Music", Some(Status::Playing));
        self.driver.look();
        assert_eq!(self.driver.situation().doing, Doing::Playing);
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.app.request_shutdown();
        // The fake speaker's event renewers live until its subscriptions end.
        let upnp = self.app.session.lock().is_ok_and(|s| matches!(s.as_ref(), Some(crate::app::ActiveSession::Upnp(_))));
        if upnp {
            if let Some(released) = self.app.release_number_then(None, false, Box::new(|| {}), None) {
                let _ = released.join();
            }
        }
        if let Some(server) = self.server.take() {
            let _ = std::net::TcpStream::connect_timeout(&self.app.config.bind, WAIT);
            let end = Instant::now() + WAIT;
            while !server.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            if server.is_finished() {
                let _ = server.join();
            } else if !std::thread::panicking() {
                panic!("the stream server didn't stop");
            }
        }
    }
}

fn answer(req: &crate::fake_renderer::Request) -> Reply {
    match req.soap_action() {
        Some("GetTransportInfo") => {
            Reply::soap_ok(AV_TRANSPORT, "GetTransportInfo", &[("CurrentTransportState", "STOPPED")])
        }
        Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
        None if req.method == "GET" => Reply::ok(&renderer_description("Den", &[])),
        None => {
            static SID: AtomicU64 = AtomicU64::new(0);
            let n = SID.fetch_add(1, Ordering::Relaxed);
            Reply::raw(format!(
                "HTTP/1.1 200 OK\r\nSID: uuid:place-{n}\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n"
            ))
        }
    }
}

/// A speaker with a volume control, at level 32, that holds its answer to
/// the first `action` until it is told to go on.
fn held_renderer_with_level(action: &'static str) -> (FakeRenderer, Receiver<()>, Sender<()>) {
    let (reached, rx) = bounded(1);
    let (go, resume) = bounded(1);
    let first = AtomicBool::new(true);
    let fake = FakeRenderer::start(move |req| {
        if req.soap_action() == Some(action) && first.swap(false, Ordering::SeqCst) {
            reached.send(()).unwrap();
            let _ = resume.recv_timeout(WAIT);
        }
        match req.soap_action() {
            Some("GetVolume") => Reply::soap_ok("urn:schemas-upnp-org:service:RenderingControl:1", "GetVolume", &[("CurrentVolume", "32")]),
            _ => answer(req),
        }
    });
    (fake, rx, go)
}

fn held_renderer(action: &'static str) -> (FakeRenderer, Receiver<()>, Sender<()>) {
    let (reached, rx) = bounded(1);
    let (go, resume) = bounded(1);
    let first = AtomicBool::new(true);
    let fake = FakeRenderer::start(move |req| {
        if req.soap_action() == Some(action) && first.swap(false, Ordering::SeqCst) {
            reached.send(()).unwrap();
            let _ = resume.recv_timeout(WAIT);
        }
        answer(req)
    });
    (fake, rx, go)
}

fn remembered() -> UserConfig {
    let mut cfg = UserConfig::in_memory();
    cfg.sound_place = Some(Kept { place: Some(id()), named: Some(id()), first_run_done: true, ..Default::default() });
    cfg
}

#[test]
fn choosing_this_pc_or_quitting_while_playing_keeps_every_kind_of_start_on_this_pc() {
    for action in [Command::StayOnThisPc, Command::Quit] {
        let fake = FakeRenderer::start(answer);
        let mut r = Rig::new(&fake, UserConfig::in_memory());
        r.playing();
        // The fake's transport lives on loopback. Add its network address
        // to the real session grant so the test exercises a remote fetch.
        let peer = "192.0.2.20".parse().unwrap();
        if let Some(crate::app::ActiveSession::Upnp(room)) = r.app.session.lock().unwrap().as_mut() {
            room.stream_grant.as_mut().unwrap().include_rooms(&[peer]);
        }
        assert!(r.app.stream_gate.is_granted(peer));
        r.send(action);
        r.settle();
        let saved = r.app.user_config.lock().unwrap().clone();
        assert!(saved.sound_place.as_ref().unwrap().place.is_none());
        assert!(r.app.check_stream_client(peer).is_err());
        drop(r);
        let plays = || fake.soap_actions().into_iter().filter(|a| a == "Play" || a == "SetAVTransportURI").count();
        let before = plays();
        for start in [StartKind::Normal, StartKind::AfterUpdate, StartKind::AfterCrash, StartKind::AfterGivingUp] {
            let windows = FakePlatform::new();
            let mut again = Rig::start_host(TestApp::with_speaker(&fake, saved.clone()), windows.clone(), windows.platform(), start);
            again.windows.app_plays("Music", OURS, Some(0.5));
            again.advance(3_500);
            again.settle();
            assert_eq!(again.driver.situation().place_speaker(), None, "{start:?}");
            assert!(again.app.check_stream_client(peer).is_err());
            assert!(again.driver.bound().is_none());
            assert_eq!(plays(), before, "{start:?}");
        }
    }
}

#[test]
fn upgrading_with_reconnect_off_keeps_the_speaker_available_and_starts_on_this_pc() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = UserConfig::in_memory();
    cfg.last_speaker_id = Some(DEN.into());
    cfg.auto_reconnect_on_launch = false;
    let mut r = Rig::new(&fake, cfg);
    r.advance(3_500);
    assert_eq!(r.driver.core.kept().place, None);
    assert_eq!(r.driver.core.kept().named, Some(id()));
    assert_eq!(r.default(), output(SPEAKERS));
    r.pick();
    r.settle();
    assert_eq!(r.driver.core.kept().place, Some(id()));
    let saved = r.app.user_config.lock().unwrap().clone();
    drop(r);
    let restarted = Rig::new(&fake, saved);
    assert_eq!(restarted.driver.core.kept().place, Some(id()));
}

#[test]
fn upgrading_keeps_a_speaker_set_never_to_connect_by_itself_as_the_remembered_one_on_this_pc() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = UserConfig::in_memory();
    cfg.last_speaker_id = Some(DEN.into());
    cfg.auto_reconnect_on_launch = true;
    cfg.speaker_settings.entry(DEN.into()).or_default().auto_connect = crate::user_config::AutoConnect::Never;
    let mut r = Rig::new(&fake, cfg);
    assert_eq!(r.driver.core.kept().place, None);
    assert_eq!(r.driver.core.kept().named, Some(id()));
    // Sound starts: it stays on this PC, and nothing is sent to Den.
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.windows.player("Music", Some(Status::Playing));
    r.advance(3_500);
    r.settle();
    assert_eq!(r.driver.situation().place_speaker(), None);
    assert!(!fake.soap_actions().iter().any(|a| a == "SetAVTransportURI"), "{:?}", fake.soap_actions());
    // It is still the speaker the app remembers.
    assert_eq!(r.driver.core.kept().named, Some(id()));
}

#[test]
fn panel_switch_moves_windows_only_when_ready_and_keeps_both_settings() {
    let (fake, reached, go) = held_renderer("Play");
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    reached.recv_timeout(WAIT).unwrap();
    assert_eq!(r.default(), output(SPEAKERS));
    assert_eq!(r.driver.situation().picking.unwrap().speaker, id());
    // A probe for this stream can arrive while the previous speaker still has a grant.
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    let previous = r.app.stream_gate.grant_beside("office", [], []);
    let uri = fake.requests().into_iter().find_map(|req| req.soap_arg("CurrentURI")).unwrap();
    let uri = url::Url::parse(&uri).unwrap();
    let offer = uri.query_pairs().find(|(k, _)| k == "connection").unwrap().1.parse().unwrap();
    assert!(r.app.check_listening_peer("192.0.2.75".parse().unwrap(), Some(offer)).is_err());
    assert_eq!(r.app.listening_requests()[0].speaker.as_deref(), Some(DEN));
    drop(previous);
    go.send(()).unwrap();
    r.settle();
    assert_eq!(r.default(), output(OURS));
    assert_eq!(r.driver.situation().spot, Spot::Speaker(id()));
    assert_eq!(r.windows.default_for(Role::Communications), Some(output(SPEAKERS)));
    // The speaker's network is saved with the first audio it has fetched.
    assert!(!r.app.user_config.lock().unwrap().speaker_settings.contains_key(DEN));
    if let Some(crate::app::ActiveSession::Upnp(room)) = r.app.session.lock().unwrap().as_ref() {
        room.samples.delivered();
    }
    r.driver.look();
    let cfg = r.app.user_config.lock().unwrap();
    let kept = cfg.sound_place.as_ref().unwrap();
    assert_eq!((&kept.place, &kept.named), (&Some(id()), &Some(id())));
    assert_eq!(cfg.last_speaker_id.as_deref(), Some(DEN));
    assert!(!cfg.chose_this_pc);
    assert_eq!(cfg.pc_output.as_deref(), Some(SPEAKERS));
    assert_eq!(cfg.speaker_settings[DEN].network, Some(NetId(HOME_NET.into())));
}

#[test]
fn cancelling_setup_on_this_pc_revokes_the_grant_before_the_speaker_answers() {
    let (fake, reached, go) = held_renderer("Play");
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.app.set_listening_mode(ListeningMode::TellMe);
    r.pick();
    reached.recv_timeout(WAIT).unwrap();
    let peer = "192.0.2.88".parse().unwrap();
    assert!(r.app.check_stream_client(peer).is_ok());
    r.send(Command::CancelSwitch);
    assert_eq!(r.driver.situation().place_speaker(), None);
    assert!(r.app.check_stream_client(peer).is_err());
    go.send(()).unwrap();
    r.settle();
    assert!(r.driver.bound().is_none());
}

#[test]
fn stop_answers_before_windows_moves_back() {
    let (at_stop, reached) = bounded(1);
    let (go, resume) = bounded(1);
    let stops = AtomicU64::new(0);
    let fake = FakeRenderer::start(move |req| {
        if req.soap_action() == Some("Stop") && stops.fetch_add(1, Ordering::SeqCst) == 1 {
            at_stop.send(()).unwrap();
            let _ = resume.recv_timeout(WAIT);
        }
        answer(req)
    });
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.send(Command::StayOnThisPc);
    reached.recv_timeout(WAIT).unwrap();
    assert_eq!(r.default(), output(OURS));
    go.send(()).unwrap();
    r.settle();
    assert_eq!(r.default(), output(SPEAKERS));
    assert!(r.driver.bound().is_none());
}

#[test]
fn restart_waits_for_sound_and_its_player() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, remembered());
    r.advance(3_010);
    assert_eq!(r.default(), output(OURS));
    r.advance(60_000);
    assert!(fake.soap_actions().is_empty());
    r.windows.player("Music", Some(Status::Playing));
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.driver.look();
    r.settle();
    assert_eq!(r.driver.situation().doing, Doing::Playing);
    assert_eq!(r.driver.bound().unwrap().0, DEN);
}

#[test]
fn a_short_sound_replays_once_without_connecting() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, remembered());
    r.advance(3_010);
    r.windows.app_plays("Chat", OURS, Some(0.5));
    r.advance(250);
    r.app.capture_tap.get().unwrap().block(&[0, 0, 0, 6, 8, 9]);
    r.windows.app_plays("Chat", OURS, None);
    r.advance(1_100);
    r.advance(250);
    r.settle();
    assert_eq!(
        r.windows.passed(),
        [
            Passed::Opened(output(SPEAKERS)),
            Passed::Wrote { frames: 2, rate: crate::WIRE_SAMPLE_RATE, channels: crate::WIRE_CHANNELS },
            Passed::Closed,
        ]
    );
    assert!(fake.soap_actions().is_empty());
}

#[test]
fn only_short_system_audio_captured_on_the_app_replays_without_waking_the_room() {
    for selected_apps in [false, true] {
        for (endpoint, samples, replay) in [(OURS, 2, true), (OURS, 16, false), (SPEAKERS, 2, false)] {
            let mut cfg = remembered();
            cfg.only_some_apps = selected_apps;
            let mut r = Rig::on(App::with_settings(App::test_config(), cfg, None, None));
            r.advance(3_010);
            r.windows.app_plays("System", endpoint, Some(0.5));
            for _ in 0..samples { r.advance(250); }
            r.app.capture_tap.get().unwrap().block(&[6, 8]);
            r.windows.app_plays("System", endpoint, None);
            r.advance(1_500);
            r.settle();
            assert_eq!(r.windows.passed().iter().filter(|event| **event == wrote(1)).count(), usize::from(replay));
            assert!(r.driver.jobs.is_empty() && r.driver.bound().is_none());
            assert_eq!(r.driver.situation().place_speaker(), Some(&id()));
        }
    }
}

#[test]
fn a_system_alert_is_heard_locally_while_the_saved_speaker_is_idle() {
    let mut r = Rig::on(App::with_settings(App::test_config(), remembered(), None, None));
    r.advance(3_010);
    assert_eq!(r.default(), output(OURS));
    assert!(r.driver.bound().is_none());
    r.windows.app_plays("System", OURS, Some(0.5));
    r.advance(250);
    r.app.capture_tap.get().unwrap().block(&[0, 0, 0, 6, 8, 9]);
    r.windows.app_plays("System", OURS, None);
    r.advance(1_100);
    r.advance(250);
    r.settle();
    let writes = r.windows.passed();
    assert!(writes.contains(&Passed::Wrote { frames: 2, rate: WIRE_SAMPLE_RATE, channels: WIRE_CHANNELS }),
        "no local write for the two captured system-alert frames: {writes:?}");
    assert_eq!(r.driver.situation().place_speaker(), Some(&id()));
}

#[test]
fn pass_through_writes_only_while_open() {
    let mut r = Rig::on(App::for_tests());
    r.settle();
    let previous = r.windows.passed().len();
    r.driver.execute(vec![Do::PassThrough(Some(output(SPEAKERS)))]);
    r.settle();
    r.app.capture_tap.get().unwrap().block(&[1, 2, 3, 4]);
    r.driver.execute(vec![Do::PassThrough(None)]);
    r.settle();
    r.app.capture_tap.get().unwrap().block(&[5, 6]);
    assert_eq!(
        r.windows.passed()[previous..],
        [
            Passed::Opened(output(SPEAKERS)),
            Passed::Wrote { frames: 2, rate: crate::WIRE_SAMPLE_RATE, channels: crate::WIRE_CHANNELS },
            Passed::Closed,
        ]
    );
}

#[test]
fn named_loopback_can_only_pass_or_replay_to_another_output() {
    use crate::audio_source::LocalPlayback;
    let mut r = Rig::on(App::for_tests());
    r.settle();
    let speakers = output(SPEAKERS);
    let tap = r.app.capture_tap.get().unwrap();
    let before = r.windows.passed();
    tap.block_from(&[1, 2], &LocalPlayback::Except(speakers.clone()));
    assert_eq!(r.windows.passed(), before);
    assert!(tap.take(100, &speakers).is_empty());
    tap.block_from(&[3, 4], &LocalPlayback::Except(output(HEADPHONES)));
    assert!(matches!(r.windows.passed().last(), Some(Passed::Wrote { frames: 1, .. })));
    assert_eq!(tap.take(100, &speakers), [3, 4]);
}

#[test]
fn a_refused_pc_open_recovers_on_an_output_notice_without_changing_the_choice() {
    // Playback and observation use separate fakes so the chosen output stays listed.
    let listed = FakePlatform::new();
    let playback = FakePlatform::new();
    playback.set_output_on(SPEAKERS, false);
    let mut platform = listed.platform();
    platform.pass = playback.clone();
    let mut r = Rig::with_platform(App::for_tests(), listed, platform);
    r.settle();
    r.driver.look();
    assert!(playback.passing_to().is_none());
    playback.set_output_on(SPEAKERS, true);
    r.driver.input(PlaceInput::System(SystemEvent::OutputsChanged));
    r.settle();
    r.driver.look();
    assert_eq!(playback.passing_to(), Some(output(SPEAKERS)));
    assert_ne!(r.driver.situation().doing, Doing::OutputWontPlay);
}

struct ObservedPass {
    windows: Arc<FakePlatform>,
    delay: Duration,
    writes: Sender<(Instant, Vec<i16>)>,
    // Interruption tests hold the first write until the replacement is queued.
    release: Option<Receiver<()>>,
}

impl PassThrough for ObservedPass {
    fn open(&self, output: &PcOutputId) -> Result<(), String> {
        std::thread::sleep(self.delay);
        self.windows.open(output)
    }

    fn write(&self, samples: &[i16], rate: u32, channels: u16) {
        let at = Instant::now();
        self.windows.write(samples, rate, channels);
        let _ = self.writes.send((at, samples.to_vec()));
        if let Some(release) = &self.release {
            assert_ne!(release.recv_timeout(WAIT), Err(crossbeam_channel::RecvTimeoutError::Timeout));
        }
    }

    fn close(&self) {
        std::thread::sleep(self.delay);
        self.windows.close();
    }
}

fn observed_rig(delay: Duration, release: Option<Receiver<()>>) -> (Rig, Receiver<(Instant, Vec<i16>)>) {
    let windows = FakePlatform::new();
    let mut platform = windows.platform();
    let (writes, rx) = unbounded();
    platform.pass = Arc::new(ObservedPass { windows: windows.clone(), delay, writes, release });
    let mut r = Rig::with_platform(App::for_tests(), windows, platform);
    r.driver.execute(vec![Do::PassThrough(None)]);
    r.settle();
    (r, rx)
}

fn wrote(frames: usize) -> Passed {
    Passed::Wrote { frames, rate: WIRE_SAMPLE_RATE, channels: WIRE_CHANNELS }
}

#[test]
fn replay_writes_every_sample_in_order_at_capture_speed() {
    let (mut r, writes) = observed_rig(Duration::ZERO, None);
    let frames = WIRE_SAMPLE_RATE as usize * 450 / 1000;
    let samples: Vec<_> = (0..frames * WIRE_CHANNELS as usize).map(|i| (i as i16).wrapping_add(1)).collect();
    r.app.capture_tap.get().unwrap().block(&samples);
    r.driver.execute(vec![Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 }]);
    r.settle();

    let writes: Vec<_> = writes.try_iter().collect();
    let block_samples = WIRE_SAMPLE_RATE as usize / 10 * WIRE_CHANNELS as usize;
    assert_eq!(writes.len(), samples.len().div_ceil(block_samples));
    for ((_, actual), expected) in writes.iter().zip(samples.chunks(block_samples)) {
        assert_eq!(actual, expected);
    }
    let elapsed = writes.last().unwrap().0 - writes[0].0;
    assert!(elapsed >= Duration::from_millis(450 * 8 / 10), "first to last write took {elapsed:?}");
}

#[test]
fn replay_and_pass_changes_return_promptly_with_a_slow_output() {
    let (mut r, writes) = observed_rig(Duration::from_millis(300), None);
    let samples = vec![1; WIRE_SAMPLE_RATE as usize / 2 * WIRE_CHANNELS as usize];
    r.app.capture_tap.get().unwrap().block(&samples);
    let prompt = |driver: &mut PlaceDriver, action| {
        let start = Instant::now();
        driver.execute(vec![action]);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(50), "driver took {elapsed:?}");
    };
    prompt(&mut r.driver, Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 });
    r.app.capture_tap.get().unwrap().block(&vec![2; samples.len()]);
    r.settle();
    assert_eq!(writes.try_iter().flat_map(|(_, block)| block).collect::<Vec<_>>(), samples);
    prompt(&mut r.driver, Do::PassThrough(Some(output(SPEAKERS))));
    r.settle();
    assert_eq!(r.windows.passing_to(), Some(output(SPEAKERS)));
    prompt(&mut r.driver, Do::PassThrough(None));
    r.settle();
    assert_eq!(r.windows.passing_to(), None);
}

#[test]
fn changing_output_during_replay_switches_directly_to_live_sound() {
    interrupt_replay(Some(output(HEADPHONES)));
}

#[test]
fn turning_passing_off_during_replay_closes_and_stops_writing() {
    interrupt_replay(None);
}

fn interrupt_replay(next: Option<PcOutputId>) {
    let (release, held) = bounded(0);
    let (mut r, writes) = observed_rig(Duration::ZERO, Some(held));
    r.windows.set_output_on(HEADPHONES, true);
    let tap = r.app.capture_tap.get().unwrap();
    tap.block(&vec![1; WIRE_SAMPLE_RATE as usize / 2 * WIRE_CHANNELS as usize]);
    r.driver.execute(vec![Do::PassThrough(Some(output(SPEAKERS)))]);
    r.settle();
    let previous = r.windows.passed().len();
    r.driver.execute(vec![Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 }]);
    writes.recv_timeout(WAIT).unwrap();
    r.driver.execute(vec![Do::PassThrough(next.clone())]);
    drop(release);
    r.settle();
    r.app.capture_tap.get().unwrap().block(&[2, 3]);

    let mut events = vec![Passed::Opened(output(SPEAKERS)), wrote(WIRE_SAMPLE_RATE as usize / 10)];
    if let Some(id) = next {
        events.extend([Passed::Opened(id), wrote(1)]);
        assert_eq!(writes.try_recv().unwrap().1, [2, 3]);
    } else {
        events.push(Passed::Closed);
    }
    assert!(writes.try_recv().is_err());
    assert_eq!(r.windows.passed()[previous..], events);
}

#[test]
fn finished_replay_restores_the_requested_live_output() {
    for passing in [None, Some(output(HEADPHONES))] {
        let mut r = Rig::on(App::for_tests());
        r.windows.set_output_on(HEADPHONES, true);
        r.driver.execute(vec![Do::PassThrough(passing.clone())]);
        r.settle();
        r.app.capture_tap.get().unwrap().block(&[1, 2]);
        let previous = r.windows.passed().len();
        r.driver.execute(vec![Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 }]);
        r.settle();
        r.app.capture_tap.get().unwrap().block(&[3, 4]);
        assert_eq!(r.windows.passing_to(), passing);
        let mut events = vec![Passed::Opened(output(SPEAKERS)), wrote(1), Passed::Closed];
        if let Some(id) = passing {
            events.extend([Passed::Opened(id), wrote(1)]);
        }
        assert_eq!(r.windows.passed()[previous..], events);
    }
}

#[test]
fn a_failed_live_open_remains_the_requested_output_for_replay() {
    let mut r = Rig::on(App::for_tests());
    r.settle();
    let previous = r.windows.passed().len();
    r.driver.execute(vec![Do::PassThrough(Some(output(SPEAKERS))), Do::PassThrough(Some(output(HEADPHONES)))]);
    r.settle();
    assert_eq!(r.windows.passed()[previous..], [Passed::Opened(output(SPEAKERS)), Passed::Closed]);
    assert_eq!(r.driver.passing, Some(output(HEADPHONES)));
    r.app.capture_tap.get().unwrap().block(&[1, 2]);
    r.windows.set_output_on(HEADPHONES, true);
    r.driver.execute(vec![Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 }]);
    r.settle();
    assert_eq!(r.windows.passing_to(), Some(output(HEADPHONES)));
}

#[test]
fn stop_joins_the_output_worker_during_replay_without_a_live_output() {
    let (mut r, writes) = observed_rig(Duration::ZERO, None);
    r.app.capture_tap.get().unwrap().block(&vec![1; WIRE_SAMPLE_RATE as usize / 2 * WIRE_CHANNELS as usize]);
    r.driver.execute(vec![Do::ReplayShort { on: output(SPEAKERS), ms: 1_000 }]);
    writes.recv_timeout(WAIT).unwrap();
    r.driver.input(PlaceInput::Stop);
    assert!(r.driver.pass.is_none());
    assert_eq!(Arc::strong_count(&r.driver.platform.pass), 1);
    assert_eq!(r.windows.passing_to(), None);
    assert_eq!(r.windows.passed().last(), Some(&Passed::Closed));
    assert!(writes.try_iter().count() < 4, "stop let the whole replay play");
    r.app.capture_tap.get().unwrap().block(&[2, 3]);
    assert!(writes.try_recv().is_err());
}

#[test]
fn a_lost_fetch_is_tried_then_left_on_this_pc_even_when_the_speaker_answers() {
    drop_during_play(false);
}

#[test]
fn losing_the_network_names_this_pcs_connection() {
    drop_during_play(true);
}

fn drop_during_play(offline: bool) {
    let failing = Arc::new(AtomicBool::new(false));
    let down = failing.clone();
    let fake = FakeRenderer::start(move |req| {
        if req.soap_action().is_some() && down.load(Ordering::Relaxed) {
            Reply::soap_fault(705, "Unavailable")
        } else {
            answer(req)
        }
    });
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.advance(60_001);
    r.playing();
    let fetch = r.app.hub.subscribe_from("127.0.0.1".parse().unwrap());
    r.driver.look();
    drop(fetch);
    r.app.hub.publish(crate::http_server::PcmFrame(Arc::new(vec![0; 4])));
    if offline {
        r.windows.connect_to(vec![]);
        r.driver.input(PlaceInput::System(SystemEvent::NetworkChanged));
    }
    failing.store(true, Ordering::Relaxed);
    for _ in 0..60 {
        r.advance(250);
        r.settle();
    }
    assert_eq!(r.default(), output(SPEAKERS));
    let situation = r.driver.situation();
    assert_eq!(situation.spot, Spot::ThisPc(Some(output(SPEAKERS))));
    let note = situation.note.unwrap();
    assert_eq!(note.cause.speaker(), &id());
    if offline {
        assert!(matches!(note.cause, Cause::NetworkLost { .. }));
    } else {
        assert!(matches!(note.cause, Cause::StoppedResponding { .. }));
    }
    assert!(!note.available_again);
    assert_eq!(fake.soap_actions().iter().filter(|a| *a == "SetAVTransportURI").count(), 4);
    failing.store(false, Ordering::Relaxed);
    if offline {
        r.windows.connect_to(vec![crate::platform::NetConnection {
            id: HOME_NET.into(),
            name: None,
            kind: crate::platform::ConnKind::WiFi,
            adapter: None,
            private: None,
            vpn: false,
        }]);
    }
    r.advance(16_000);
    r.settle();
    assert!(r.driver.situation().note.unwrap().available_again);
    assert_eq!(r.default(), output(SPEAKERS));
    assert!(r.driver.bound().is_none());
}

#[test]
fn sound_start_leaves_a_busy_speaker_alone() {
    let fake = FakeRenderer::start(|req| match req.soap_action() {
        Some("GetTransportInfo") => {
            Reply::soap_ok(AV_TRANSPORT, "GetTransportInfo", &[("CurrentTransportState", "PLAYING")])
        }
        Some("GetMediaInfo") => {
            Reply::soap_ok(AV_TRANSPORT, "GetMediaInfo", &[("CurrentURI", "x-sonos-spotify:track")])
        }
        _ => answer(req),
    });
    let mut r = Rig::new(&fake, remembered());
    r.advance(3_010);
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.windows.player("Music", Some(Status::Playing));
    r.driver.look();
    let end = r.answered_connect();
    r.driver.input(end);
    r.settle();
    assert_eq!(r.default(), output(SPEAKERS));
    assert!(matches!(r.driver.situation().note.unwrap().cause, Cause::PlayingElse { speaker, .. } if speaker == id()));
    // A stale tap was made before the phone learned of this source.
    for command in [Command::Switch { place: Place::of_speaker(&id()), way: None }, Command::TryAgain(id()), Command::PlayOnSpeaker(id())] {
        assert_eq!(r.driver.command(Surface::Phone, &command), Err(Refusal::OnlyFromWindow { speaker: id() }));
    }
    assert_eq!(fake.soap_actions(), ["GetTransportInfo", "GetMediaInfo"]);
}

#[test]
fn a_late_windows_failure_leaves_the_new_speaker_playing() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.refuse_switches(true);
    r.driver.execute(vec![Do::Windows(WinTarget::OurDevice)]);
    let failure = r.rx.try_recv().unwrap();
    r.windows.refuse_switches(false);
    r.pick();
    let ready = r.answered_connect();
    r.driver.input(ready);
    r.driver.input(failure);
    r.settle();
    let s = r.driver.situation();
    assert_eq!(s.spot, Spot::Speaker(id()));
    assert!(!s.standing.contains(&Standing::WindowsDidntSwitch { speaker: id() }));
    assert_eq!(r.driver.bound().unwrap().0, DEN);
    assert_eq!(r.default(), output(OURS));
}

#[test]
fn returning_playback_restores_the_output_previously_used_by_each_windows_role() {
    use crate::platform::{fake::MONITOR, Outputs};
    let mut results = Vec::new();
    for leave in [Some(Command::StayOnThisPc), None, Some(Command::Quit)] {
        let den = FakeRenderer::start(answer);
        let mut r = Rig::new(&den, UserConfig::in_memory());
        r.windows.set_output_on(MONITOR, true);
        r.windows.set_default(&output(MONITOR), &[Role::Multimedia]).unwrap();
        r.driver.look();
        r.playing();
        assert_eq!(r.default(), output(OURS));
        assert_eq!(r.windows.default_for(Role::Multimedia), Some(output(OURS)));
        if let Some(command) = leave {
            r.send(command);
        } else {
            r.app.user_config.lock().unwrap().only_some_apps = true;
            r.driver.look();
        }
        r.settle();
        results.push((r.default(), r.windows.default_for(Role::Multimedia), r.windows.default_for(Role::Communications)));
    }
    let original = (output(SPEAKERS), Some(output(MONITOR)), Some(output(SPEAKERS)));
    assert_eq!(results, vec![original; 3], "playback roles after This PC, selected apps and Quit");
}

#[test]
fn chosen_apps_wait_for_both_playback_roles_to_return() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.windows.refuse_role(Some(Role::Multimedia));
    r.app.user_config.lock().unwrap().only_some_apps = true;
    r.driver.look();
    r.settle();
    assert_eq!(r.default(), output(SPEAKERS));
    assert_eq!(r.windows.default_for(Role::Multimedia), Some(output(OURS)));
    let only_chosen = |r: &mut Rig| r.driver.situation().standing.iter().any(|s| matches!(s, Standing::OnlySomeApps { .. }));
    assert!(!only_chosen(&mut r));
    r.windows.refuse_role(None);
    r.advance(2_100);
    r.settle();
    assert_eq!(r.windows.default_for(Role::Multimedia), Some(output(SPEAKERS)));
    assert!(only_chosen(&mut r));
    assert_eq!(r.windows.switches().last().unwrap().1, [Role::Multimedia]);
}

#[test]
fn taking_playback_needs_both_roles_even_after_the_console_change_arrives() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.refuse_role(Some(Role::Multimedia));
    r.pick();
    let ready = r.answered_connect();
    r.driver.input(ready);
    r.driver.input(PlaceInput::System(SystemEvent::DefaultOutputChanged));
    r.settle();
    let s = r.driver.situation();
    assert_eq!(r.default(), output(SPEAKERS));
    assert_eq!(r.windows.default_for(Role::Multimedia), Some(output(SPEAKERS)));
    assert!(s.standing.contains(&Standing::WindowsDidntSwitch { speaker: id() }));
    assert!(r.driver.bound().is_none());
}

#[test]
fn pc_volume_readout_mute_and_phone_gestures_follow_the_named_output() {
    use crate::model::{command::VolumeOwner, phone, view::view};
    use crate::platform::{fake::MONITOR, Outputs};
    for selected_apps in [false, true] {
        let mut r = Rig::on(App::for_tests());
        r.app.user_config.lock().unwrap().only_some_apps = selected_apps;
        r.windows.set_output_on(MONITOR, true);
        r.windows.set_volume(&output(MONITOR), Some(65), Some(false)).unwrap();
        r.windows.app_plays("Music", MONITOR, Some(0.5));
        r.driver.look();
        let v = view(r.driver.scene(), None, false, 1);
        let volume = v.panel.place.volume.unwrap();
        let owner = VolumeOwner::PcOutput(output(MONITOR));
        assert_eq!((volume.owner, volume.level), (Some(owner.clone()), 65));
        let mute = phone::guarded(&v.scene, Command::SetMuted { owner, muted: true });
        r.send(mute.clone());
        assert_eq!(r.windows.volume(&output(MONITOR)), Some((65, true)));
        r.windows.app_plays("Music", MONITOR, None);
        r.advance(6_000);
        assert_eq!(r.driver.command(Surface::Phone, &mute), Err(Refusal::ControlChanged));
        assert_eq!(r.windows.volume(&output(SPEAKERS)), Some((40, false)));
    }
}

#[test]
fn the_pc_volume_control_adjusts_the_only_output_playing_music() {
    use crate::platform::{fake::MONITOR, Outputs};
    let mut r = Rig::on(App::for_tests());
    r.windows.set_output_on(MONITOR, true);
    r.windows.set_volume(&output(MONITOR), Some(65), Some(false)).unwrap();
    r.windows.app_plays("Music", MONITOR, Some(0.5));
    r.driver.look();
    assert_eq!(r.default(), output(SPEAKERS));
    let place = crate::model::panel::panel(&r.driver.scene()).place;
    let owner = place.volume.unwrap().owner.unwrap();
    r.send(Command::SetVolume { owner, level: 8 });
    assert_eq!((r.windows.volume(&output(SPEAKERS)), r.windows.volume(&output(MONITOR))),
        (Some((40, false)), Some((8, false))), "slider below {:?}", place.state.text);
}

// Core Audio serves reads from its last poll but writes to the live endpoint.
struct PolledOutputs {
    seen: Arc<FakePlatform>,
    write_volume: Box<dyn Fn(&PcOutputId, Option<u8>, Option<bool>) -> Result<(), String> + Send + Sync>,
}

impl crate::platform::Outputs for PolledOutputs {
    fn default_for(&self, role: Role) -> Option<PcOutputId> { self.seen.default_for(role) }
    fn our_output(&self) -> Option<PcOutputId> { self.seen.our_output() }
    fn describe(&self, id: &PcOutputId) -> Option<crate::platform::OutputInfo> { self.seen.describe(id) }
    fn list(&self) -> Vec<crate::platform::OutputInfo> { self.seen.list() }
    fn set_default(&self, id: &PcOutputId, roles: &[Role]) -> Result<(), String> { self.seen.set_default(id, roles) }
    fn volume(&self, id: &PcOutputId) -> Option<(u8, bool)> { self.seen.volume(id) }
    fn set_volume(&self, id: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Result<(), String> {
        (self.write_volume)(id, level, muted)
    }
}

#[test]
fn moving_the_pc_slider_preserves_a_windows_mute_since_the_last_poll() {
    use crate::platform::Outputs;
    let seen = FakePlatform::new();
    let live = FakePlatform::new();
    let endpoint = live.clone();
    let mut platform = seen.platform();
    platform.outputs = Arc::new(PolledOutputs {
        seen: seen.clone(),
        write_volume: Box::new(move |id, level, muted| endpoint.set_volume(id, level, muted)),
    });
    let mut r = Rig::with_platform(App::for_tests(), seen, platform);
    let owner = crate::model::panel::panel(&r.driver.scene()).place.volume.unwrap().owner.unwrap();
    let speakers = output(SPEAKERS);
    live.set_volume(&speakers, Some(40), Some(true)).unwrap();
    r.send(Command::SetVolume { owner, level: 8 });
    assert_eq!(live.volume(&speakers), Some((8, true)), "moving the PC slider cleared the live mute");
}

/// The rule, from every surface that changes this PC's level: a change of
/// the level writes the level and nothing else, a change of mute the mute
/// and nothing else, so neither puts back what Windows had at the last poll.
#[test]
fn a_pc_level_change_writes_only_the_level_and_a_mute_change_only_the_mute() {
    use crate::model::command::VolumeOwner;
    use crate::platform::Outputs;
    for from in [Surface::Panel, Surface::Phone, Surface::Api, Surface::CommandLine, Surface::Shortcut] {
        let seen = FakePlatform::new();
        let live = FakePlatform::new();
        let endpoint = live.clone();
        let (wrote, writes) = unbounded();
        let mut platform = seen.platform();
        platform.outputs = Arc::new(PolledOutputs {
            seen: seen.clone(),
            write_volume: Box::new(move |id, level, muted| {
                let _ = wrote.send((id.clone(), level, muted));
                endpoint.set_volume(id, level, muted)
            }),
        });
        let mut r = Rig::with_platform(App::for_tests(), seen, platform);
        let speakers = output(SPEAKERS);
        let owner = VolumeOwner::PcOutput(speakers.clone());
        // Since the last poll, someone muted the output in Windows and moved its slider.
        live.set_volume(&speakers, Some(55), Some(true)).unwrap();

        r.driver.command(from, &Command::SetVolume { owner: owner.clone(), level: 8 }).unwrap();
        assert_eq!(writes.try_recv(), Ok((speakers.clone(), Some(8), None)), "{from:?}: a level change");
        assert_eq!(live.volume(&speakers), Some((8, true)), "{from:?}: the level change undid the mute");

        live.set_volume(&speakers, Some(55), None).unwrap();
        r.driver.command(from, &Command::SetMuted { owner, muted: false }).unwrap();
        assert_eq!(writes.try_recv(), Ok((speakers.clone(), None, Some(false))), "{from:?}: a mute change");
        assert_eq!(live.volume(&speakers), Some((55, false)), "{from:?}: the mute change put an old level back");
        assert!(writes.try_recv().is_err(), "{from:?}: nothing else was written");
    }
}

#[test]
fn a_speaker_level_reaches_the_driver_when_windows_refuses_the_endpoint_write() {
    let seen = FakePlatform::new();
    let (attempted, attempts) = unbounded();
    let mut platform = seen.platform();
    platform.outputs = Arc::new(PolledOutputs {
        seen,
        write_volume: Box::new(move |id, level, muted| {
            let _ = attempted.send((id.clone(), level, muted));
            Err("endpoint unavailable".into())
        }),
    });
    let app = App::for_tests();
    let (pushed, pushes) = unbounded();
    app.set_windows_volume_push(move |mb, muted| { pushed.send((mb, muted))?; Ok(()) });
    let engine = crate::engine::Engine::start(app.clone(), platform).unwrap();
    app.speaker_reported_level(Some(43), Some(true));
    assert_eq!(attempts.recv_timeout(WAIT).unwrap(), (output(OURS), Some(43), Some(true)));
    let push = pushes.recv_timeout(Duration::from_secs(2));
    engine.quit();
    assert_eq!(push, Ok((crate::volume_sync::sonos_to_millibels(43), true)), "the fallback missed the speaker change");
}

#[test]
fn relaunch_uses_the_pc_output_chosen_in_windows_while_the_app_was_closed() {
    use crate::platform::{fake::MONITOR, Outputs};
    let mut first = Rig::on(App::for_tests());
    let windows = first.windows.clone();
    windows.set_output_on(MONITOR, true);
    windows.set_volume(&output(MONITOR), Some(65), Some(false)).unwrap();
    first.driver.look();
    first.send(Command::SwitchOutput(output(MONITOR)));
    first.settle();
    assert_eq!(first.default(), output(MONITOR));
    first.send(Command::Quit);
    let saved = first.app.user_config.lock().unwrap().clone();
    drop(first);

    windows.choose_in_windows(SPEAKERS);
    windows.app_plays("Music", SPEAKERS, Some(0.5));
    let app = App::with_settings(App::test_config(), saved, None, None);
    let mut r = Rig::with_platform(app, windows.clone(), windows.platform());
    r.driver.look();
    let panel = crate::model::panel::panel(&r.driver.scene());
    let owner = panel.place.volume.unwrap().owner.unwrap();
    r.send(Command::SetVolume { owner, level: 7 });
    assert_eq!((windows.volume(&output(SPEAKERS)), windows.volume(&output(MONITOR))),
        (Some((7, false)), Some((65, false))), "the first slider must adjust the current Windows output");
}

#[test]
fn either_playback_role_can_refuse_a_pc_pick_and_a_later_click_retries_both() {
    use crate::platform::{fake::MONITOR, PLAYBACK_ROLES};
    for &role in PLAYBACK_ROLES {
        let mut r = Rig::on(App::for_tests());
        r.windows.set_output_on(MONITOR, true);
        r.windows.refuse_role(Some(role));
        r.send(Command::SwitchOutput(output(MONITOR)));
        // The first scene and the persisted choice after the refusal agree.
        assert_eq!(r.driver.scene().situation.pc_output, Some(output(SPEAKERS)));
        r.settle();
        assert_eq!(r.driver.situation().pc_output, Some(output(SPEAKERS)));
        assert_ne!(r.driver.core.kept().pc_output, Some(output(MONITOR)));
        r.windows.refuse_role(None);
        r.send(Command::SwitchOutput(output(MONITOR)));
        assert!(PLAYBACK_ROLES.iter().all(|&rle| r.windows.default_for(rle) == Some(output(MONITOR))));
    }
}

#[test]
fn a_refused_pc_output_stays_unselected_and_can_be_picked_again() {
    use crate::model::command::VolumeOwner;
    use crate::platform::fake::MONITOR;
    use crate::platform::Outputs;
    let mut r = Rig::on(App::for_tests());
    r.windows.set_output_on(MONITOR, true);
    r.windows.set_volume(&output(MONITOR), Some(65), Some(false)).unwrap();
    r.windows.app_plays("Music", SPEAKERS, Some(0.5));
    r.driver.look();
    r.windows.refuse_switches(true);
    r.send(Command::SwitchOutput(output(MONITOR)));
    r.settle();
    assert_eq!(r.default(), output(SPEAKERS));
    let refused = r.driver.situation().pc_output;
    let volume = crate::model::panel::panel(&r.driver.scene()).place.volume.and_then(|v| v.owner);

    r.windows.refuse_switches(false);
    r.send(Command::SwitchOutput(output(MONITOR)));
    r.settle();
    assert_eq!((refused, volume, r.default(), r.windows.default_for(Role::Multimedia)),
        (Some(output(SPEAKERS)), Some(VolumeOwner::PcOutput(output(SPEAKERS))), output(MONITOR), Some(output(MONITOR))));
}

#[test]
fn a_refused_windows_switch_restores_the_old_place() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.refuse_switches(true);
    r.pick();
    r.settle();
    let s = r.driver.situation();
    assert_eq!(s.spot, Spot::ThisPc(Some(output(SPEAKERS))));
    assert!(s.standing.contains(&Standing::WindowsDidntSwitch { speaker: id() }));
    assert!(r.driver.bound().is_none());
}

#[test]
fn headphones_take_the_sound_and_leave_it_on_this_pc() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.windows.set_output_on(HEADPHONES, true);
    r.windows.choose_in_windows(HEADPHONES);
    r.driver.input(PlaceInput::System(SystemEvent::DefaultOutputChanged));
    r.settle();
    assert_eq!(r.driver.situation().spot, Spot::ThisPc(Some(output(HEADPHONES))));
    assert!(r.driver.bound().is_none());
    assert_eq!(fake.soap_actions().iter().filter(|a| *a == "Stop").count(), 2);
    r.windows.set_output_on(HEADPHONES, false);
    r.windows.choose_in_windows(SPEAKERS);
    r.driver.look();
    let s = r.driver.situation();
    assert_eq!(s.spot, Spot::ThisPc(Some(output(SPEAKERS))));
    assert!(matches!(s.note.unwrap().cause, Cause::HeadphonesGone { before, .. } if before == id()));
}

#[test]
fn transport_pause_reaches_the_player_and_play_follows_the_core_rule() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.windows.player("Other", Some(Status::Playing));
    r.app.note_transport(crate::gena::TransportChange { state: Some("PAUSED_PLAYBACK".into()), ..Default::default() });
    r.driver.look();
    assert_eq!(r.windows.asked(), [Asked::Pause("music".into())]);
    r.app.signals.push(DEN, SpeakerSignal::PlayPressed);
    r.driver.look();
    if !place::trials::T3_PLAY_ON_SPEAKER_STARTS_PLAYER {
        assert_eq!(r.windows.asked(), [Asked::Pause("music".into())]);
        r.driver.execute(vec![Do::Play(vec![PlayerId::new("music")])]);
    }
    assert_eq!(r.windows.asked(), [Asked::Pause("music".into()), Asked::Play("music".into())]);
}

#[test]
fn cancel_while_connecting_leaves_windows_and_the_session_alone() {
    let (fake, reached, go) = held_renderer("SetAVTransportURI");
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    reached.recv_timeout(WAIT).unwrap();
    let scene = r.driver.scene();
    let mut earlier = scene.clone();
    earlier.attempt = Some(scene.attempt.unwrap().wrapping_sub(1));
    let old = crate::model::phone::guarded(&earlier, Command::CancelSwitch);
    assert_eq!(r.driver.command(Surface::Phone, &old), Err(crate::model::Refusal::ControlChanged));
    assert!(r.driver.situation().picking.is_some());
    let current = crate::model::phone::guarded(&scene, Command::CancelSwitch);
    r.driver.command(Surface::Phone, &current).unwrap();
    go.send(()).unwrap();
    r.settle();
    assert!(r.driver.bound().is_none());
    assert!(r.driver.situation().picking.is_none());
    assert_eq!(r.default(), output(SPEAKERS));
}

#[test]
fn cancel_after_bind_before_completion_releases_only_that_session() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    let completion = r.answered_connect();
    assert!(r.driver.bound().is_some());
    r.send(Command::CancelSwitch);
    r.driver.input(completion);
    r.settle();
    assert!(r.driver.bound().is_none());
    assert_eq!(r.default(), output(SPEAKERS));
    assert_eq!(fake.soap_actions().iter().filter(|a| *a == "Stop").count(), 2);
}

#[test]
fn settings_from_before_restore_the_place_and_the_device_name() {
    let fake = FakeRenderer::start(answer);
    for pc in [false, true] {
        let dir = std::env::temp_dir().join(format!("sts-place-legacy-{}-{pc}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "last_speaker_id": DEN, "chose_this_pc": pc, "pc_output": SPEAKERS,
            })
            .to_string(),
        )
        .unwrap();
        let r = Rig::new(&fake, UserConfig::load_from(&path));
        let kept = r.driver.core.kept();
        assert_eq!(kept.place, (!pc).then(id));
        assert_eq!(kept.named, Some(id()));
        assert_eq!(kept.pc_output, Some(output(SPEAKERS)));
        assert!(kept.first_run_done);
        drop(r);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A speaker used here that isn't found any more keeps the name it was
/// last listed under, on its row and its page: never its id.
#[test]
fn a_speaker_that_is_gone_keeps_the_name_it_was_last_listed_under() {
    use crate::settings::{port::SettingsPort, real::AppSettings};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    r.settle();
    r.driver.look();
    assert_eq!(r.app.speaker_settings(DEN).seen_name.as_deref(), Some("Den"));
    r.app.discovery.as_ref().unwrap().replace(Vec::new());
    r.advance(1_500);
    let scene = r.driver.scene();
    assert_eq!(scene.speaker(&id()).map(|s| s.name.as_str()), Some("Den"));
    let page = AppSettings::new(r.app.clone()).speaker(DEN).unwrap();
    assert_eq!(page.row.name, "Den");
}

/// The place, a room used here, is taken into another room's group while
/// the app is idle. It has no row of its own then; when sound starts the
/// note says it was grouped (not that it can't be found), and once it is
/// listed on its own again the note says it can play again.
#[test]
fn a_room_taken_into_a_group_says_so_and_can_play_again_once_it_leaves() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = remembered();
    cfg.last_speaker_id = Some(DEN.into());
    let mut r = Rig::new(&fake, cfg);
    let found = r.app.discovery.clone().unwrap();
    let den = found.renderers().remove(0);
    let mut leader = crate::ssdp::Renderer::sonos_for_tests("uuid:fake-living", "Living Room", "192.168.1.20");
    leader.group_members = vec!["Den".into()];
    leader.group_member_ids = vec![DEN.into()];
    found.replace(vec![leader]);
    // The list is read again, and the look at the start is over.
    r.advance(3_010);
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.windows.player("Music", Some(Status::Playing));
    r.driver.look();
    r.settle();
    let scene = r.driver.scene();
    let note = scene.situation.note.clone().expect("a note about the room");
    assert_eq!(note.cause, Cause::GroupedInto { speaker: id(), with: "Living Room".into() });
    assert!(matches!(scene.situation.spot, Spot::ThisPc(_)));
    assert!(scene.speaker(&id()).is_none(), "the room has no row while it is in the group");
    assert_eq!(crate::model::notes::note(&scene, &note).title, "Den was grouped with Living Room");
    found.replace(vec![den]);
    r.advance(1_500);
    let scene = r.driver.scene();
    assert!(scene.situation.note.as_ref().is_some_and(|n| n.available_again));
    assert!(scene.speaker(&id()).is_some());
}

/// Den, the Sonos room that plays this PC's sound, leaves its group, and
/// Kitchen, which leads the rest, is asked what it plays. On its own word
/// that it plays this PC's stream, the session and the place follow the
/// sound to Kitchen, and the stop Den reports meanwhile pauses nothing.
/// When Kitchen plays something else, Den's stop counts as it always did.
#[test]
fn the_sound_is_followed_to_the_room_that_leads_the_group_on_its_own_word() {
    for (follows, early_stop) in [(true, true), (true, false), (false, true), (false, false)] {
        let fake = FakeRenderer::start(answer);
        let mut r = Rig::new(&fake, UserConfig::in_memory());
        r.playing();
        let ours = match r.app.session.lock().unwrap().as_ref() {
            Some(crate::app::ActiveSession::Upnp(s)) => s.stream_uri.clone(),
            _ => panic!("a UPnP session"),
        };
        let uri = if follows { ours } else { "x-sonos-spotify:spotify%3atrack%3a1".into() };
        let kitchen = FakeRenderer::start(move |req| match req.soap_action() {
            Some("GetTransportInfo") => Reply::soap_ok(AV_TRANSPORT, "GetTransportInfo", &[("CurrentTransportState", "PLAYING")]),
            Some("GetMediaInfo") => Reply::soap_ok(AV_TRANSPORT, "GetMediaInfo", &[("CurrentURI", &uri)]),
            Some(action) => Reply::soap_ok(AV_TRANSPORT, action, &[]),
            None if req.method == "GET" => Reply::ok(&renderer_description("Kitchen", &["ZoneGroupTopology"])),
            None => Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:kitchen-1\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n".to_string()),
        });
        let (den_at, kitchen_at) = (fake.url("/description.xml"), kitchen.url("/description.xml"));
        let room = |uuid: &str, name: &str, at: &str| format!(r#"<ZoneGroupMember UUID="{uuid}" ZoneName="{name}" Location="{at}"/>"#);
        let together = format!(
            r#"<ZoneGroups><ZoneGroup Coordinator="fake-den">{}{}</ZoneGroup></ZoneGroups>"#,
            room("fake-den", "Den", &den_at),
            room("fake-kitchen", "Kitchen", &kitchen_at)
        );
        let apart = format!(
            r#"<ZoneGroups><ZoneGroup Coordinator="fake-den">{}</ZoneGroup><ZoneGroup Coordinator="fake-kitchen">{}</ZoneGroup></ZoneGroups>"#,
            room("fake-den", "Den", &den_at),
            room("fake-kitchen", "Kitchen", &kitchen_at)
        );
        r.app.heard_own_topology(crate::sonos::parse_zone_group_state(&together));
        r.driver.look();
        r.app.note_transport(crate::gena::TransportChange { state: Some("STOPPED".into()), ..Default::default() });
        if early_stop {
            r.driver.look();
            assert!(r.windows.asked().is_empty(), "Den stopped before it reported the new groups");
        }
        r.app.heard_own_topology(crate::sonos::parse_zone_group_state(&apart));
        r.driver.look();
        let kitchen_id = SpeakerId::new("uuid:fake-kitchen");
        let end = Instant::now() + WAIT;
        let answered = |r: &mut Rig| if follows { r.driver.situation().spot == Spot::Speaker(kitchen_id.clone()) } else { !r.windows.asked().is_empty() };
        while !answered(&mut r) {
            assert!(Instant::now() < end, "Kitchen's answer didn't come");
            std::thread::sleep(Duration::from_millis(10));
            r.driver.look();
        }
        let sit = r.driver.situation();
        if follows {
            assert_eq!(sit.doing, Doing::Playing);
            assert_eq!(crate::model::panel::panel(&r.driver.scene()).place.name, "Kitchen", "named before any search");
            assert!(r.windows.asked().is_empty(), "Den's stop paused nothing");
            let session = r.app.session.lock().unwrap().as_ref().map(|s| s.stable_id());
            assert_eq!(session.as_deref(), Some("uuid:fake-kitchen"));
        } else {
            assert_eq!(sit.spot, Spot::Speaker(id()));
            assert_eq!(r.windows.asked(), [Asked::Pause("music".into())], "Den's stop counts");
        }
        assert!(kitchen.soap_actions().iter().all(|a| a == "GetTransportInfo" || a == "GetMediaInfo"), "nothing sent to Kitchen to play");
    }
}

#[test]
fn a_stopped_group_that_stays_together_pauses_the_player_once() {
    const GROUP: &str = r#"<ZoneGroups><ZoneGroup Coordinator="fake-den"><ZoneGroupMember UUID="fake-den" ZoneName="Den"/><ZoneGroupMember UUID="fake-kitchen" ZoneName="Kitchen"/></ZoneGroup></ZoneGroups>"#;
    let fake = FakeRenderer::start(|req| match req.soap_action() {
        Some("GetZoneGroupState") => Reply::soap_ok("urn:schemas-upnp-org:service:ZoneGroupTopology:1",
            "GetZoneGroupState", &[("ZoneGroupState", GROUP)]),
        None if req.method == "GET" => Reply::ok(&renderer_description("Den", &["ZoneGroupTopology"])),
        _ => answer(req),
    });
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.app.heard_own_topology(crate::sonos::parse_zone_group_state(GROUP));
    r.driver.look();
    // A room already starting the stream again supersedes its earlier stop.
    r.app.note_transport(crate::gena::TransportChange { state: Some("STOPPED".into()), ..Default::default() });
    r.driver.look();
    r.app.note_transport(crate::gena::TransportChange { state: Some("TRANSITIONING".into()), ..Default::default() });
    r.app.heard_own_topology(crate::sonos::parse_zone_group_state(GROUP));
    r.driver.look();
    assert!(r.windows.asked().is_empty(), "the room has already started again");

    let reads = || fake.soap_actions().iter().filter(|a| *a == "GetZoneGroupState").count();
    let before = reads();
    r.app.note_transport(crate::gena::TransportChange { state: Some("NO_MEDIA_PRESENT".into()), ..Default::default() });
    r.driver.look();
    assert!(r.windows.asked().is_empty(), "wait for the current group");
    let until = Instant::now() + WAIT;
    while r.windows.asked().is_empty() {
        assert!(Instant::now() < until, "the stop was lost without a group event");
        r.driver.look();
        std::thread::yield_now();
    }
    r.driver.look();
    assert_eq!(reads(), before + 1);
    assert_eq!(r.windows.asked(), [Asked::Pause("music".into())]);
    assert_eq!(r.driver.situation().spot, Spot::Speaker(id()));
}

#[test]
fn a_sonos_and_its_twin_share_a_row_and_airplay_follows_the_delay_choice() {
    let row = |id: &str, kind, twin: Option<&str>| SpeakerFacts {
        advertises_password: false,
        id: SpeakerId::new(id),
        name: id.into(),
        own_name: id.into(),
        address: String::new(),
        kind,
        presence: Presence::Found,
        twin: twin.map(SpeakerId::new),
        used_here: false,
        hidden: false,
        last_used: None,
    };
    let list = [
        row("ap", SpeakerKind::AirPlay, Some("sonos")),
        row("sonos", SpeakerKind::Sonos, Some("ap")),
        row("alone", SpeakerKind::AirPlay, None),
        row("pair", SpeakerKind::HomePodPair, None),
        row("player", SpeakerKind::Sendspin, None),
    ];
    let result = world::fold(&list, |id| match id {
        "ap" => Some(crate::delay::DelayChoice::Short),
        "alone" => Some(crate::delay::DelayChoice::Steady),
        _ => None,
    });
    use WayChoice::*;
    assert_eq!(result.len(), 4);
    assert!(result[..3].iter().all(|(_, s)| s.can_chime));
    assert!(!result[3].1.can_chime);
    assert_eq!(result[0].1.ways, [Native, AirPlayShort, AirPlaySteady]);
    assert!(result[0].0.has("ap") && result[0].0.has("sonos"));
    assert_eq!(result[0].1.id.as_str(), "sonos");
    assert_eq!(result[1].1.ways, [AirPlaySteady, AirPlayShort]);
    assert_eq!(result[2].1.ways, [AirPlayShort]);
}

#[test]
fn reported_unplayable_receivers_never_offer_an_airplay_way() {
    for kind in [SpeakerKind::AirPlay, SpeakerKind::AppleTv, SpeakerKind::HomePod, SpeakerKind::HomePodPair] {
        let row = SpeakerFacts {
            id: SpeakerId::new("receiver"), name: "Room".into(), own_name: "Room".into(), address: String::new(),
            kind, presence: Presence::CantPlay, twin: None, used_here: false, hidden: false, last_used: None,
            advertises_password: false,
        };
        for presence in [Presence::Found, Presence::CantPlay, Presence::WaitingForPair { found: 1, of: 2 }, Presence::NotFound] {
            let receiver = SpeakerFacts { presence, ..row.clone() };
            let rows = world::fold(&[receiver], |_| Some(crate::delay::DelayChoice::Short));
            let s = &rows[0].1;
            assert_eq!(s.found, presence != Presence::NotFound);
            assert_eq!(s.unsupported(), presence == Presence::CantPlay);
            assert_eq!(s.can_chime, presence == Presence::Found);
            assert_eq!(!s.ways.is_empty(), presence == Presence::Found);
        }
        let native = SpeakerFacts { id: SpeakerId::new("native"), kind: SpeakerKind::Sonos, presence: Presence::Found,
            twin: Some(row.id.clone()), ..row.clone() };
        let receiver = SpeakerFacts { twin: Some(native.id.clone()), ..row };
        let folded = world::fold(&[receiver, native], |_| None);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].1.ways, [WayChoice::Native]);
        assert!(folded[0].1.available());
    }
}

mod connections;
mod scene;
mod run;

#[test]
fn cancelling_the_routing_question_restores_chosen_apps_only_for_the_playing_speaker() {
    use crate::settings::{real::AppSettings, port::{Act, SettingsPort, WhatPlays}};
    let fake = FakeRenderer::start(answer);
    for playing in [false, true] {
        for surface in [Surface::Panel, Surface::Settings] {
            let mut cfg = UserConfig::in_memory();
            cfg.only_some_apps = true;
            let mut r = Rig::new(&fake, cfg);
            r.windows.set_screen_reader(true);
            if playing { r.playing(); } else { r.pick(); }
            let settings = AppSettings::new(r.app.clone());
            settings.act(Act::WhatPlays(WhatPlays::Everything));
            r.driver.look();
            let question = r.driver.situation().confirm_in_panel.unwrap();
            r.driver.command(surface, &Command::Confirm { seq: question.seq, yes: false }).unwrap();
            r.driver.look();
            r.settle();
            assert_eq!(settings.general().what_plays, Some(if playing { WhatPlays::OnlySentApps } else { WhatPlays::Everything }));
            assert_eq!(r.default(), output(SPEAKERS));
            assert_eq!(r.driver.bound().is_some(), playing);
            assert!(r.driver.situation().confirm_in_panel.is_none());
        }
    }
}

#[test]
fn chosen_apps_reach_the_bound_speaker_without_moving_either_default() {
    let fake = FakeRenderer::start(answer);
    let mut cfg = remembered();
    cfg.only_some_apps = true;
    cfg.play_calls = true;
    let mut r = Rig::new(&fake, cfg);
    r.windows.player("Local", Some(Status::Playing));
    r.windows.app_plays("Local", SPEAKERS, Some(0.6));
    r.advance(3_500);
    assert!(r.driver.bound().is_none());
    assert!(r.driver.situation().standing.contains(&Standing::OnlySomeApps { none_playing: true, apps: vec![] }));
    r.windows.app_plays("Video", OURS, Some(0.0));
    r.windows.app_plays("System", OURS, Some(0.4));
    r.windows.app_plays("Music", OURS, Some(0.6));
    r.driver.look();
    r.advance(3_250);
    r.settle();
    assert_eq!(r.driver.bound().unwrap().0, DEN);
    assert_eq!(r.driver.situation().doing, Doing::Playing);
    assert!(r.driver.situation().standing.contains(&Standing::OnlySomeApps { none_playing: false, apps: vec!["music".into()] }));
    let scene = r.driver.scene();
    assert_eq!(scene.apps_on_ours, Some(vec!["Music".into(), "Video".into()]));
    assert_eq!(crate::model::panel::panel(&scene).place.state.text, "Playing · Music");
    r.send(Command::StayOnThisPc);
    r.settle();
    assert!(r.windows.switches().is_empty());
    r.windows.choose_in_windows(OURS);
    assert_eq!(r.driver.scene().apps_on_ours, None);
}

#[test]
fn quitting_returns_calls_the_person_put_on_the_app_output() {
    use crate::platform::Outputs;
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    r.playing();
    assert_eq!(r.windows.calls_output(), Some(output(OURS)));
    r.send(Command::Quit);
    assert_eq!(r.windows.calls_output(), Some(output(SPEAKERS)));
}

#[test]
fn quitting_returns_each_windows_role_to_its_original_output() {
    use crate::platform::{fake::MONITOR, Outputs, ALL_ROLES};
    let windows = FakePlatform::new();
    windows.set_output_on(MONITOR, true);
    windows.set_default(&output(MONITOR), &[Role::Multimedia]).unwrap();
    windows.set_default(&output(HEADPHONES), &[Role::Communications]).unwrap();
    let defaults = || ALL_ROLES.iter().map(|&role| windows.default_for(role).unwrap()).collect::<Vec<_>>();
    let original = defaults();
    assert_eq!(original, [output(SPEAKERS), output(MONITOR), output(HEADPHONES)]);

    let mut cfg = remembered();
    cfg.play_calls = true;
    let app = App::with_settings(App::test_config(), cfg, None, None);
    app.capture_tap.get_or_init(|| tap::Tap::with_frames(WIRE_SAMPLE_RATE as usize / 2));
    let mut driver = PlaceDriver::new(app, windows.platform(), Arc::default(), Instant::now());
    driver.start(StartKind::Normal);
    driver.skip(3_010);
    driver.look();
    assert!(defaults().iter().all(|id| id == &output(OURS)), "the app must first take every role");
    driver.command(Surface::Panel, &Command::Quit).unwrap();
    assert_eq!(defaults(), original, "quit lost the separate multimedia output");
}

#[test]
fn calls_follow_playback_off_the_app_output_in_whole_pc_mode() {
    use crate::platform::fake::MONITOR;
    use crate::platform::{Outputs, PLAYBACK_ROLES};
    let fake = FakeRenderer::start(answer);
    for person in [true, false] {
        let mut r = Rig::new(&fake, UserConfig::in_memory());
        r.windows.set_output_on(MONITOR, true);
        r.driver.look();
        r.advance(3_000);
        r.windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
        r.playing();
        let pc = output(if person { MONITOR } else { SPEAKERS });
        if person {
            r.windows.set_default(&pc, PLAYBACK_ROLES).unwrap();
        } else {
            r.send(Command::StayOnThisPc);
            r.settle();
        }
        r.driver.look();
        r.advance(2_500);
        assert_eq!(r.driver.situation().spot, Spot::ThisPc(Some(pc.clone())));
        assert_eq!(r.windows.calls_output(), Some(pc), "person chose playback: {person}");
    }
}

#[test]
fn chosen_apps_keep_the_call_output_the_person_picked() {
    use crate::platform::{Outputs, PLAYBACK_ROLES};
    let fake = FakeRenderer::start(answer);
    let mut cfg = UserConfig::in_memory();
    cfg.only_some_apps = true;
    let mut r = Rig::new(&fake, cfg);
    r.playing();
    r.windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    r.windows.set_default(&output(OURS), PLAYBACK_ROLES).unwrap();
    r.driver.look();
    r.windows.set_default(&output(SPEAKERS), PLAYBACK_ROLES).unwrap();
    r.driver.look();
    r.advance(2_500);
    assert_eq!(r.driver.situation().spot, Spot::Speaker(id()));
    assert_eq!(r.windows.calls_output(), Some(output(OURS)));
}

#[test]
fn quitting_uses_the_view_language_for_the_device_name() {
    use crate::model::{text::Lang, view::device_name_not_running};
    let mut r = Rig::on(App::for_tests());
    r.driver.lang = Lang::Test;
    let lang = r.driver.scene().lang;
    r.send(Command::Quit);
    assert_eq!(r.windows.handback().unwrap().name, device_name_not_running(lang));
}

#[test]
fn calls_follow_the_setting_and_return_to_their_own_device() {
    use crate::platform::Outputs;
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.windows.set_output_on(HEADPHONES, true);
    r.windows.set_default(&output(HEADPHONES), &[Role::Communications]).unwrap();
    r.playing();
    let calls = Some(output(HEADPHONES));
    assert_eq!(r.windows.default_for(Role::Communications), calls);
    r.app.user_config.lock().unwrap().play_calls = true;
    r.driver.look();
    assert_eq!(r.windows.default_for(Role::Communications), Some(output(OURS)));
    r.app.user_config.lock().unwrap().play_calls = false;
    r.driver.look();
    assert_eq!(r.windows.default_for(Role::Communications), calls);
    assert_eq!(r.default(), output(OURS));
    r.send(Command::StayOnThisPc);
    r.settle();
    assert_eq!(r.windows.default_for(Role::Communications), calls);
    r.app.user_config.lock().unwrap().play_calls = true;
    r.pick();
    r.settle();
    let monitor = output(crate::platform::fake::MONITOR);
    r.windows.set_output_on(monitor.as_str(), true);
    r.windows.set_default(&monitor, &[Role::Communications]).unwrap();
    r.send(Command::StayOnThisPc);
    r.settle();
    assert_eq!(r.windows.default_for(Role::Communications), Some(monitor.clone()));
    r.pick();
    r.settle();
    assert_eq!(r.windows.default_for(Role::Communications), Some(output(OURS)));
    r.send(Command::Quit);
    r.settle();
    assert_eq!(r.windows.default_for(Role::Communications), Some(monitor));
    assert_eq!(r.default(), output(SPEAKERS));
}

impl PlaceDriver {
    /// Hold the core's connect request in this fixture. The panel command
    /// joins the pending request, so its driver effects run without a socket.
    pub(crate) fn connect_in_memory(&mut self, cmd: Command) {
        let now = self.clock();
        let world = self.observe(now, false).world;
        let (result, actions) = self.core.command(Surface::Panel, &cmd, &world, now);
        result.unwrap();
        let gen = actions.into_iter().find_map(|d| match d {
            Do::Connect(job) => Some(job.gen),
            _ => None,
        }).expect("a pending connection");
        self.command(Surface::Panel, &cmd).unwrap();
        self.core.event(Event::Connected { gen, ended: Ended::Ready }, &world, now);
    }
}

#[test]
fn the_playback_check_says_when_windows_treats_the_speakers_network_as_public() {
    use crate::discovery_net::NetAdapter;
    use crate::model::situation::ConnKind;
    use crate::model::{view::view, PortCore};
    use crate::platform::NetConnection;
    use crate::settings::{real::AppSettings, port::{SettingsPort, Taking}};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    let settings = AppSettings::new(r.app.clone());
    let port = Arc::new(PortCore::new(view(r.driver.scene(), None, false, 1)));
    r.app.engine_port.set(Arc::downgrade(&port)).unwrap();
    // The adapter that counts is the one with the address the app gives
    // the speaker for the sound (the test app's is 192.168.1.10).
    let ethernet = || NetAdapter { key: "{AD-2}".into(), name: "Ethernet".into(), ipv4: vec!["10.0.0.5".parse().unwrap()] };
    let wifi = || NetAdapter { key: "{AD-1}".into(), name: "Wi-Fi".into(), ipv4: vec!["192.168.1.10".parse().unwrap()] };
    r.app.set_network_adapters(vec![ethernet(), wifi()]);
    let conn = |id: &str, adapter: &str, name: Option<&str>, kind, private| NetConnection {
        id: id.into(),
        name: name.map(String::from),
        kind,
        adapter: Some(adapter.into()),
        private,
        vpn: false,
    };
    let mut published = 1;
    // What the step says of the network, with nobody fetching the sound.
    let mut found = |r: &mut Rig, connections: Vec<NetConnection>| {
        r.windows.connect_to(connections);
        r.driver.look();
        published += 1;
        port.publish(view(r.driver.scene(), None, false, published));
        let c = settings.playback_check(&port.snapshot().scene);
        assert_eq!(c.taking, Some(Taking::NotAsking { two_ways: false }));
        c.public_network
    };
    let wired = || conn("wire", "ad-2", Some("Office"), ConnKind::Wired, Some(false));
    // Public, as Windows treats a newly joined network: named as the
    // search check names it.
    assert_eq!(found(&mut r, vec![wired(), conn("home", "ad-1", Some("HomeNet"), ConnKind::WiFi, Some(false))]).as_deref(), Some("HomeNet"));
    assert_eq!(found(&mut r, vec![wired(), conn("home", "ad-1", None, ConnKind::WiFi, Some(false))]).as_deref(), Some("Wi-Fi"));
    // Private, or Windows doesn't say: nothing. Another adapter's public
    // network isn't the speaker's.
    assert_eq!(found(&mut r, vec![wired(), conn("home", "ad-1", Some("HomeNet"), ConnKind::WiFi, Some(true))]), None);
    assert_eq!(found(&mut r, vec![wired(), conn("home", "ad-1", Some("HomeNet"), ConnKind::WiFi, None)]), None);
    assert_eq!(found(&mut r, vec![wired()]), None);
    // A VPN's isn't a finding about the speaker's network.
    assert_eq!(found(&mut r, vec![conn("vpn", "ad-1", Some("Corp"), ConnKind::Other, Some(false))]), None);
    // An address none of the adapters has: no network to name.
    r.app.set_network_adapters(vec![ethernet()]);
    assert_eq!(found(&mut r, vec![wired()]), None);
    r.app.set_network_adapters(vec![ethernet(), wifi()]);
    // A device that asked and was turned away did reach this PC: the
    // step says that, and nothing of the network.
    assert_eq!(found(&mut r, vec![conn("home", "ad-1", Some("HomeNet"), ConnKind::WiFi, Some(false))]).as_deref(), Some("HomeNet"));
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    assert!(r.app.check_stream_client("192.0.2.77".parse().unwrap()).is_err());
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!(c.turned_away.len(), 1);
    assert_eq!(c.public_network, None);
}

#[test]
fn a_device_allowed_from_the_playback_check_gets_the_sound_whenever_its_speaker_plays() {
    use crate::model::{view::view, PortCore};
    use crate::settings::{real::AppSettings, port::{Act, Allowed, Seen, SettingsPort, Taking}};
    use crate::user_config::AllowedDevice;
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    let settings = AppSettings::new(r.app.clone());
    let port = Arc::new(PortCore::new(view(r.driver.scene(), None, false, 1)));
    r.app.engine_port.set(Arc::downgrade(&port)).unwrap();
    // What the step finds, and the devices it says were turned away, each
    // with whether it is allowed since.
    let found = || {
        let c = settings.playback_check(&port.snapshot().scene);
        assert_eq!(c.taking, Some(Taking::NotAsking { two_ways: false }));
        c.turned_away.into_iter().map(|away| {
            assert_eq!(away.device, None, "the search doesn't know these devices");
            (away.address, away.allowed)
        }).collect::<Vec<_>>()
    };
    let said = |list: &[(&str, bool)]| list.iter().map(|(a, allowed)| (a.to_string(), *allowed)).collect::<Vec<_>>();
    // The speaker accepted the connection and nothing fetches the sound.
    assert_eq!(found(), said(&[]));
    // Another device asks and privacy turns it away: the step says so.
    let other: std::net::IpAddr = "192.0.2.77".parse().unwrap();
    assert!(r.app.check_stream_client(other).is_err());
    assert_eq!(found(), said(&[("192.0.2.77", false)]));
    // Only a device that was refused can be allowed, and only for the
    // speaker it asked beside: not for another, nor for this run from
    // Settings’ list of devices refused beside no speaker.
    settings.act(Act::Allow { address: "192.0.2.99".into(), speaker: DEN.into(), until_close: true });
    assert!(!r.app.is_speaker_peer("192.0.2.99".parse().unwrap()));
    settings.act(Act::Allow { address: "192.0.2.77".into(), speaker: "uuid:another".into(), until_close: true });
    settings.act(Act::Allow { address: "192.0.2.77".into(), speaker: String::new(), until_close: true });
    assert!(!r.app.is_speaker_peer(other));
    assert_eq!(found(), said(&[("192.0.2.77", false)]));
    // Allowed for Den, it may fetch the sound at once. The step says it is
    // allowed, in its place; Den's page lists it, kept with Den's
    // settings, and the list of refused devices no longer does.
    settings.act(Act::Allow { address: "192.0.2.77".into(), speaker: DEN.into(), until_close: true });
    assert!(r.app.is_speaker_peer(other) && r.app.check_stream_client(other).is_ok());
    assert_eq!(found(), said(&[("192.0.2.77", true)]));
    assert_eq!(settings.speaker(DEN).unwrap().allowed, vec![Allowed { name: None, address: "192.0.2.77".into() }]);
    assert_eq!(r.app.allowed_for(DEN), vec![AllowedDevice { identity: Default::default(), address: other.into(), name: None }]);
    assert!(settings.privacy().refused.unwrap().is_empty());
    // With any device let to listen, a refusal explains nothing.
    let another: std::net::IpAddr = "192.0.2.78".parse().unwrap();
    assert!(r.app.check_stream_client(another).is_err());
    assert_eq!(found(), said(&[("192.0.2.77", true), ("192.0.2.78", false)]));
    r.app.set_listening_mode(ListeningMode::AlwaysAllow);
    assert_eq!(found(), said(&[]));
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    assert_eq!(found(), said(&[("192.0.2.77", true), ("192.0.2.78", false)]));
    // A device that last asked on an earlier day isn't said beside today's
    // silence; Den's page lists it, with its day.
    let earlier: std::net::IpAddr = "192.0.2.79".parse().unwrap();
    assert!(r.app.check_stream_client(earlier).is_err());
    assert_eq!(found(), said(&[("192.0.2.77", true), ("192.0.2.78", false), ("192.0.2.79", false)]));
    r.app.backdate_refusal(earlier, Duration::from_secs(25 * 3600));
    assert_eq!(found(), said(&[("192.0.2.77", true), ("192.0.2.78", false)]));
    let listed = settings.privacy().refused.unwrap().into_iter().find(|x| x.address == "192.0.2.79").unwrap();
    assert!(matches!(listed.at, Seen::Yesterday(_) | Seen::On(_)), "{listed:?}");
    assert_eq!(listed.group_of.map(|(id, _)| id).as_deref(), Some(DEN));
    // Whenever Den plays, and only then: with the sound on this PC it is
    // refused; Den's next connection lets it in again. A refusal belongs
    // to the connection it happened in: it isn't said beside the new
    // connection's silence.
    r.send(Command::StayOnThisPc);
    r.settle();
    assert!(!r.app.is_speaker_peer(other));
    r.pick();
    r.settle();
    r.driver.look();
    port.publish(view(r.driver.scene(), None, false, 2));
    assert!(r.app.is_speaker_peer(other));
    assert_eq!(found(), said(&[]));
    // Taken back on Den's page: refused again at once, and no longer kept.
    settings.act(Act::StopAllowing { address: "192.0.2.77".into(), speaker: DEN.into() });
    assert!(!r.app.is_speaker_peer(other));
    assert!(settings.speaker(DEN).unwrap().allowed.is_empty());
    assert!(r.app.allowed_for(DEN).is_empty());
    // Den's settings reset while it plays: a device allowed for it is
    // refused at once too, as its page no longer lists it.
    settings.act(Act::Allow { address: "192.0.2.77".into(), speaker: DEN.into(), until_close: true });
    assert!(r.app.is_speaker_peer(other));
    r.send(Command::ResetSpeaker(id()));
    r.settle();
    assert!(!r.app.is_speaker_peer(other));
    assert!(settings.speaker(DEN).unwrap().allowed.is_empty());
}

#[test]
fn a_phone_delay_tap_cannot_change_another_place_way_or_connection() {
    use crate::model::phone;
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    let scene = r.driver.scene();
    let set = Command::SetDelay { speaker: id(), ms: 333 };
    let before = r.app.delay_status_of(DEN).change_ms;
    let mut previous_way = scene.clone();
    previous_way.speakers.iter_mut().find(|s| s.id == id()).unwrap().way = crate::model::situation::WayChoice::AirPlaySteady;
    let mut previous_session = scene.clone();
    previous_session.connection += 1;
    for old in [&previous_way, &previous_session] {
        assert_eq!(r.driver.command(Surface::Phone, &phone::guarded(old, set.clone())), Err(crate::model::Refusal::ControlChanged));
    }
    r.send(Command::StayOnThisPc);
    r.settle();
    assert_eq!(r.driver.command(Surface::Phone, &phone::guarded(&scene, set)), Err(crate::model::Refusal::ControlChanged));
    assert_eq!(r.app.delay_status_of(DEN).change_ms, before);
}

#[test]
fn closing_a_playing_fixture_ends_its_event_subscriptions() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    drop(r);
    assert!(fake.requests().iter().any(|request| request.method == "UNSUBSCRIBE"));
}

#[test]
fn a_companion_keeps_its_stream_without_confirming_speaker_reception() {
    use crate::settings::{real::AppSettings, port::{SettingsPort, Taking}};
    use crate::model::{view::view, PortCore};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    let port = Arc::new(PortCore::new(view(r.driver.scene(), None, false, 1)));
    r.app.engine_port.set(Arc::downgrade(&port)).unwrap();
    let settings = AppSettings::new(r.app.clone());
    let _local = r.app.hub.subscribe_from("127.0.0.2".parse().unwrap());
    assert!(matches!(settings.playback_check(&port.snapshot().scene).taking, Some(Taking::NotAsking { .. })));
    let sub: std::net::IpAddr = "192.0.2.71".parse().unwrap();
    r.app.allow_for(DEN, sub, None);
    let _listener = r.app.hub.subscribe_from(sub);
    r.driver.look();
    let number = r.app.session_number();
    r.advance(20_000);
    r.driver.look();
    assert_eq!(r.app.session_number(), number);
    assert_eq!(settings.playback_check(&port.snapshot().scene).taking, Some(Taking::OtherReader(sub.to_string())));
}

#[test]
fn stop_cuts_the_reader_and_remembers_it_until_undo_allow_again_or_a_pick() {
    use crate::model::panel::panel;
    use crate::settings::{port::{Act, SettingsPort}, real::AppSettings};
    let fake = FakeRenderer::start(answer);
    let path = std::env::temp_dir().join(format!("sts-blocked-{}/config.json", std::process::id()));
    let mut r = Rig::new(&fake, UserConfig::at_path(path.clone()));
    r.app.set_listening_mode(ListeningMode::TellMe);
    r.playing();
    let peer = "192.0.2.71".parse().unwrap();
    let notice = |r: &mut Rig| panel(&r.driver.scene()).notice.unwrap();
    // HEAD probes don't say that anyone is playing.
    assert!(r.app.check_stream_request(peer, None, false).is_ok());
    assert!(r.app.listening_requests().is_empty());
    for _ in 0..3 { assert!(r.app.check_listening_peer(peer, None).is_ok()); }
    assert_eq!(r.app.listening_requests().len(), 1);
    let reader = r.app.hub.subscribe_from(peer.ip);
    let stop = notice(&mut r).link.unwrap().command;
    r.send(stop);
    assert!(matches!(reader.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)));
    assert!(notice(&mut r).text.contains("is blocked from playing the stream."));
    let undo = notice(&mut r).link.unwrap().command;
    for mode in [ListeningMode::AlwaysAllow, ListeningMode::AlwaysBlock, ListeningMode::TellMe] {
        r.app.set_listening_mode(mode);
        assert_eq!(r.app.check_listening_peer(peer, None), Err(crate::stream_gate::Refusal::Blocked));
        let restarted = App::with_settings(App::test_config(), UserConfig::load_at_path(path.clone()), None, None);
        let _other = restarted.stream_gate.grant_beside("different speaker", [], [peer.ip]);
        assert_eq!(restarted.check_listening_peer(peer, None), Err(crate::stream_gate::Refusal::Blocked));
        assert!(restarted.listening_requests().is_empty());
    }
    r.send(undo);
    assert!(r.app.check_listening_peer(peer, None).is_ok());
    let stop = notice(&mut r).link.unwrap().command;
    r.send(stop.clone());
    let settings = AppSettings::new(r.app.clone());
    assert_eq!(settings.privacy().blocked[0].address, peer.to_string());
    settings.act(Act::AllowAgain(peer.to_string()));
    assert!(r.driver.scene().notices.listening.is_none());
    assert!(r.app.check_listening_peer(peer, None).is_ok());
    r.send(stop);
    r.send(Command::StayOnThisPc);
    r.settle();
    // The test speaker answers control requests over loopback. Its other
    // address is the blocked network address that will fetch its stream.
    let found = r.app.discovery.as_ref().unwrap();
    let mut den = found.find_by_id(DEN).unwrap();
    den.host_addrs.push(peer.ip);
    found.replace(vec![den]);
    r.pick();
    r.settle();
    assert!(r.app.check_listening_peer(peer, None).is_ok());
    assert!(r.app.user_config.lock().unwrap().blocked_devices.is_empty());
    assert!(UserConfig::load_at_path(path.clone()).blocked_devices.is_empty());
    drop(r);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn playing_note_allows_closes_and_undoes_each_global_choice() {
    use crate::model::{command::ListeningAction::*, panel::panel, situation::Popup};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.app.set_listening_mode(ListeningMode::TellMe);
    let a = "192.0.2.71".parse().unwrap();
    let b = "192.0.2.72".parse().unwrap();
    let note = |r: &mut Rig| panel(&r.driver.scene()).notice.unwrap();
    assert!(r.app.check_listening_peer(a, None).is_ok());
    r.driver.look();
    let popup = r.driver.situation().popups.popup.unwrap();
    assert!(matches!(popup.what, Popup::OtherDevicePlaying { address, reading: false, .. } if address == a));
    assert!(note(&mut r).text.contains("asked to play the stream"));
    let _reader = r.app.hub.subscribe_from(a.ip);
    assert!(note(&mut r).text.contains("is playing the stream"));
    r.send(Command::ClosePopup);
    assert!(r.app.check_listening_peer(a, None).is_ok());
    r.driver.look();
    assert!(r.driver.situation().popups.popup.is_none());
    r.send(Command::PanelShown(true));
    assert!(r.app.check_listening_peer(b, None).is_ok());
    r.driver.look();
    r.send(Command::PanelShown(false));
    r.driver.look();
    assert!(r.driver.situation().popups.popup.is_none());
    let first = note(&mut r);
    assert_eq!(first.other_links.last().unwrap().label, "Show 1 more");
    let action = |a| Command::Listening { address: a, session: r.app.listening_connection().unwrap().1, action: Hide };
    let close_a = action(a);
    for (label, mode) in [("Always allow other devices", ListeningMode::AlwaysAllow), ("Always block other devices", ListeningMode::AlwaysBlock)] {
        r.send(first.other_links.iter().find(|a| a.label == label).unwrap().command.clone());
        assert_eq!(r.app.listening_mode(), mode);
        // A device cut by the strict choice can ask again before Undo.
        assert_eq!(r.app.check_listening_peer(a, None).is_err(), mode == ListeningMode::AlwaysBlock);
        let undo = note(&mut r).link.unwrap();
        assert_eq!(undo.label, "Undo");
        r.send(undo.command);
        assert_eq!(r.app.listening_mode(), ListeningMode::TellMe);
    }
    let allow = first.other_links[0].command.clone();
    r.send(allow);
    let granted = note(&mut r);
    assert!(granted.text.contains("until this app closes."));
    r.send(granted.link.unwrap().command);
    r.send(close_a);
    assert!(r.app.check_listening_peer(a, None).is_ok());
    assert!(note(&mut r).text.contains("192.0.2.72"));
    r.send(Command::StayOnThisPc);
    r.settle();
    r.pick();
    r.settle();
    assert!(r.app.check_listening_peer(a, None).is_ok());
    assert!(r.driver.scene().notices.listening.is_none());
}

#[test]
fn a_standalone_speakers_notice_stays_with_one_device_through_allow_undo_and_close() {
    use crate::model::{panel::panel, command::ListeningAction};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    let a = "192.0.2.71".parse().unwrap();
    let b = "192.0.2.72".parse().unwrap();
    assert!(r.app.check_stream_client(a).is_err());
    let first = panel(&r.driver.scene()).notice.unwrap();
    assert!(first.text.contains("Unknown device (192.0.2.71)"));
    assert_eq!(first.link.as_ref().unwrap().label, "Allow this device");
    assert!(first.text.contains("Once allowed, it can play the stream when Den plays, until this app closes."));
    assert!(first.text.contains("every speaker until you change this in Settings"));
    assert_eq!(first.other_links[0].label, "Always allow other devices");
    assert!(r.app.check_stream_client(b).is_err());
    let more = panel(&r.driver.scene()).notice.unwrap();
    assert_eq!(first.link, more.link);
    assert_eq!(more.other_links[1].label, "Show 1 more");
    assert!(matches!(more.other_links[1].command, Command::Open(crate::model::Open::SpeakerSettings(_))));
    r.send(first.link.unwrap().command);
    let allowed = panel(&r.driver.scene()).notice.unwrap();
    assert!(allowed.text.contains("until this app closes") && allowed.text.contains("stop allowing it in Den’s settings"));
    assert!(matches!(allowed.other_links[0].command, Command::Reconnect(_)));
    assert!(r.app.check_stream_client(a).is_ok() && r.app.check_stream_client(b).is_err());
    r.send(allowed.link.unwrap().command);
    r.send(more.other_links[0].command.clone());
    assert!(r.app.check_stream_client(b).is_ok());
    let any = panel(&r.driver.scene()).notice.unwrap();
    assert!(any.text.contains("Other devices can play the stream, and the app won’t tell you."));
    r.send(any.link.unwrap().command);
    assert!(r.app.check_stream_client(b).is_err());
    r.send(any.close.unwrap().command);
    let next = panel(&r.driver.scene()).notice.unwrap();
    assert!(next.text.contains("192.0.2.72"));
    assert!(matches!(next.link.unwrap().command, Command::Listening { address, action: ListeningAction::Allow { .. }, .. } if address == b.into()));
}

#[test]
fn a_refused_room_keeps_its_name_when_a_search_lists_it_in_the_group() {
    use crate::model::{view::view, PortCore};
    use crate::settings::{real::AppSettings, port::SettingsPort};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    r.app.set_listening_mode(ListeningMode::AlwaysBlock);
    let discovery = r.app.discovery.as_ref().unwrap();
    let mut den = discovery.find_by_id(DEN).unwrap();
    let bedroom = crate::ssdp::Renderer::sonos_for_tests("uuid:bedroom", "Bedroom", "192.0.2.73");
    let ip = bedroom.ip;
    discovery.replace(vec![den.clone(), bedroom]);
    assert!(r.app.check_stream_client(ip).is_err());
    den.zone_name = Some("Den".into());
    den.group_members = vec!["Bedroom".into()];
    den.group_member_ids = vec!["uuid:bedroom".into()];
    den.reported_members = Some((std::time::Instant::now(), vec![ip]));
    den.hidden_devices = vec![(ip, "Bedroom".into())];
    assert_eq!(den.display_name(), "Den + Bedroom");
    discovery.replace(vec![den]);
    let scene = r.driver.scene();
    assert!(scene.notices.listening.as_ref().unwrap().part_of, "a fresh topology explains the first refusal");
    // The joined room asks again after its own row has gone.
    assert!(r.app.check_stream_client(ip).is_err());
    let port = Arc::new(PortCore::new(view(r.driver.scene(), None, false, 1)));
    r.app.engine_port.set(Arc::downgrade(&port)).unwrap();
    let settings = AppSettings::new(r.app.clone());
    let refused = settings.privacy().refused.unwrap().pop().unwrap();
    assert!(refused.part_of);
    assert_eq!(refused.name.as_deref(), Some("Bedroom"));
    assert_eq!(refused.group_of, Some((DEN.into(), "Den".into())));
    let check = settings.playback_check(&port.snapshot().scene);
    assert_eq!(check.group_leader.as_deref(), Some("Den"));
    assert_eq!(check.turned_away[0].device.as_deref(), Some("Bedroom"));
}

#[test]
fn recording_releases_delay_keys_until_cancelled_or_saved() {
    use crate::platform::{DelayKeys, DelayPress};
    use crate::settings::{real::AppSettings, port::{Act, SettingsPort}};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, with_shortcuts());
    r.playing();
    let settings = AppSettings::new(r.app.clone());
    let old = DelayKeys::default();
    let [remove, add] = old.0.clone();
    assert!(r.windows.press_keys(&add));
    settings.act(Act::RecordShortcuts(true));
    r.driver.look();
    for press in DelayPress::ALL {
        assert!(!r.windows.press_keys(&press.keys(&old)));
    }
    let busy = vec!["Alt".into(), "F10".into()];
    r.windows.occupy_keys(busy.clone());
    assert!(!settings.accepts_shortcuts(&DelayKeys([busy, Vec::new()])));
    assert!(!settings.accepts_shortcuts(&DelayKeys([remove.clone(), remove.clone()])));
    assert!(settings.accepts_shortcuts(&old));
    settings.act(Act::RecordShortcuts(false));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 0, "press queued before recording");
    assert!(r.windows.press_keys(&add));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 25);

    settings.act(Act::RecordShortcuts(true));
    let new_add = vec!["Alt".into(), "F9".into()];
    settings.act(Act::ShortcutKeys(DelayKeys([add.clone(), new_add.clone()])));
    assert!(!r.windows.press_keys(&add));
    settings.act(Act::RecordShortcuts(false));
    assert!(!r.windows.press_keys(&remove));
    for (keys, after) in [(&add, 0), (&new_add, 25)] {
        assert!(r.windows.press_keys(keys));
        r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
        assert_eq!(r.app.delay_status_of(DEN).change_ms, after);
    }
}

fn keys_after_hiding_settings(close: bool) {
    use crate::settings::{real::AppSettings, views::{AboutView, SettingsView}};
    use crate::shell::{main_window::{MainWindow, Windows, WIDTH}, views::ViewMemory};
    use crate::ui::{preview, theme::Mode};

    let fake = FakeRenderer::start(answer);
    let mut cfg = with_shortcuts();
    cfg.onboarding_dismissed = true;
    let mut r = Rig::new(&fake, cfg);
    r.playing();
    let settings = Arc::new(AppSettings::new(r.app.clone()));
    let mut windows = Windows::default();
    let window = windows.open(|| MainWindow::new(None, None));
    window.page(Box::new(SettingsView::new(settings.clone())), false);
    let snap = crate::model::view::view(r.driver.scene(), Some(&id()), false, 1);
    let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
    let mut frame = 0;
    let mut draw = |events| {
        frame += 1;
        let mut input = preview::input(egui::vec2(WIDTH, 900.0), 1.0, frame as f64 * 0.05);
        input.events = events;
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { window.draw(ui, &snap, true, 900.0); });
        })
    };
    draw(vec![]);
    let pos = draw(vec![]).shapes.iter().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.text().ends_with("Change…") => {
            let i = t.galley.text().chars().count() - 3;
            Some(t.pos + t.galley.pos_from_cursor(&t.galley.from_ccursor(egui::text::CCursor::new(i))).center().to_vec2())
        }
        _ => None,
    }).unwrap();
    draw(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        draw(vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }]);
    }
    let add = &crate::platform::DelayKeys::default().0[1];
    assert!(!r.windows.press_keys(add));
    let mut memory = ViewMemory::default();
    if close {
        assert!(windows.close(&mut memory, 1.0, false));
    } else {
        window.page(Box::new(AboutView::new(settings)), true);
    }
    assert!(r.windows.press_keys(add));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 25);
    if close { assert_eq!(memory.reopen(2.0, |_| false).len(), 1); }
}

#[test]
fn covering_settings_restores_the_delay_keys() {
    keys_after_hiding_settings(false);
}

#[test]
fn closing_the_window_restores_the_delay_keys() {
    keys_after_hiding_settings(true);
}

#[test]
fn the_panel_says_when_the_app_cant_read_this_pcs_sound() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.playing();
    let lost = Standing::CantReadSound { speaker: id() };
    let line = |r: &mut Rig| crate::model::panel::panel(&r.driver.scene()).place.state.text;
    assert!(!r.driver.situation().standing.contains(&lost));
    r.app.note_sound_input_lost("the sound device went away");
    r.driver.look();
    let sit = r.driver.situation();
    assert!(sit.standing.contains(&lost) && sit.amber);
    assert_eq!(line(&mut r), "Can’t get this PC’s sound");
    r.app.note_sound_input_back();
    r.driver.look();
    let sit = r.driver.situation();
    assert!(!sit.standing.contains(&lost) && !sit.amber);
    assert_ne!(line(&mut r), "Can’t get this PC’s sound");
}

#[test]
fn delay_keys_do_nothing_while_the_speaker_is_paused() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, with_shortcuts());
    r.pick();
    r.settle();
    r.windows.app_plays("Game", OURS, Some(0.5));
    r.driver.look();
    for _ in 0..4 { r.advance(250); }
    let add = crate::platform::DelayKeys::default().0[1].clone();
    let transport = |state: &str| crate::gena::TransportChange { state: Some(state.into()), uri: None, title: None };
    r.app.note_transport(transport("PAUSED_PLAYBACK"));
    r.driver.look();
    let sit = r.driver.situation();
    assert_eq!(sit.doing, Doing::Playing);
    assert!(sit.standing.contains(&Standing::PausedAtSpeaker { speaker: id() }));
    assert_eq!(crate::model::panel::panel(&r.driver.scene()).place.state.text, "Paused on the speaker");
    assert!(r.windows.press_keys(&add));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 0);
    r.app.note_transport(transport("PLAYING"));
    r.driver.look();
    assert!(!r.driver.situation().standing.contains(&Standing::PausedAtSpeaker { speaker: id() }));
    assert!(r.windows.press_keys(&add));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 25);
}

/// A speaker's event counts for the session whose subscription it came
/// on: one on a subscription of the speaker played before (accepted just
/// before a switch, read after it) is not this session's.
#[test]
fn a_transport_event_counts_only_for_the_session_whose_subscription_it_came_on() {
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    r.settle();
    r.windows.app_plays("Game", OURS, Some(0.5));
    r.driver.look();
    for _ in 0..4 { r.advance(250); }
    let paused = || crate::gena::TransportChange { state: Some("PAUSED_PLAYBACK".into()), uri: None, title: None };
    let from: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let standing = |r: &mut Rig| r.driver.situation().standing.contains(&Standing::PausedAtSpeaker { speaker: id() });
    crate::gena::delivering("uuid:an-earlier-session", from, || r.app.note_transport(paused()));
    r.driver.look();
    assert!(!standing(&mut r), "another session's pause");
    let sid = r.app.bound_transport_sid().expect("Den's transport subscription");
    crate::gena::delivering(&sid, from, || r.app.note_transport(paused()));
    r.driver.look();
    assert!(standing(&mut r), "Den's own");
}

#[test]
fn delay_keys_act_on_the_playing_speaker_and_release_their_registrations() {
    use crate::platform::{DelayKeys, DelayPress};
    use crate::settings::{real::AppSettings, port::{Act, SettingsPort}};
    let fake = FakeRenderer::start(answer);
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    let settings = AppSettings::new(r.app.clone());
    let keys = DelayKeys::default();
    let [remove, add, large_remove, large_add] = DelayPress::ALL.map(|p| p.keys(&keys));
    let press = |r: &mut Rig, chord: &[String]| {
        assert!(r.windows.press_keys(chord));
        r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    };
    // The app takes no keys until a person turns the shortcuts on.
    for chord in [&remove, &add, &large_remove, &large_add] {
        assert!(!r.windows.press_keys(chord));
    }
    assert!(!settings.general().shortcuts.unwrap().on);
    settings.act(Act::Shortcuts(true));
    r.driver.look();
    press(&mut r, &add);
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 0);
    r.pick();
    r.settle();
    press(&mut r, &add);
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 0, "connected and quiet");
    r.windows.app_plays("Music", OURS, Some(0.5));
    r.driver.look();
    for (key, after) in [(&add, 25), (&large_remove, -75), (&remove, -100), (&large_add, 0)] {
        press(&mut r, key);
        assert_eq!(r.app.delay_status_of(DEN).change_ms, after);
    }
    assert!(r.windows.press_keys(&add));
    settings.act(Act::Shortcuts(false));
    r.driver.input(r.rx.recv_timeout(WAIT).unwrap());
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 0, "queued press after switching off");
    assert!(!r.windows.press_keys(&add));
    r.windows.occupy_keys(add.clone());
    r.windows.occupy_keys(large_remove.clone());
    settings.act(Act::Shortcuts(true));
    r.driver.look();
    assert_eq!(settings.general().shortcuts.unwrap().status, [crate::platform::KeyStatus::Registered, crate::platform::KeyStatus::Taken, crate::platform::KeyStatus::Taken]);
    assert!(!r.windows.press_keys(&add) && !r.windows.press_keys(&large_remove));
    press(&mut r, &large_add);
    let custom = vec!["Alt".into(), "F9".into()];
    settings.act(Act::ShortcutKeys(DelayKeys([remove.clone(), custom.clone()])));
    r.driver.look();
    assert_eq!(settings.general().shortcuts.unwrap().status, [crate::platform::KeyStatus::Registered, crate::platform::KeyStatus::Registered, crate::platform::KeyStatus::Taken]);
    assert!(!r.windows.press_keys(&large_add));
    press(&mut r, &custom);
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 125);
    r.windows.app_plays("Music", OURS, None);
    press(&mut r, &custom);
    assert_eq!(r.app.delay_status_of(DEN).change_ms, 125);
    r.send(Command::Quit);
    r.driver.look();
    assert!(!r.windows.press_keys(&custom));
    r.settle();
}

#[test]
fn choosing_our_playback_in_windows_routes_calls_when_the_speaker_becomes_the_place() {
    use crate::platform::{Outputs, PLAYBACK_ROLES};
    let fake = FakeRenderer::start(answer);
    let mut cfg = remembered();
    cfg.sound_place.as_mut().unwrap().place = None;
    cfg.play_calls = true;
    let mut r = Rig::new(&fake, cfg);
    r.windows.set_output_on(HEADPHONES, true);
    r.windows.choose_in_windows(HEADPHONES);
    r.driver.look();
    r.advance(4_000);
    assert_eq!(r.windows.calls_output(), Some(output(HEADPHONES)));
    r.windows.set_default(&output(OURS), PLAYBACK_ROLES).unwrap();
    r.driver.look();
    assert_eq!(r.windows.calls_output(), Some(output(HEADPHONES)));
    r.advance(3_000);
    r.settle();
    assert_eq!(r.driver.situation().place_speaker(), Some(&id()));
    assert_eq!(r.windows.calls_output(), Some(output(OURS)));
    r.windows.set_default(&output(HEADPHONES), &[Role::Communications]).unwrap();
    r.advance(30_000);
    assert_eq!(r.windows.calls_output(), Some(output(HEADPHONES)));
}

#[test]
fn refused_call_moves_retry_at_two_five_and_ten_seconds() {
    use crate::platform::{Outputs, PLAYBACK_ROLES};
    let windows = FakePlatform::new();
    windows.set_default(&output(OURS), PLAYBACK_ROLES).unwrap();
    let app = App::with_settings(App::test_config(), remembered(), None, None);
    let mut r = Rig::with_platform(app, windows.clone(), windows.platform());
    r.windows.refuse_switches(true);
    r.app.user_config.lock().unwrap().play_calls = true;
    r.driver.look();
    let count = || windows.switches().iter().filter(|(_, roles)| roles == &[Role::Communications]).count();
    assert_eq!(count(), 1);
    for (advance, n) in [(1_500, 1), (500, 2), (2_500, 2), (500, 3), (4_500, 3), (500, 4), (60_000, 4)] {
        r.advance(advance);
        assert_eq!(count(), n);
    }
    r.app.user_config.lock().unwrap().play_calls = false;
    r.driver.look();
    r.windows.refuse_switches(false);
    r.app.user_config.lock().unwrap().play_calls = true;
    r.driver.look();
    assert_eq!(windows.calls_output(), Some(output(OURS)));
    windows.refuse_switches(true);
    r.app.user_config.lock().unwrap().play_calls = false;
    r.driver.look();
    assert_eq!(windows.calls_output(), Some(output(OURS)));
    windows.refuse_switches(false);
    r.advance(2_000);
    assert_eq!(windows.calls_output(), Some(output(SPEAKERS)));
    assert!(r.app.user_config.lock().unwrap().calls_back.is_none());
}

#[test]
fn an_update_remembers_the_separate_call_headset() {
    use crate::platform::Outputs;
    let fake = FakeRenderer::start(answer);
    let dir = std::env::temp_dir().join(format!("sts-call-headset-{}", std::process::id()));
    let path = dir.join("config.json");
    let mut r = Rig::new(&fake, UserConfig::at_path(path.clone()));
    let headset = output(HEADPHONES);
    r.windows.set_output_on(HEADPHONES, true);
    r.windows.set_default(&headset, &[Role::Communications]).unwrap();
    r.app.user_config.lock().unwrap().play_calls = true;
    r.playing();
    r.send(Command::Release { for_update: true });
    assert_eq!(r.default(), output(OURS));
    assert_eq!(r.windows.calls_output(), Some(output(OURS)));
    assert_eq!(r.windows.handbacks(), 0);
    let mut cfg = UserConfig::load_at_path(path.clone());
    assert_eq!(cfg.calls_back, Some(headset.clone()));
    cfg.play_calls = false;
    let app = App::with_settings(App::test_config(), cfg, None, None);
    let mut driver = PlaceDriver::new(app.clone(), r.windows.platform(), Arc::default(), Instant::now());
    driver.start(StartKind::AfterUpdate);
    assert_eq!(r.windows.calls_output(), Some(headset));
    assert!(UserConfig::load_at_path(path).calls_back.is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn quit_waits_for_stop_then_returns_the_roles_still_on_the_app() {
    use crate::engine::driver::Engine;
    use crate::model::port::Port;
    use crate::platform::Outputs;
    for (some, timeout, command_only) in [(false, false, false), (true, false, true), (false, true, false), (false, true, true)] {
        let (stopping, stopped) = bounded(1);
        let (resume, go) = bounded(1);
        let stops = AtomicU64::new(0);
        let fake = FakeRenderer::start(move |req| {
            if req.soap_action() == Some("Stop") && stops.fetch_add(1, Ordering::Relaxed) == 1 {
                stopping.send(()).unwrap();
                let _ = go.recv_timeout(WAIT);
            }
            answer(req)
        });
        let mut cfg = UserConfig::in_memory();
        cfg.play_calls = true;
        cfg.only_some_apps = some;
        let host = TestApp::with_speaker(&fake, cfg);
        let windows = FakePlatform::new();
        windows.set_default(&output(HEADPHONES), &[Role::Communications]).unwrap();
        let engine = Engine::start(host.app.clone(), windows.platform()).unwrap();
        engine.send(Surface::Panel, Command::Switch { place: Place::Speaker(id()), way: None });
        let end = Instant::now() + WAIT;
        while engine.snapshot().scene.situation.place_speaker() != Some(&id()) {
            assert!(Instant::now() < end);
            std::thread::yield_now();
        }
        if some {
            windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
        }
        let (done, finished) = bounded(1);
        let quit = std::thread::spawn(move || {
            if command_only {
                let outcome = engine.send(Surface::Panel, Command::Quit).wait(WAIT).unwrap();
                assert_eq!(outcome.result, Ok(Effect::Done));
            } else {
                engine.quit();
            }
            done.send(()).unwrap();
        });
        stopped.recv_timeout(WAIT).unwrap();
        assert!(finished.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(windows.default_output(), Some(output(if some { SPEAKERS } else { OURS })));
        assert_eq!(windows.calls_output(), Some(output(OURS)));
        windows.set_default(&output(HEADPHONES), &[Role::Multimedia]).unwrap();
        if timeout {
            finished.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(windows.default_for(Role::Multimedia), Some(output(HEADPHONES)));
        }
        let _ = resume.send(());
        quit.join().unwrap();
        assert!(windows.handbacks() >= 1);
        assert_eq!(windows.default_for(Role::Multimedia), Some(output(HEADPHONES)));
        assert_eq!(windows.default_output(), Some(output(SPEAKERS)));
        assert_eq!(windows.calls_output(), Some(output(if some { SPEAKERS } else { HEADPHONES })));
    }
}

#[test]
fn a_late_call_move_keeps_the_headset_until_calls_return() {
    use crate::platform::{Outputs, PLAYBACK_ROLES};
    let windows = FakePlatform::new();
    windows.set_default(&output(OURS), PLAYBACK_ROLES).unwrap();
    windows.set_default(&output(HEADPHONES), &[Role::Communications]).unwrap();
    let app = App::with_settings(App::test_config(), remembered(), None, None);
    let mut driver = PlaceDriver::new(app.clone(), windows.platform(), Arc::default(), Instant::now());
    driver.start(StartKind::Normal);
    windows.refuse_switches(true);
    app.user_config.lock().unwrap().play_calls = true;
    for advance in [0, 2_000, 3_000, 5_000, 1_000] {
        driver.skip(advance);
        driver.look();
        assert_eq!(app.user_config.lock().unwrap().calls_back, Some(output(HEADPHONES)));
        assert_eq!(windows.handback().unwrap().calls, Some(output(HEADPHONES)));
    }
    windows.refuse_switches(false);
    windows.set_default(&output(OURS), &[Role::Communications]).unwrap();
    driver.look();
    app.user_config.lock().unwrap().play_calls = false;
    driver.look();
    assert_eq!(windows.calls_output(), Some(output(HEADPHONES)));
    assert!(app.user_config.lock().unwrap().calls_back.is_none());
    driver.input(PlaceInput::Stop);
}

#[test]
fn play_on_the_paused_speaker_leaves_a_source_started_there_meanwhile() {
    const ELSE: &str = "x-sonos-spotify:spotify%3atrack%3a1";
    let fake = FakeRenderer::start(|req| match req.soap_action() {
        Some("GetMediaInfo") => Reply::soap_ok(AV_TRANSPORT, "GetMediaInfo", &[("CurrentURI", ELSE)]),
        _ => answer(req),
    });
    let mut r = Rig::new(&fake, UserConfig::in_memory());
    r.pick();
    r.settle();
    r.windows.app_plays("Game", OURS, Some(0.5));
    r.driver.look();
    for _ in 0..4 { r.advance(250); }
    // Paused at Den, and someone starts another source there before the
    // app has heard of it.
    r.app.note_transport(crate::gena::TransportChange { state: Some("PAUSED_PLAYBACK".into()), uri: None, title: None });
    r.driver.look();
    assert!(r.driver.situation().standing.contains(&Standing::PausedAtSpeaker { speaker: id() }));
    let before = fake.soap_actions().len();
    r.driver.command(Surface::Panel, &Command::PlayOnSpeaker(id())).unwrap();
    r.settle();
    let actions = fake.soap_actions();
    let after = &actions[before..];
    assert!(after.iter().any(|a| a == "GetMediaInfo"), "{after:?}");
    assert!(!after.iter().any(|a| ["SetAVTransportURI", "Play", "Stop"].contains(&a.as_str())), "the other source is left as it is: {after:?}");
    // As when Den says it plays something else: the sound goes on from this
    // PC, and the note says why.
    let sit = r.driver.situation();
    assert_eq!(sit.place_speaker(), None);
    assert!(matches!(sit.note.map(|n| n.cause), Some(Cause::PlayingElse { .. })));
}

#[test]
fn play_on_the_paused_speaker_resumes_our_uri_and_reconnects_when_needed() {
    for (owns, refuse_play, reconnects) in [(true, false, false), (true, true, true)] {
        let uri = Mutex::new(String::new());
        let refuse = Arc::new(AtomicBool::new(false));
        let refusal = refuse.clone();
        let fake = FakeRenderer::start(move |req| {
            match req.soap_action() {
                Some("SetAVTransportURI") => *uri.lock().unwrap() = req.soap_arg("CurrentURI").unwrap(),
                Some("GetMediaInfo") => {
                    let held = uri.lock().unwrap();
                    let current = if owns { held.as_str() } else { "other-source" };
                    return Reply::soap_ok(AV_TRANSPORT, "GetMediaInfo", &[("CurrentURI", current)]);
                }
                Some("Play") if refusal.swap(false, Ordering::Relaxed) => return Reply::soap_fault(701, "Not available"),
                _ => {}
            }
            answer(req)
        });
        let mut r = Rig::new(&fake, UserConfig::in_memory());
        r.pick();
        r.settle();
        r.windows.app_plays("Game", OURS, Some(0.5));
        r.driver.look();
        for _ in 0..4 { r.advance(250); }
        r.app.note_transport(crate::gena::TransportChange { state: Some("PAUSED_PLAYBACK".into()), uri: None, title: None });
        r.driver.look();
        let before = fake.soap_actions().len();
        refuse.store(refuse_play, Ordering::Relaxed);
        r.driver.command(Surface::Phone, &Command::PlayOnSpeaker(id())).unwrap();
        r.settle();
        let actions = fake.soap_actions();
        let after = &actions[before..];
        let check = after.iter().position(|a| a == "GetMediaInfo").unwrap();
        let set = after.iter().position(|a| a == "SetAVTransportURI");
        let play = after.iter().rposition(|a| a == "Play").unwrap();
        assert!(check < play);
        assert_eq!(set.is_some(), reconnects, "{after:?}");
        if let Some(set) = set {
            assert!(check < set && set < play);
            if !owns { assert!(!after[..set].iter().any(|a| a == "Play")); }
        }
        assert!(!r.driver.situation().standing.contains(&Standing::PausedAtSpeaker { speaker: id() }));
    }
}
