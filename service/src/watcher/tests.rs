use super::*;

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn facts(ended: Ended, since_restart: Option<u64>) -> Facts {
    Facts { ended, session_ending: false, another_copy: false, since_restart: since_restart.map(Duration::from_secs), recent_ends: 1 }
}

/// A port the app was told to use and can't have, as the stream server
/// says it.
const PORT_SAID: &str =
    "Port 5901, which --port asks for, is in use by another program. Close that program, or choose another port with --port.";

fn port() -> StartFailure {
    StartFailure::Port { port: 5901, said: PORT_SAID.into() }
}
const STOPPED: Step = Step::GiveUp(Say::Stopped);

#[test]
fn an_announced_end_is_never_followed_by_a_start() {
    for since in [None, Some(5), Some(500)] {
        assert_eq!(decide(&facts(Ended::Announced, since)), Step::Leave);
    }
}

#[test]
fn a_first_unannounced_crash_starts_the_app_again() {
    assert_eq!(decide(&facts(Ended::Stopped, None)), Step::StartAgain);
    // A copy started again that ran for more than a minute is started
    // again too.
    assert_eq!(decide(&facts(Ended::Stopped, Some(61))), Step::StartAgain);
    assert_eq!(decide(&facts(Ended::Stopped, Some(3600))), Step::StartAgain);
}

#[test]
fn a_copy_that_stops_again_within_a_minute_of_its_restart_is_given_up() {
    for s in [0, 1, 30, 59] {
        assert_eq!(decide(&facts(Ended::Stopped, Some(s))), STOPPED, "{s} s");
    }
}

#[test]
fn crashes_that_come_back_now_and_then_are_given_up_on_the_third_within_ten_minutes() {
    let mut f = facts(Ended::Stopped, Some(70));
    f.recent_ends = 2;
    assert_eq!(decide(&f), Step::StartAgain);
    f.recent_ends = 3;
    assert_eq!(decide(&f), STOPPED);
}

#[test]
fn a_kill_is_not_an_error_and_is_never_followed_by_a_start() {
    for since in [None, Some(5), Some(500)] {
        assert_eq!(decide(&facts(Ended::Killed, since)), Step::HandBack);
    }
}

#[test]
fn a_start_that_fails_is_never_tried_again() {
    // The person's own start: the window says why.
    assert_eq!(decide(&facts(Ended::CouldntStart(port()), None)), Step::CouldntStart(port()));
    // A copy the watcher started: it gives up, however long since.
    assert_eq!(decide(&facts(Ended::CouldntStart(port()), Some(5))), STOPPED);
    assert_eq!(decide(&facts(Ended::CouldntStart(StartFailure::Other), Some(500))), STOPPED);
    // One that never said it runs: the couldn't-start window.
    assert_eq!(
        decide(&facts(Ended::CouldntStart(StartFailure::NotReady), Some(20))),
        Step::GiveUp(Say::CouldntStart(StartFailure::NotReady))
    );
    // Graphics that can't draw the windows: said as that, also for a copy
    // the watcher started, where "stopped" would offer to start it again.
    let graphics = StartFailure::Graphics;
    assert_eq!(decide(&facts(Ended::CouldntStart(graphics.clone()), None)), Step::CouldntStart(graphics.clone()));
    assert_eq!(decide(&facts(Ended::CouldntStart(graphics.clone()), Some(1))), Step::GiveUp(Say::CouldntStart(graphics)));
}

#[test]
fn graphics_that_cant_draw_the_windows_are_told_from_other_window_errors() {
    let e = anyhow::Error::new(crate::shell::GraphicsCantDraw).context("the windows couldn't start: egui_glow requires opengl 2.0+");
    assert_eq!(start_failure(&e), StartFailure::Graphics);
    assert_eq!(start_failure(&anyhow::anyhow!("the windows couldn't start: the display is unavailable")), StartFailure::Other);
    let w = window_text(Lang::English, &Window::CouldntStart { why: StartFailure::Graphics, sound: SoundAfter::NoOutput }, String::new());
    assert_eq!(
        w.content,
        "This PC’s graphics can’t draw the app’s windows. A graphics driver from the maker of the PC or of its graphics card usually fixes this; in a virtual machine, turn on 3D acceleration."
    );
}

#[test]
fn nothing_is_started_while_windows_ends_the_session_or_another_copy_runs() {
    for ended in [Ended::Stopped, Ended::CouldntStart(port()), Ended::Killed] {
        let mut f = facts(ended.clone(), None);
        f.session_ending = true;
        assert_eq!(decide(&f), Step::Leave);
        let mut f = facts(ended, Some(5));
        f.another_copy = true;
        assert_eq!(decide(&f), Step::Leave);
    }
}

fn record(kind: EndKind) -> EndRecord {
    EndRecord { pid: 7, kind, message: "m".into(), at: None, version: "1".into(), commit: None, stack: None, time: 1, gave_up: false }
}

fn ending(announced: bool, exit_code: Option<u32>, record: Option<EndRecord>) -> Ending {
    Ending { pid: 7, announced, not_ready: false, exit_code, record }
}

#[test]
fn an_end_is_told_by_the_event_what_the_copy_wrote_and_how_windows_ended_it() {
    assert_eq!(ending(true, Some(0xC000_0409), Some(record(EndKind::Panic))).kind(), Ended::Announced);
    assert_eq!(ending(false, Some(0xC000_0409), Some(record(EndKind::Panic))).kind(), Ended::Stopped);
    assert_eq!(ending(false, Some(1), Some(record(EndKind::Error))).kind(), Ended::Stopped);
    assert_eq!(ending(false, Some(1), Some(record(EndKind::CouldntStart(port())))).kind(), Ended::CouldntStart(port()));
    // A fault Windows ended it for, without a record.
    for code in [0xC000_0005, 0xC000_00FD, 0xC000_0409, 0xC000_0374] {
        assert_eq!(ending(false, Some(code), None).kind(), Ended::Stopped, "{code:#x}");
    }
    // What Task Manager, taskkill /F and Stop-Process leave, and Ctrl+C.
    for code in [1, 0xFFFF_FFFF, 0, 0xC000_013A, 0x4001_0004] {
        assert_eq!(ending(false, Some(code), None).kind(), Ended::Killed, "{code:#x}");
    }
    assert_eq!(ending(false, None, None).kind(), Ended::Killed);
    let mut late = ending(false, Some(1), None);
    late.not_ready = true;
    assert_eq!(late.kind(), Ended::CouldntStart(StartFailure::NotReady));
}

#[test]
fn only_windows_own_error_statuses_count_as_faults() {
    assert!(failure_status(0xC000_0005));
    assert!(failure_status(0xC000_0409));
    assert!(!failure_status(0xFFFF_FFFF), "a customer code: Stop-Process");
    assert!(!failure_status(0xE000_0001), "a customer code");
    assert!(!failure_status(1));
    assert!(!failure_status(0x8000_0003), "a warning");
    assert!(!failure_status(0xC000_013A), "Ctrl+C or a closing console");
}

#[test]
fn an_announced_end_makes_a_crash_hand_the_sound_back_itself_until_withdrawn() {
    assert!(takes_over(true, false));
    assert!(!takes_over(true, true), "the watcher leaves after an announced end");
    assert!(!takes_over(false, false), "no watcher alive");
    let notice = EndNotice::new();
    assert!(!notice.announced());
    assert!(notice.announce());
    assert!(notice.announced());
    assert!(notice.withdraw(), "an update that didn't happen takes it back");
    assert!(!notice.announced());
    assert!(!notice.withdraw(), "nothing to withdraw");
    // After an error, an announcement can't hide it.
    notice.fail();
    assert!(!notice.announce());
    assert!(!notice.announced());
}

#[test]
fn a_copy_started_again_keeps_the_place_and_starts_in_the_tray() {
    assert_eq!(restart_args(&os(&[])), os(&["--startup"]));
    assert_eq!(restart_args(&os(&["--startup"])), os(&["--startup"]), "never twice: the command line would be refused");
    assert_eq!(
        restart_args(&os(&["--port", "5902", "--player", "Kitchen", "--no-tray", "--player=Den", "--web"])),
        os(&["--port", "5902", "--no-tray", "--web", "--startup"])
    );
    // A copy started again is never told to switch, nor given old handles.
    assert_eq!(restart_args(&os(&["--restarted", "12", "34", "56", "--source", "sine"])), os(&["--source", "sine", "--startup"]));
}

#[test]
fn start_it_again_opens_the_window_as_a_persons_start_does() {
    assert_eq!(fresh_args(&os(&["--startup", "--player", "Kitchen", "--bind", "127.0.0.1"])), os(&["--bind", "127.0.0.1"]));
    assert_eq!(fresh_args(&os(&[])), os(&[]));
}

fn line(args: &[&str]) -> String {
    let mut out = Vec::new();
    for a in args {
        append_arg(&mut out, &a.encode_utf16().collect::<Vec<_>>());
    }
    String::from_utf16(&out).unwrap()
}

#[test]
fn a_command_line_reads_back_as_the_arguments_it_was_made_of() {
    assert_eq!(line(&["--port", "5901"]), "--port 5901");
    assert_eq!(line(&[r"C:\Program Files\Stream To Speaker\stream-to-speaker.exe", "--startup"]),
        r#""C:\Program Files\Stream To Speaker\stream-to-speaker.exe" --startup"#);
    assert_eq!(line(&[""]), r#""""#);
    assert_eq!(line(&["Living Room"]), r#""Living Room""#);
    assert_eq!(line(&[r#"say "hi""#]), r#""say \"hi\"""#);
    // Backslashes count only before a quote and at the closing quote.
    assert_eq!(line(&[r"D:\a b\"]), r#""D:\a b\\""#);
    assert_eq!(line(&[r#"a\"b c"#]), r#""a\\\"b c""#);
    assert_eq!(line(&[r"plain\path"]), r"plain\path");
}

fn on(output: &str, moved: bool) -> SoundAfter {
    SoundAfter::On { output: output.into(), moved }
}

#[test]
fn the_window_after_a_give_up_says_what_the_design_says() {
    let en = Lang::English;
    let w = window_text(en, &Window::Stopped { sound: on("Speakers", true) }, "d".into());
    assert_eq!(w.title, "Stream To Speaker stopped");
    assert_eq!(w.main, "Stream To Speaker stopped because of an error.");
    assert_eq!(w.content, "This PC’s sound is on Speakers.");
    assert_eq!(w.buttons, vec![(Choice::StartAgain, "Start it again".to_string()), (Choice::Close, "Close".to_string())]);
    assert_eq!(w.default, Choice::StartAgain, "Enter starts it again");
    assert_eq!(w.start_again_question.as_deref(), Some("Start Stream To Speaker again?"));
    assert_eq!((w.show_details.as_str(), w.hide_details.as_str()), ("Show details", "Hide details"));
    assert_eq!(w.copy_link.as_deref(), Some("Copy details"));
    assert_eq!(w.log_folder, "Open the log folder");
    assert_eq!(w.details, "d");
    let w = window_text(en, &Window::Stopped { sound: SoundAfter::MayBeOnApp }, String::new());
    assert_eq!(w.content, "This PC’s sound may still be going to the Stream To Speaker output device. Start the app again, or choose another output device in Windows’ sound settings.");
    // A PC with no output at all, not even the app's: the panel's words.
    let w = window_text(en, &Window::Stopped { sound: SoundAfter::NoOutput }, String::new());
    assert_eq!(w.content, "This PC has nothing to play on right now.");
}

#[test]
fn the_window_after_a_failed_start_says_why_and_where_the_sound_is_only_when_it_had_to_move() {
    let en = Lang::English;
    let w = window_text(en, &Window::CouldntStart { why: port(), sound: on("Speakers", false) }, "d".into());
    assert_eq!(w.title, "Stream To Speaker");
    assert_eq!(w.main, "Stream To Speaker couldn’t start.");
    // The stream server's own sentence for it.
    assert_eq!(w.content, PORT_SAID);
    assert_eq!(w.buttons, vec![(Choice::CopyDetails, "Copy details".to_string()), (Choice::Close, "Close".to_string())]);
    assert_eq!(w.default, Choice::Close, "Enter closes it: Copy details may be off once used");
    assert_eq!(w.start_again_question, None);
    assert_eq!(w.copy_link, None, "the button copies");
    let w = window_text(en, &Window::CouldntStart { why: port(), sound: on("Headphones", true) }, String::new());
    assert_eq!(w.content, format!("{PORT_SAID} This PC’s sound is on Headphones."));
    // Its own sentence for Windows still on the app's output: the window
    // has no Start it again.
    let w = window_text(en, &Window::CouldntStart { why: StartFailure::Other, sound: SoundAfter::MayBeOnApp }, String::new());
    assert_eq!(
        w.content,
        "The details say what went wrong. This PC’s sound may still be going to the Stream To Speaker output device. Choose another output device in Windows’ sound settings."
    );
    assert!(!w.content.contains("Start it again"));
    let w = window_text(en, &Window::CouldntStart { why: port(), sound: SoundAfter::NoOutput }, String::new());
    assert_eq!(w.content, PORT_SAID);
    let w = window_text(en, &Window::CouldntStart { why: StartFailure::NotReady, sound: on("Speakers", true) }, String::new());
    assert_eq!(w.content, "It didn’t finish starting within 20 seconds. This PC’s sound is on Speakers.");
}

#[test]
fn the_details_list_each_end_with_its_time() {
    let en = Lang::English;
    let panic = EndRecord {
        pid: 9,
        kind: EndKind::Panic,
        message: "called `Option::unwrap()` on a `None` value".into(),
        at: Some(r"src\engine\place.rs:123:5".into()),
        version: "0.1.10".into(),
        commit: None,
        stack: Some("0x1a2b3c 0x1a2a10".into()),
        time: 1,
        gave_up: false,
    };
    let seen = [
        SeenEnd { time: "2026-11-28 21:13:40".into(), what: What::Exit(Some(0xC000_0005)) },
        SeenEnd { time: "2026-11-28 21:14:07".into(), what: What::Record(panic) },
        SeenEnd { time: "2026-11-28 21:14:09".into(), what: What::NotStarted("the program file is missing".into()) },
    ];
    let text = details_of_build(en, &seen, Some("0123abc"));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("Stream To Speaker {}, built from commit 0123abc", crate::display_version()));
    let full = details_of_build(en, &seen, Some("63948f225f8e65e80f2db0805e19fe95b323ee23"));
    assert_eq!(full.lines().next().unwrap(), format!("Stream To Speaker {}, built from commit 63948f225f8e", crate::display_version()));
    let local = details_of_build(en, &seen, None);
    assert_eq!(local.lines().next().unwrap(), format!("Stream To Speaker {}", crate::display_version()), "a build that doesn't say");
    assert_eq!(lines[1], "2026-11-28 21:13:40 · Exit code 0xC0000005 (access violation)");
    assert_eq!(lines[2], r"2026-11-28 21:14:07 · called `Option::unwrap()` on a `None` value (at src\engine\place.rs:123:5)");
    assert_eq!(lines[3], "Stack, as offsets into the program: 0x1a2b3c 0x1a2a10");
    assert_eq!(lines[4], "2026-11-28 21:14:09 · Couldn’t be started again: the program file is missing");
    assert_eq!(lines.len(), 5);
}

#[test]
fn the_give_up_record_keeps_what_the_last_copy_wrote() {
    let en = Lang::English;
    let panic = EndRecord {
        pid: 9,
        kind: EndKind::Panic,
        message: "boom".into(),
        at: Some("src\\x.rs:1:1 in thread main".into()),
        version: "0.1.10".into(),
        commit: Some("abc".into()),
        stack: Some("0x10".into()),
        time: 1,
        gave_up: false,
    };
    let kept = gave_up_record(en, &SeenEnd { time: "t".into(), what: What::Record(panic.clone()) }, 9, 50);
    assert_eq!(kept, EndRecord { time: 50, gave_up: true, ..panic });
    let kept = gave_up_record(en, &SeenEnd { time: "t".into(), what: What::Exit(Some(1)) }, 4, 50);
    assert_eq!((kept.pid, kept.kind, kept.message.as_str(), kept.gave_up), (4, EndKind::Error, "Exit code 1", true));
}

#[test]
fn exit_codes_read_as_windows_writes_them() {
    assert_eq!(exit_code_text(Some(1)), "1");
    assert_eq!(exit_code_text(Some(0xFFFF_FFFF)), "0xFFFFFFFF");
    assert_eq!(exit_code_text(Some(0xC000_0409)), "0xC0000409 (the program stopped itself)");
    assert_eq!(exit_code_text(None), "unknown");
}

#[test]
fn the_next_start_begins_on_this_pc_after_a_give_up_even_when_started_again() {
    let r = |gave_up| EndRecord { gave_up, ..record(EndKind::Panic) };
    assert_eq!(previous_from(false, None), Previous::Ordinary);
    assert_eq!(previous_from(false, Some(&r(false))), Previous::Ordinary);
    assert_eq!(previous_from(false, Some(&r(true))), Previous::GaveUp);
    assert_eq!(previous_from(true, None), Previous::Restarted);
    assert_eq!(previous_from(true, Some(&r(false))), Previous::Restarted);
    // A start after a give-up that ended before acting on it, and was
    // started again: still on this PC.
    assert_eq!(previous_from(true, Some(&r(true))), Previous::GaveUp);
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sts-watcher-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join(RECORD_FILE)
}

#[test]
fn a_give_up_stays_on_record_until_a_start_has_acted_on_it() {
    let path = temp("carry");
    let base = EndRecord { gave_up: true, ..record(EndKind::Panic) };
    write_record_at(&path, base.clone());
    assert_eq!(read_record_at(&path), Some(base.clone()));
    // A start after the give-up that couldn't start writes its own end,
    // and the give-up stays for the next start.
    let failed = EndRecord { pid: 2, kind: EndKind::CouldntStart(port()), message: "bind".into(), gave_up: false, ..base.clone() };
    write_record_at(&path, failed);
    let read = read_record_at(&path).unwrap();
    assert_eq!((read.pid, read.gave_up), (2, true));
    // An unreadable record counts as none.
    std::fs::write(&path, b"{not json").unwrap();
    assert_eq!(read_record_at(&path), None);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn only_the_stream_servers_typed_error_reads_as_a_port_the_app_cant_have() {
    // The wording alone means nothing: an error that only reads like a port
    // that's taken is told in the details (the server's own errors are
    // checked in http_server's tests).
    let like = anyhow::anyhow!(
        "Port 5901, which --port asks for, is in use by another program. Close that program, or choose another port \
         with --port. Details: Address already in use (os error 98)"
    );
    assert_eq!(start_failure(&like), StartFailure::Other);
    let old = anyhow::anyhow!("HTTP server bind 0.0.0.0:5901 failed: in use (os error 10048)");
    assert_eq!(start_failure(&old.context("starting the stream server")), StartFailure::Other);
    assert_eq!(start_failure(&anyhow::anyhow!("the driver is missing")), StartFailure::Other);
}

// ---------------------------------------------------------------------------
// The loop, over a Windows that plays its part
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeWindows {
    /// The ends to come, each with how long the copy ran before it.
    ends: Vec<(u64, Ending)>,
    clock: Duration,
    session_ending: bool,
    another_copy: bool,
    /// A copy of the app starts while the sound is being handed back.
    copy_starts_during_hand_back: bool,
    start_fails: bool,
    sound: Option<SoundAfter>,
    choice: Option<Choice>,
    /// What the watcher did, in order.
    did: Vec<String>,
    shown: Vec<WindowText>,
    kept: Vec<EndRecord>,
}

impl FakeWindows {
    fn with_ends(ends: Vec<(u64, Ending)>) -> Self {
        FakeWindows { ends, ..Default::default() }
    }
}

fn crash(pid: u32) -> Ending {
    Ending { pid, announced: false, not_ready: false, exit_code: Some(0xC000_0409), record: None }
}

fn panic_end(pid: u32) -> Ending {
    Ending { record: Some(EndRecord { pid, ..record(EndKind::Panic) }), ..crash(pid) }
}

fn kill(pid: u32) -> Ending {
    Ending { pid, announced: false, not_ready: false, exit_code: Some(1), record: None }
}

fn quit(pid: u32) -> Ending {
    Ending { pid, announced: true, not_ready: false, exit_code: Some(0), record: None }
}

fn not_ready(pid: u32) -> Ending {
    Ending { pid, announced: false, not_ready: true, exit_code: Some(1), record: None }
}

fn couldnt_start(pid: u32) -> Ending {
    let record = EndRecord {
        pid,
        kind: EndKind::CouldntStart(port()),
        message: "HTTP server bind 0.0.0.0:5901 failed".into(),
        ..record(EndKind::Panic)
    };
    Ending { pid, announced: false, not_ready: false, exit_code: Some(1), record: Some(record) }
}

impl Host for FakeWindows {
    fn wait_for_end(&mut self) -> Ending {
        assert!(!self.ends.is_empty(), "waited for an end that never comes: {:?}", self.did);
        let (ran, ending) = self.ends.remove(0);
        self.clock += Duration::from_secs(ran);
        self.did.push(format!("end {}", ending.pid));
        ending
    }
    fn pause(&mut self, d: Duration) {
        self.clock += d;
        self.did.push(format!("pause {}", d.as_secs()));
    }
    fn now(&self) -> Duration {
        self.clock
    }
    fn local_time(&self) -> String {
        format!("t+{}", self.clock.as_secs())
    }
    fn session_ending(&self) -> bool {
        self.session_ending
    }
    fn another_copy_runs(&self) -> bool {
        self.another_copy
    }
    fn start_again(&mut self) -> Result<(), String> {
        self.did.push("start again".into());
        if self.start_fails { Err("the program file is missing".into()) } else { Ok(()) }
    }
    fn hand_back(&mut self) -> Option<SoundAfter> {
        self.did.push("hand back".into());
        if self.copy_starts_during_hand_back {
            self.another_copy = true;
            return None;
        }
        Some(self.sound.clone().unwrap_or(SoundAfter::On { output: "Speakers".into(), moved: true }))
    }
    fn keep(&mut self, record: &EndRecord) {
        self.did.push("keep".into());
        self.kept.push(record.clone());
    }
    fn show(&mut self, text: &WindowText) -> Choice {
        self.did.push(format!("show {}", text.main));
        self.shown.push(text.clone());
        self.choice.unwrap_or(Choice::Close)
    }
    fn start_fresh(&mut self) {
        self.did.push("start fresh".into());
    }
    fn log(&mut self, _: &str) {}
}

fn run(fake: &mut FakeWindows) -> Vec<String> {
    watch(fake, Lang::English);
    fake.did.clone()
}

const SHOW_STOPPED: &str = "show Stream To Speaker stopped because of an error.";
const SHOW_COULDNT: &str = "show Stream To Speaker couldn’t start.";

#[test]
fn a_clean_requested_restart_opens_one_fresh_copy_unless_windows_or_another_copy_took_over() {
    let ending = Ending { exit_code: Some(RESTART_EXIT_CODE as u32), ..quit(3) };
    for (session_ending, another_copy, starts) in [(false, false, true), (true, false, false), (false, true, false)] {
        let mut w = FakeWindows::with_ends(vec![(10, ending.clone())]);
        w.session_ending = session_ending;
        w.another_copy = another_copy;
        assert_eq!(run(&mut w).contains(&"start fresh".to_string()), starts);
    }
}

#[test]
fn crash_handback_restores_each_owned_role_and_keeps_new_windows_choices() {
    use crate::platform::{fake::{FakePlatform, HEADPHONES, MONITOR, OURS, SPEAKERS}, Handback, HandbackPlan, Outputs, PcOutputId, ALL_ROLES};
    let windows = FakePlatform::new();
    windows.set_output_on(MONITOR, true);
    let settings = serde_json::json!({
        "playback_back": { "console": SPEAKERS, "multimedia": MONITOR },
        "sound_place": { "last_outputs": [HEADPHONES] }, "calls_back": HEADPHONES
    });
    for &manual in ALL_ROLES {
        windows.choose_in_windows(OURS);
        windows.set_default(&PcOutputId::new(OURS), ALL_ROLES).unwrap();
        windows.set_default(&PcOutputId::new(HEADPHONES), &[manual]).unwrap();
        let (last, saved, calls) = saved_outputs(&settings);
        windows.prepare(&HandbackPlan::for_outputs(&*windows, &last, saved, calls, String::new()));
        windows.hand_back_now();
        for (&role, original) in ALL_ROLES.iter().zip([SPEAKERS, MONITOR, HEADPHONES]) {
            let expected = if role == manual { HEADPHONES } else { original };
            assert_eq!(windows.default_for(role), Some(PcOutputId::new(expected)));
        }
    }
}

#[test]
fn giving_up_returns_calls_to_the_saved_headset_when_it_is_present() {
    use crate::platform::{fake::{FakePlatform, HEADPHONES, OURS, SPEAKERS}, Handback, HandbackPlan, Outputs, PcOutputId};
    let windows = FakePlatform::new();
    for present in [true, false] {
        windows.choose_in_windows(OURS);
        windows.set_output_on(HEADPHONES, present);
        let settings = serde_json::json!({ "sound_place": { "last_outputs": [SPEAKERS] }, "calls_back": HEADPHONES });
        let (playback, original, calls) = saved_outputs(&settings);
        let plan = HandbackPlan::for_outputs(&*windows, &playback, original, calls, String::new());
        windows.prepare(&plan);
        windows.hand_back_now();
        assert_eq!(windows.default_output(), Some(PcOutputId::new(SPEAKERS)));
        assert_eq!(windows.calls_output(), Some(PcOutputId::new(if present { HEADPHONES } else { SPEAKERS })));
    }
}

#[test]
fn quitting_ends_the_watcher_without_a_start() {
    let mut w = FakeWindows::with_ends(vec![(300, quit(1))]);
    assert_eq!(run(&mut w), ["end 1"]);
}

#[test]
fn a_crash_starts_the_app_again_after_the_grace_and_a_second_soon_after_gives_up() {
    let mut w = FakeWindows::with_ends(vec![(300, panic_end(1)), (20, crash(2))]);
    let did = run(&mut w);
    assert_eq!(did, ["end 1", "pause 2", "start again", "end 2", "pause 2", "hand back", "keep", SHOW_STOPPED]);
    assert_eq!(w.shown[0].content, "This PC’s sound is on Speakers.");
    // The next start begins on this PC.
    assert!(w.kept[0].gave_up && w.kept[0].pid == 2);
    // The details name both ends.
    assert_eq!(w.shown[0].details.lines().count(), 3, "{}", w.shown[0].details);
}

#[test]
fn a_restart_that_loses_the_instance_claim_shows_why_and_leaves_the_sound_alone() {
    for (code, reason) in [(INSTANCE_BUSY_EXIT, "Another copy"), (INSTANCE_CLOSING_EXIT, "still closing")] {
        let blocked = Ending { exit_code: Some(code as u32), ..kill(2) };
        let mut w = FakeWindows::with_ends(vec![(300, crash(1)), (1, blocked)]);
        assert_eq!(run(&mut w), ["end 1", "pause 2", "start again", "end 2", "pause 2", SHOW_COULDNT]);
        assert!(w.shown[0].content.contains(reason));
    }
}

#[test]
fn a_kill_gives_the_sound_back_quietly_and_starts_nothing() {
    let mut w = FakeWindows::with_ends(vec![(300, kill(1))]);
    let did = run(&mut w);
    assert_eq!(did, ["end 1", "pause 2", "hand back", "keep"]);
    assert!(w.shown.is_empty(), "no window for an end a person made");
    assert!(w.kept[0].gave_up, "the next start begins on this PC, as after Quit");
    // Also a copy that the watcher had started again.
    let mut w = FakeWindows::with_ends(vec![(300, crash(1)), (10, kill(2))]);
    assert_eq!(&run(&mut w)[3..], ["end 2", "pause 2", "hand back", "keep"]);
}

#[test]
fn the_minute_runs_from_the_restart_and_holds_across_restarts() {
    // Crashes 90 s after each restart: started again, until the third end
    // within ten minutes.
    let mut w = FakeWindows::with_ends(vec![(10, crash(1)), (90, crash(2)), (90, crash(3))]);
    let did = run(&mut w);
    assert_eq!(did.iter().filter(|d| *d == "start again").count(), 2);
    assert_eq!(did.last().unwrap(), SHOW_STOPPED);
    // Far enough apart, they go on being started again.
    let mut w = FakeWindows::with_ends(vec![(10, crash(1)), (400, crash(2)), (400, crash(3)), (400, crash(4)), (1, quit(5))]);
    let did = run(&mut w);
    assert_eq!(did.iter().filter(|d| *d == "start again").count(), 4);
    assert_eq!(did.last().unwrap(), "end 5");
    // The grace counts toward the restart's minute only from the start on.
    let mut w = FakeWindows::with_ends(vec![(10, crash(1)), (61, crash(2)), (1, quit(3))]);
    let did = run(&mut w);
    assert_eq!(did.iter().filter(|d| *d == "start again").count(), 2);
    assert_eq!(did.last().unwrap(), "end 3");
}

#[test]
fn the_details_keep_only_the_latest_ends() {
    let mut ends: Vec<(u64, Ending)> = (1..=10).map(|pid| (700, crash(pid))).collect();
    ends.push((5, crash(11)));
    let mut w = FakeWindows::with_ends(ends);
    run(&mut w);
    // The version line and the latest ends.
    assert_eq!(w.shown[0].details.lines().count(), 1 + ENDS_IN_DETAILS, "{}", w.shown[0].details);
}

#[test]
fn a_persons_start_that_fails_says_why_and_is_not_tried_again() {
    let mut w = FakeWindows::with_ends(vec![(0, couldnt_start(1))]);
    w.sound = Some(SoundAfter::On { output: "Speakers".into(), moved: false });
    let did = run(&mut w);
    assert_eq!(did, ["end 1", "pause 2", "hand back", SHOW_COULDNT]);
    assert!(w.kept.is_empty(), "the place stays as it was");
    assert_eq!(w.shown[0].content, PORT_SAID);
}

#[test]
fn a_copy_started_again_that_cant_start_gives_up() {
    let mut w = FakeWindows::with_ends(vec![(400, crash(1)), (600, couldnt_start(2))]);
    let did = run(&mut w);
    assert_eq!(&did[did.len() - 3..], ["hand back", "keep", SHOW_STOPPED]);
}

#[test]
fn a_copy_started_again_that_never_says_it_runs_is_given_up_with_the_couldnt_start_window() {
    let mut w = FakeWindows::with_ends(vec![(400, crash(1)), (20, not_ready(2))]);
    let did = run(&mut w);
    assert_eq!(&did[did.len() - 3..], ["hand back", "keep", SHOW_COULDNT]);
    assert_eq!(w.shown[0].content, "It didn’t finish starting within 20 seconds. This PC’s sound is on Speakers.");
    // The details say the watcher ended it, not an exit code.
    assert!(w.shown[0].details.ends_with("· It didn’t finish starting within 20 seconds."), "{}", w.shown[0].details);
}

/// The rule: a copy started again that didn't say it runs is recorded as
/// ended only once its process's exit is confirmed, whatever Windows said
/// to the request to end it.
#[test]
fn a_copy_told_to_end_has_ended_only_when_its_exit_is_confirmed() {
    for asked in [true, false] {
        for exited in [true, false] {
            let unready = Unready::of(asked, exited);
            assert_eq!(unready.ended(), exited, "Windows took the request: {asked}; its process has ended: {exited}");
        }
    }
    // Told to end and not gone yet: its end is waited for, and is the
    // watcher's doing when it comes (the window says it didn't start).
    assert_eq!(Unready::of(true, false), Unready::ToldToEnd);
    assert!(Unready::ToldToEnd.by_the_watcher());
    // Windows wouldn't end it: it runs on and is watched like any copy;
    // however it ends later, that end is its own.
    assert_eq!(Unready::of(false, false), Unready::Runs);
    assert!(!Unready::Runs.by_the_watcher());
    // Gone at the deadline, whether or not Windows still took the request.
    assert_eq!((Unready::of(true, true), Unready::of(false, true)), (Unready::Ended, Unready::Ended));
    assert!(Unready::Ended.by_the_watcher());
}

#[test]
fn an_app_that_cant_be_started_again_gives_up_and_says_why() {
    let mut w = FakeWindows::with_ends(vec![(400, crash(1))]);
    w.start_fails = true;
    let did = run(&mut w);
    assert_eq!(did, ["end 1", "pause 2", "start again", "hand back", "keep", SHOW_STOPPED]);
    assert!(w.shown[0].details.contains("Couldn’t be started again: the program file is missing"), "{}", w.shown[0].details);
}

#[test]
fn nothing_happens_when_the_session_ends_or_another_copy_took_over() {
    let mut w = FakeWindows::with_ends(vec![(400, crash(1))]);
    w.session_ending = true;
    assert_eq!(run(&mut w), ["end 1", "pause 2"]);
    let mut w = FakeWindows::with_ends(vec![(400, crash(1))]);
    w.another_copy = true;
    assert_eq!(run(&mut w), ["end 1", "pause 2"]);
}

#[test]
fn a_copy_a_person_starts_during_the_give_up_keeps_its_sound_and_sees_no_window() {
    for ends in [vec![(400, crash(1)), (5, crash(2))], vec![(300, kill(1))], vec![(0, couldnt_start(1))]] {
        let mut w = FakeWindows::with_ends(ends);
        w.copy_starts_during_hand_back = true;
        let did = run(&mut w);
        assert_eq!(did.last().unwrap(), "hand back", "{did:?}");
        assert!(w.kept.is_empty() && w.shown.is_empty());
    }
}

#[test]
fn start_it_again_starts_a_copy_as_a_person_does() {
    let mut w = FakeWindows::with_ends(vec![(300, crash(1)), (5, crash(2))]);
    w.choice = Some(Choice::StartAgain);
    assert_eq!(run(&mut w).last().unwrap(), "start fresh");
    // Close starts nothing.
    let mut w = FakeWindows::with_ends(vec![(300, crash(1)), (5, crash(2))]);
    assert!(!run(&mut w).contains(&"start fresh".to_string()));
}

#[test]
fn windows_couldnt_be_put_on_the_pcs_own_output_the_window_says_so() {
    let mut w = FakeWindows::with_ends(vec![(300, crash(1)), (5, crash(2))]);
    w.sound = Some(SoundAfter::MayBeOnApp);
    run(&mut w);
    assert!(w.shown[0].content.starts_with("This PC’s sound may still be going to the Stream To Speaker output device."));
}

/// Every word of the watcher's windows, for the check that no sentence is
/// unused.
pub(crate) fn say_everything() {
    let en = Lang::English;
    window_text(en, &Window::InstanceBusy { closing: false }, String::new());
    for sound in [SoundAfter::On { output: "Speakers".into(), moved: true }, SoundAfter::MayBeOnApp, SoundAfter::NoOutput] {
        window_text(en, &Window::Stopped { sound: sound.clone() }, String::new());
        for why in [port(), StartFailure::NotReady, StartFailure::Graphics, StartFailure::Other] {
            window_text(en, &Window::CouldntStart { why, sound: sound.clone() }, String::new());
        }
    }
    for closing in [false, true] {
        window_text(en, &Window::InstanceBusy { closing }, String::new());
    }
    let record = EndRecord { at: Some("a".into()), stack: Some("0x10".into()), ..record(EndKind::Panic) };
    let seen = [
        SeenEnd { time: "t".into(), what: What::Record(record) },
        SeenEnd { time: "t".into(), what: What::Exit(Some(1)) },
        SeenEnd { time: "t".into(), what: What::NotStarted("w".into()) },
    ];
    for commit in [None, Some("abc")] {
        details_of_build(en, &seen, commit);
    }
}
