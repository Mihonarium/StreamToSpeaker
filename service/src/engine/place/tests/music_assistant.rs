//! Music Assistant, whose server connects to this PC by itself: what
//! happens to the sound while that server isn't connected.

use super::rig::*;
use numbers::WithoutServer;

fn ma() -> SpeakerId {
    SpeakerId::music_assistant()
}

fn this_pc() -> Spot {
    Spot::ThisPc(Some(out("speakers")))
}

/// A world where Music Assistant is turned on and its server is connected.
fn with_server() -> World {
    let mut w = world();
    w.speakers.push(SpeakerWorld { shows_doing: false, can_chime: false, ways: Vec::new(), ..SpeakerWorld::found(ma().as_str()) });
    w
}

/// Its server connects (`true`) or its connection ends.
fn server(r: &mut Rig, connected: bool) {
    r.w.speakers.iter_mut().find(|s| s.id.is_music_assistant()).unwrap().found = connected;
    let signal = if connected { SpeakerSignal::Announced } else { SpeakerSignal::Unannounced };
    r.event(Event::Speaker { id: ma(), signal });
}

/// Music Assistant is the place, with its server connected; nothing plays.
fn on_music_assistant(mut r: Rig) -> Rig {
    r.cmd(Command::Switch { place: Place::MusicAssistant, way: None }).unwrap();
    r.end(Purpose::Switch, Ended::Ready);
    assert_eq!(r.sit().spot, Spot::Speaker(ma()), "set-up: Music Assistant is the place");
    r.take();
    r
}

fn cause(r: &Rig) -> Option<Cause> {
    r.sit().note.map(|n| n.cause)
}

#[test]
fn sound_that_starts_without_its_server_plays_on_this_pc_at_once() {
    let mut r = on_music_assistant(Rig::with(Kept { first_run_done: true, ..Kept::default() }, with_server()));
    server(&mut r, false);
    r.wait(1_000);
    // Said before any sound starts.
    let ahead = r.sit().note.expect("the note ahead of the move");
    assert_eq!(ahead.ahead, Some(Ahead::WhenSoundStarts));
    assert_eq!(ahead.cause, Cause::NotRespondingAtStart { speaker: ma(), why: Away::NotFound });
    assert_eq!(r.sit().away, Some(Away::NotFound));
    r.take();
    r.play(SPOTIFY);
    r.wait(500);
    assert!(r.jobs.is_empty(), "nothing is tried: the app knows no server is connected ({:?})", r.jobs);
    assert_eq!(r.sit().spot, this_pc());
    assert_eq!(r.sit().doing, Doing::Playing);
    assert_eq!(cause(&r), Some(Cause::NotRespondingAtStart { speaker: ma(), why: Away::NotFound }));
}

#[test]
fn no_failure_has_to_come_first_for_the_app_to_know() {
    // The connection ended without the rules being told of it (as when the
    // app starts with Music Assistant as the place): what the world shows
    // is enough.
    let mut r = on_music_assistant(Rig::with(Kept { first_run_done: true, ..Kept::default() }, with_server()));
    r.wait_long(31 * 60_000);
    r.w.speakers.iter_mut().find(|s| s.id.is_music_assistant()).unwrap().found = false;
    r.play(SPOTIFY);
    r.wait(500);
    assert!(r.jobs.is_empty(), "{:?}", r.jobs);
    assert_eq!(r.sit().spot, this_pc());
}

#[test]
fn its_server_leaving_while_it_plays_moves_the_sound_after_the_tries() {
    let mut r = on_music_assistant(Rig::with(Kept { first_run_done: true, ..Kept::default() }, with_server()));
    r.w.music_assistant_playing = true;
    r.play(SPOTIFY);
    r.wait(4_000);
    assert_eq!((r.sit().spot, r.sit().doing), (Spot::Speaker(ma()), Doing::Playing), "set-up: it plays");
    server(&mut r, false);
    r.w.music_assistant_playing = false;
    r.wait(numbers::TRIES_AT_MS[0]);
    assert!(r.has_job(Purpose::Retry), "the tries wait for its server to connect again");
    assert_eq!(r.sit().spot, Spot::Speaker(ma()), "nothing moves during the tries");
    r.wait(numbers::TRIES_DURING_PLAY_MS);
    assert_eq!(r.sit().spot, this_pc());
    assert!(matches!(cause(&r), Some(Cause::StoppedResponding { .. })), "{:?}", cause(&r));
    assert_eq!(r.sit().note.unwrap().button(), Some(NoteButton::TryAgain(ma())));
    // Its server connects again: the note offers the switch, and nothing
    // moves by itself.
    server(&mut r, true);
    r.wait(1_000);
    let note = r.sit().note.unwrap();
    assert!(note.available_again);
    assert_eq!(note.button(), Some(NoteButton::SwitchTo(ma())));
    assert_eq!(r.sit().spot, this_pc());
}

#[test]
fn its_server_back_within_the_tries_plays_on() {
    let mut r = on_music_assistant(Rig::with(Kept { first_run_done: true, ..Kept::default() }, with_server()));
    r.w.music_assistant_playing = true;
    r.play(SPOTIFY);
    r.wait(4_000);
    server(&mut r, false);
    r.wait(numbers::TRIES_AT_MS[0]);
    server(&mut r, true);
    r.end(Purpose::Retry, Ended::Ready);
    r.wait(numbers::TRIES_DURING_PLAY_MS);
    assert_eq!(r.sit().spot, Spot::Speaker(ma()));
    assert_eq!(r.sit().note, None);
}

#[test]
fn in_the_minute_after_a_start_the_one_try_waits_for_its_server() {
    let mut r = on_music_assistant(Rig::starting(Kept { first_run_done: true, ..Kept::default() }, with_server(), StartKind::Normal, false));
    assert_eq!(r.core.server_wait_ms(Purpose::Switch, r.now), Some(numbers::START_TRY_MS), "a switch waits too in that minute");
    server(&mut r, false);
    assert_eq!(r.sit().away, None, "nothing is known yet: its server may be about to connect");
    r.play(SPOTIFY);
    r.wait(500);
    let job = r.job(Purpose::SoundStarted);
    assert_eq!(r.core.server_wait_ms(job.purpose, r.now), Some(numbers::START_TRY_MS));
    assert_eq!(r.sit().spot, Spot::Speaker(ma()));
    r.end(Purpose::SoundStarted, Ended::NotFound);
    assert_eq!(r.sit().spot, this_pc());
    assert_eq!(cause(&r), Some(Cause::NotRespondingAtStart { speaker: ma(), why: Away::NotFound }));
}

#[test]
fn a_switch_to_it_without_its_server_changes_nothing() {
    let mut r = Rig::with(Kept { first_run_done: true, ..Kept::default() }, with_server());
    r.switch_to(K);
    r.play(SPOTIFY);
    r.wait(4_000);
    server(&mut r, false);
    r.take();
    r.cmd(Command::Switch { place: Place::MusicAssistant, way: None }).unwrap();
    assert_eq!(r.core.server_wait_ms(Purpose::Switch, r.now), Some(0), "past the first minute it ends at once");
    r.end(Purpose::Switch, Ended::NotFound);
    let sit = r.sit();
    assert_eq!((sit.spot.clone(), sit.doing), (Spot::Speaker(id(K)), Doing::Playing), "Kitchen plays on");
    assert_eq!(sit.pick_failed.map(|p| (p.speaker, p.why)), Some((ma(), PickWhy::NotFound)));
    assert!(!r.take().iter().any(|d| matches!(d, Do::StopSending { .. } | Do::Silence { .. })), "Kitchen keeps its stream");
}

#[test]
fn the_other_choice_sends_the_sound_to_it_and_says_it_isnt_connected() {
    let mut w = with_server();
    w.speakers.iter_mut().find(|s| s.id.is_music_assistant()).unwrap().found = false;
    let mut r = Rig::with(Kept { first_run_done: true, ..Kept::default() }, w);
    r.core.without_server(WithoutServer::Waits);
    assert_eq!(r.core.server_wait_ms(Purpose::Switch, r.now), None, "a connection is made without a server");
    let mut r = on_music_assistant(r);
    r.play(SPOTIFY);
    r.wait(500);
    if r.has_job(Purpose::SoundStarted) {
        r.end(Purpose::SoundStarted, Ended::Ready);
    }
    r.wait(4_000);
    let sit = r.sit();
    assert_eq!(sit.spot, Spot::Speaker(ma()));
    assert!(sit.standing.contains(&Standing::MusicAssistantNotConnected), "{:?}", sit.standing);
    assert_eq!(sit.note, None);
}
