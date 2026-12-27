//! A person's switches, confirmations, the ways, the chime and
//! first run.

use super::rig::*;

#[test]
fn welcome_only_claims_playback_after_the_listener_confirms_it() {
    use crate::{model::{samples, view::view}, settings::views::FirstRunPage, shell::ViewContent};
    let mut r = Rig::with(Kept::default(), world());
    r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(OFFICE)))).unwrap();
    r.end(Purpose::Chime, Ended::Ready);
    r.cmd(Command::FirstRunAction(FirstRunAction::UseWithoutChecking)).unwrap();
    r.end(Purpose::Switch, Ended::Ready);
    let mut scene = samples::named("kitchen-welcome-done");
    scene.situation = r.sit();
    assert_eq!(scene.situation.spot, Spot::Speaker(id(OFFICE)));
    let page = FirstRunPage::new(scene.situation.first_run.clone().unwrap());
    let title = page.bar(&view(scene, None, false, 1)).title;
    assert!(!title.contains("now plays"), "unchecked AirPlay connection: {title}");
}

/// The last welcome step says that a speaker plays this PC's sound only on
/// the person's word, *I heard it* after a chime. A connection that got
/// ready, with sound going to it, is the status's *Playing*.
#[test]
fn the_welcome_says_a_speaker_plays_only_after_i_heard_it() {
    use crate::{model::{samples, view::view}, settings::views::FirstRunPage, shell::ViewContent};
    use FirstRunAction as A;
    for (name, chimes, finish, heard) in [
        ("I heard it, after the chime", true, Some(A::Heard), true),
        ("Use without checking", true, Some(A::UseWithoutChecking), false),
        ("Switch to Kitchen, which has no chime", false, Some(A::UseWithoutChecking), false),
        ("a switch from the tray while the page asks", true, None, false),
    ] {
        let mut w = world();
        w.speakers[0].can_chime = chimes;
        let mut r = Rig::with(Kept::default(), w);
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        if chimes { r.end(Purpose::Chime, Ended::Ready); }
        match finish {
            Some(act) => r.cmd(Command::FirstRunAction(act)).unwrap(),
            None => r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap(),
        };
        r.end(Purpose::Switch, Ended::Ready);
        r.play(SPOTIFY);
        r.wait(4_000);
        let sit = r.sit();
        assert_eq!((sit.spot.clone(), sit.doing, sit.first_run.clone()),
            (Spot::Speaker(id(K)), Doing::Playing, Some(FirstRunStep::Three { speaker: id(K) })), "{name}");
        assert_eq!(sit.heard_at_welcome, heard, "{name}");
        let mut scene = samples::named("kitchen-welcome-done");
        scene.situation = sit;
        let bar = FirstRunPage::new(scene.situation.first_run.clone().unwrap()).bar(&view(scene, None, false, 1));
        if heard {
            assert_eq!(bar.title, "Kitchen now plays this PC’s sound", "{name}");
        } else {
            assert_eq!((bar.title.as_str(), bar.line.as_deref()), ("Kitchen", Some("Playing")), "{name}");
        }
    }
}

#[test]
fn confirming_one_busy_room_cannot_take_over_its_replacement() {
    use crate::{model::{panel::panel, samples}, surface::panel::tests::click_across_update};
    let mut r = Rig::new();
    r.core.ask_before_taking(true);
    for room in [K, B] {
        r.speaker(room, SpeakerSignal::PlayingElse { who: None });
    }
    r.open_panel();
    let request = |room| Command::Switch { place: Place::Speaker(id(room)), way: None };
    let question = |r: &Rig, room| {
        let mut scene = samples::named("pc-plain");
        scene.situation = r.sit();
        assert_eq!(scene.situation.confirm_in_panel.as_ref().unwrap().what.speaker(), &id(room));
        panel(&scene)
    };
    r.cmd(request(K)).unwrap();
    let kitchen = question(&r, K);
    let answers = click_across_update(&kitchen, "Switch to Kitchen", || {
        r.cmd_from(Surface::Tray, request(B)).unwrap();
        question(&r, B)
    });
    for answer in answers {
        let _ = r.cmd(answer); // A stale answer may also be refused by the engine.
    }
    let destination = r.sit().picking.map(|p| p.speaker);
    assert_ne!(destination, Some(id(B)), "Releasing Switch to Kitchen started a switch to {destination:?}");
}

#[test]
fn only_the_displayed_question_can_be_answered_even_when_the_room_is_the_same() {
    for surface in [Surface::Panel, Surface::Settings, Surface::Notification] {
        let mut r = Rig::new();
        r.speaker(K, SpeakerSignal::PlayingElse { who: None });
        r.core.ask_before_taking(true);
        let from = if surface == Surface::Notification { Surface::Tray } else { surface };
        let pick = Command::Switch { place: Place::Speaker(id(K)), way: None };
        r.cmd_from(from, pick.clone()).unwrap();
        let stale = [r.answer(false), r.answer(true)];
        r.cmd_from(from, pick).unwrap();
        let current = r.answer(true);
        assert_ne!(stale[1], current);
        for answer in stale {
            assert_eq!(r.cmd_from(surface, answer), Err(Refusal::ControlChanged));
            assert_eq!(r.answer(true), current);
            assert!(!r.has_job(Purpose::Switch));
        }
        r.cmd_from(surface, current).unwrap();
        assert!(r.has_job(Purpose::Switch));
    }
}

#[test]
fn a_switch_stays_however_long_nothing_plays() {
    let mut rig = Rig::on_kitchen();
    // A day without sound, a sleep, a restart of the app.
    rig.wait_long(24 * 3_600_000);
    assert_eq!(rig.sit().spot, Spot::Speaker(id(K)));
    rig.event(Event::Power(PowerEvent::Suspending));
    rig.now = rig.now.later(8 * 3_600_000);
    rig.event(Event::Power(PowerEvent::Resumed));
    rig.wait(61_000);
    assert_eq!(rig.sit().spot, Spot::Speaker(id(K)));
    let mut again = rig.restart(world(), StartKind::Normal);
    again.wait(61_000);
    assert_eq!(again.sit().spot, Spot::Speaker(id(K)), "across a restart");
    assert_eq!(again.sit().doing, Doing::NothingPlaying);
    // The stream rested after 30 quiet minutes; the place didn't change.
    assert!(rig.out.iter().any(|d| matches!(d, Do::StopSending { take_off: true, .. })));
}

#[test]
fn a_switch_tries_once_and_the_last_switch_wins() {
    run(&[
        Row {
            name: "a switch connects once and the sound stays until it is ready",
            given: Rig::new,
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::Switch));
                assert_eq!(dos.iter().filter(|d| matches!(d, Do::Connect(_))).count(), 1);
                let s = r.sit();
                assert_eq!(s.spot, Spot::ThisPc(Some(out("speakers"))), "still on this PC");
                assert_eq!(s.picking.as_ref().map(|p| p.speaker.clone()), Some(id(K)));
                assert_eq!(row(r, K), RowState::Connecting);
                assert!(!to_ours(dos), "Windows doesn't move before the speaker is ready");
            },
        },
        Row {
            name: "a newer switch cancels the one still connecting",
            given: || {
                let mut r = Rig::new();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(B)), way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(dos.iter().any(|d| matches!(d, Do::Supersede(_))));
                assert_eq!(r.sit().picking.map(|p| p.speaker), Some(id(B)));
                assert!(!r.jobs.iter().any(|j| j.speaker == id(K)), "Kitchen's connection is no longer wanted");
            },
        },
        Row {
            name: "a switch that doesn't get ready changes nothing and says why",
            given: || {
                let mut r = Rig::new();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| r.end(Purpose::Switch, Ended::NotResponding),
            then: |r, dos| {
                assert!(!to_ours(dos));
                let s = r.sit();
                assert_eq!(s.spot, Spot::ThisPc(Some(out("speakers"))));
                assert_eq!(s.pick_failed.as_ref().map(|p| p.why.clone()), Some(PickWhy::NotResponding));
                assert_eq!(row(r, K), RowState::NotResponding, "the row shows what its try found");
                assert!(popup(r).is_none(), "no pop-up for a switch from the panel");
            },
        },
        Row {
            name: "when it is ready it takes effect: Windows moves to the app's device",
            given: || {
                let mut r = Rig::new();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| r.end(Purpose::Switch, Ended::Ready),
            then: |r, dos| {
                assert!(to_ours(dos));
                assert!(dos.contains(&Do::Save));
                let s = r.sit();
                assert_eq!(s.spot, Spot::Speaker(id(K)));
                assert!(s.picking.is_none() && s.note.is_none());
                assert_eq!(r.core.named(), Some(&id(K)), "Windows' device is named after it");
            },
        },
        Row {
            name: "the row of the place does nothing",
            given: Rig::on_kitchen,
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |_, dos| assert!(dos.iter().all(|d| !matches!(d, Do::Connect(_)))),
        },
        Row {
            name: "a switch to this PC makes the speaker silent before Windows moves",
            given: Rig::playing_on_kitchen,
            when: |r| {
                r.cmd(Command::Switch { place: Place::ThisPc, way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(dos.iter().any(|d| matches!(d, Do::Silence { speaker, then: Some(WinTarget::Restore(o)) } if *speaker == id(K) && *o == out("speakers"))));
                assert!(asks_no_player(dos), "a switch pauses nothing");
                assert_eq!(r.sit().spot, Spot::ThisPc(Some(out("speakers"))));
            },
        },
        Row {
            name: "a receiver that announces another speaker's identity plays only from the app's windows",
            given: || {
                let mut r = Rig::new();
                r.w.speakers[1].only_from_window = true;
                r
            },
            when: |r| {
                let refused = r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(B)), way: None });
                assert_eq!(refused, Err(Refusal::OnlyFromWindow { speaker: id(B) }));
            },
            then: |_, dos| assert!(!connects(dos, Purpose::Switch)),
        },
    ]);
}

#[test]
fn a_busy_speaker_is_taken_without_a_question() {
    fn busy() -> Rig {
        let mut r = Rig::new();
        r.speaker(K, SpeakerSignal::PlayingElse { who: Some("LAPTOP-7Q2K".into()) });
        assert_eq!(row(&r, K), RowState::PlayingElse, "set-up: its row says so before the click");
        r
    }
    run(&[
        Row {
            name: "a click on a busy speaker's row connects at once, and stops what plays there",
            given: busy,
            when: |r| {
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::Switch));
                assert!(!r.job(Purpose::Switch).look_first, "it doesn't look first: it takes the speaker");
                let s = r.sit();
                assert_eq!((s.confirm_in_panel.clone(), s.popups.confirmation.clone()), (None, None));
                assert_eq!(s.spot, Spot::ThisPc(Some(out("speakers"))), "the sound stays until Kitchen is ready");
                r.end(Purpose::Switch, Ended::Ready);
                assert_eq!((r.sit().spot, row(r, K)), (Spot::Speaker(id(K)), RowState::Plain));
            },
        },
        Row {
            name: "from the tray, the phone and the API too",
            given: busy,
            when: |r| {
                for from in [Surface::Tray, Surface::Phone, Surface::Api] {
                    assert_eq!(r.cmd_from(from, Command::Switch { place: Place::Speaker(id(K)), way: None }), Ok(Effect::Done));
                    assert!(!r.job(Purpose::Switch).look_first);
                    r.cmd(Command::CancelSwitch).unwrap();
                }
            },
            then: |r, _| {
                let s = r.sit();
                assert_eq!((s.confirm_in_panel.clone(), s.popups.confirmation.clone()), (None, None));
            },
        },
        Row {
            name: "a speaker that may be in use is taken the same way",
            given: || {
                let mut r = Rig::playing_on_kitchen();
                r.switch_to(OFFICE);
                r.speaker(OFFICE, SpeakerSignal::EndedStream { reachable: true });
                r.open_panel();
                r
            },
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
            },
            then: |r, _| {
                assert!(r.sit().confirm_in_panel.is_none());
                assert!(!r.job(Purpose::Switch).look_first);
            },
        },
        Row {
            name: "a speaker that refuses all the same didn't get ready: nothing changes",
            given: || {
                let mut r = busy();
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| r.end(Purpose::Switch, Ended::Busy { who: None }),
            then: |r, dos| {
                assert!(!to_ours(dos));
                let s = r.sit();
                assert_eq!((s.spot.clone(), s.confirm_in_panel.clone()), (Spot::ThisPc(Some(out("speakers"))), None));
                assert_eq!(cause(r), Some(Cause::DidntGetReady { speaker: id(K), why: PickWhy::Refused }));
                assert_eq!(row(r, K), RowState::PlayingElse);
            },
        },
        Row {
            name: "while a screen reader runs a switch still asks, once per speaker",
            given: || {
                let mut r = busy();
                r.w.screen_reader = true;
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| {
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ScreenReader { .. })));
                assert!(!r.has_job(Purpose::Switch), "nothing connects until it is answered");
                r.cmd(r.answer(true)).unwrap();
                assert!(!r.job(Purpose::Switch).look_first);
                r.end(Purpose::Switch, Ended::Ready);
                r.cmd(Command::Switch { place: Place::ThisPc, way: None }).unwrap();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, _| {
                assert!(r.sit().confirm_in_panel.is_none(), "answered once for Kitchen");
                assert!(r.has_job(Purpose::Switch));
            },
        },
        Row {
            name: "a surface that can't ask is refused where a switch has to ask",
            given: || {
                let mut r = Rig::new();
                r.w.screen_reader = true;
                r
            },
            when: |r| {
                let result = r.cmd_from(Surface::Api, Command::Switch { place: Place::Speaker(id(K)), way: None });
                assert_eq!(result, Err(Refusal::OnlyFromWindow { speaker: id(K) }));
            },
            then: |r, dos| {
                assert!(dos.iter().all(|d| !matches!(d, Do::Connect(_))));
                assert!(r.sit().confirm_in_panel.is_none() && r.sit().popups.confirmation.is_none());
            },
        },
        Row {
            name: "with Only send some apps on, no screen-reader confirmation",
            given: || {
                let mut r = Rig::new();
                r.w.screen_reader = true;
                r.w.settings.only_some_apps = true;
                r
            },
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, _| assert!(r.has_job(Purpose::Switch)),
        },
    ]);
}

#[test]
fn a_switch_can_ask_before_it_takes_a_busy_speaker() {
    // The other value of the fixed choice: a question after the click.
    fn asking() -> Rig {
        let mut r = Rig::new();
        r.core.ask_before_taking(true);
        r
    }
    run(&[
        Row {
            name: "a click on a busy speaker's row asks in place and changes nothing",
            given: || {
                let mut r = asking();
                r.speaker(K, SpeakerSignal::PlayingElse { who: Some("LAPTOP-7Q2K".into()) });
                r
            },
            when: |r| {
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(!connects(dos, Purpose::Switch));
                let s = r.sit();
                assert_eq!(
                    s.confirm_in_panel.map(|q| q.what),
                    Some(Confirm::Busy { speaker: id(K), way: WayChoice::Native, who: Some("LAPTOP-7Q2K".into()) })
                );
                assert!(s.popups.confirmation.is_none());
                assert_eq!(row(r, K), RowState::PlayingElse);
            },
        },
        Row {
            name: "confirmed, it switches without looking again",
            given: || {
                let mut r = asking();
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| {
                r.cmd(r.answer(true)).unwrap();
            },
            then: |r, _| {
                let j = r.job(Purpose::Switch);
                assert!(!j.look_first, "the person said it may stop what plays there");
                assert!(r.sit().confirm_in_panel.is_none());
            },
        },
        Row {
            name: "Cancel changes nothing",
            given: || {
                let mut r = asking();
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| {
                r.cmd(r.answer(false)).unwrap();
            },
            then: |r, dos| {
                assert!(dos.iter().all(|d| !matches!(d, Do::Connect(_) | Do::Windows(_))));
                assert!(r.sit().confirm_in_panel.is_none());
            },
        },
        Row {
            name: "from the tray the confirmation comes by the clock",
            given: || {
                let mut r = asking();
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r
            },
            when: |r| {
                r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, _| {
                let s = r.sit();
                assert!(matches!(s.popups.confirmation.map(|c| c.what), Some(Confirm::Busy { .. })));
                assert!(s.confirm_in_panel.is_none());
            },
        },
        Row {
            name: "a look that finds it busy asks too",
            given: || {
                let mut r = asking();
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                assert!(r.job(Purpose::Switch).look_first, "set-up: it looks first");
                r
            },
            when: |r| r.end(Purpose::Switch, Ended::Busy { who: None }),
            then: |r, dos| {
                assert!(!to_ours(dos));
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::Busy { .. })));
            },
        },
        Row {
            name: "from the API a switch that needs a confirmation changes nothing",
            given: || {
                let mut r = asking();
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r
            },
            when: |r| {
                let result = r.cmd_from(Surface::Api, Command::Switch { place: Place::Speaker(id(K)), way: None });
                assert_eq!(result, Err(Refusal::OnlyFromWindow { speaker: id(K) }));
            },
            then: |r, dos| {
                assert!(dos.iter().all(|d| !matches!(d, Do::Connect(_))));
                assert!(r.sit().confirm_in_panel.is_none() && r.sit().popups.confirmation.is_none());
            },
        },
        Row {
            name: "a speaker that may be in use asks first",
            given: || {
                let mut r = Rig::playing_on_kitchen();
                r.core.ask_before_taking(true);
                r.switch_to(OFFICE);
                r.speaker(OFFICE, SpeakerSignal::EndedStream { reachable: true });
                r.open_panel();
                r
            },
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
            },
            then: |r, _| {
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::MayBeInUse { .. })));
            },
        },
        Row {
            name: "while a screen reader runs a switch asks once per speaker, busy first",
            given: || {
                let mut r = asking();
                r.w.screen_reader = true;
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
                r
            },
            when: |r| {
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::Busy { .. })), "busy first");
                r.cmd(r.answer(true)).unwrap();
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ScreenReader { .. })), "then the screen reader");
                r.cmd(r.answer(true)).unwrap();
                r.end(Purpose::Switch, Ended::Ready);
                r.cmd(Command::Switch { place: Place::ThisPc, way: None }).unwrap();
                r.speaker(K, SpeakerSignal::Free);
                r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
            },
            then: |r, _| {
                assert!(r.sit().confirm_in_panel.is_none(), "answered once for Kitchen");
                assert!(r.has_job(Purpose::Switch));
            },
        },
    ]);
}

#[test]
fn ways_are_chosen_per_speaker_and_switching_way_is_a_switch() {
    run(&[
        Row {
            name: "a click uses the way with the shortest delay at first",
            given: Rig::new,
            when: |r| {
                r.cmd(Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
            },
            then: |r, _| {
                assert_eq!(r.job(Purpose::Switch).way, WayChoice::AirPlaySteady);
                assert_eq!(r.sit().speaker(&id(OFFICE)).unwrap().way, WayChoice::AirPlaySteady);
            },
        },
        Row {
            name: "a way chosen for a speaker that isn't the place is its next switch's",
            given: Rig::new,
            when: |r| {
                r.cmd(Command::ChooseWay { speaker: id(OFFICE), way: WayChoice::AirPlayShort }).unwrap();
            },
            then: |r, dos| {
                assert!(!connects(dos, Purpose::Way) && !connects(dos, Purpose::Switch), "it switches nothing");
                assert_eq!(r.sit().speaker(&id(OFFICE)).unwrap().way, WayChoice::AirPlayShort);
            },
        },
        Row {
            name: "a way chosen for the speaker a switch is on its way to: the switch goes on by that way, which is kept",
            given: || {
                let mut r = Rig::new();
                r.cmd(Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
                assert_eq!(r.job(Purpose::Switch).way, WayChoice::AirPlaySteady);
                r
            },
            when: |r| {
                r.cmd(Command::ChooseWay { speaker: id(OFFICE), way: WayChoice::AirPlayShort }).unwrap();
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::Switch), "the switch starts again by the new way");
                assert_eq!(r.job(Purpose::Switch).way, WayChoice::AirPlayShort);
                r.end(Purpose::Switch, Ended::Ready);
                let s = r.sit();
                assert_eq!(s.spot, Spot::Speaker(id(OFFICE)));
                assert_eq!(s.speaker(&id(OFFICE)).unwrap().way, WayChoice::AirPlayShort);
            },
        },
        Row {
            name: "a way chosen while a question about a switch to that speaker stands: a yes switches by that way",
            given: || {
                let mut r = Rig::new();
                r.w.screen_reader = true;
                r.open_panel();
                r.cmd(Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ScreenReader { way: WayChoice::AirPlaySteady, .. })));
                r
            },
            when: |r| {
                r.cmd(Command::ChooseWay { speaker: id(OFFICE), way: WayChoice::AirPlayShort }).unwrap();
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ScreenReader { way: WayChoice::AirPlayShort, .. })));
                r.cmd(r.answer(true)).unwrap();
            },
            then: |r, _| {
                assert_eq!(r.job(Purpose::Switch).way, WayChoice::AirPlayShort);
                r.end(Purpose::Switch, Ended::Ready);
                let s = r.sit();
                assert_eq!(s.spot, Spot::Speaker(id(OFFICE)));
                assert_eq!(s.speaker(&id(OFFICE)).unwrap().way, WayChoice::AirPlayShort);
            },
        },
        Row {
            name: "another way of the place is a switch: the sound stays on the old way until ready",
            given: || {
                let mut r = Rig::new();
                r.switch_to(OFFICE);
                r
            },
            when: |r| {
                r.cmd(Command::ChooseWay { speaker: id(OFFICE), way: WayChoice::AirPlayShort }).unwrap();
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::Way));
                let s = r.sit();
                assert_eq!(s.spot, Spot::Speaker(id(OFFICE)));
                assert_eq!(s.picking.map(|p| (p.by, p.way)), Some((SwitchBy::Way, WayChoice::AirPlayShort)));
            },
        },
    ]);
}

#[test]
fn try_again_is_a_switch_tried_once() {
    /// Kitchen stopped responding during play and the app moved the sound.
    fn moved() -> Rig {
        let mut r = Rig::playing_on_kitchen();
        r.speaker(K, SpeakerSignal::NotResponding);
        r.wait(10_250);
        assert_eq!(r.sit().spot, Spot::ThisPc(Some(out("speakers"))), "set-up: the sound is on this PC");
        r
    }
    fn trying() -> Rig {
        let mut r = moved();
        r.cmd(Command::TryAgain(id(K))).unwrap();
        r
    }
    run(&[
        Row {
            name: "Try Kitchen again connects once, and the sound plays on where it is",
            given: moved,
            when: |r| {
                r.cmd(Command::TryAgain(id(K))).unwrap();
                r.wait(500);
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::TryAgain));
                assert!(!to_ours(dos) && asks_no_player(dos));
                let s = r.sit();
                assert_eq!(s.picking.map(|p| p.by), Some(SwitchBy::TryAgain));
                assert_eq!((s.spot, s.doing), (Spot::ThisPc(Some(out("speakers"))), Doing::Playing));
                assert_eq!(row(r, K), RowState::Connecting);
                assert!(note(r).is_some(), "the note stands until a switch takes effect");
            },
        },
        Row {
            name: "Cancel stops the try and changes nothing else",
            given: trying,
            when: |r| {
                r.cmd(Command::CancelSwitch).unwrap();
            },
            then: |r, dos| {
                assert!(dos.iter().any(|d| matches!(d, Do::Supersede(_))));
                assert!(r.sit().picking.is_none());
                assert_eq!(button(r), Some(NoteButton::TryAgain(id(K))), "the note and its button stay");
                assert_eq!(row(r, K), RowState::NotResponding, "its row says again why the sound left it");
            },
        },
        Row {
            name: "This PC's row does the same, being the place",
            given: trying,
            when: |r| {
                r.cmd(Command::Switch { place: Place::ThisPc, way: None }).unwrap();
            },
            then: |r, dos| {
                assert!(dos.iter().any(|d| matches!(d, Do::Supersede(_))));
                assert!(r.sit().picking.is_none());
                assert_eq!(button(r), Some(NoteButton::TryAgain(id(K))), "the note and its button stay");
            },
        },
        Row {
            name: "a try that fails changes nothing: the note answers it, keeps the button, and the row says why",
            given: || {
                let mut r = trying();
                r.open_panel();
                r
            },
            when: |r| r.end(Purpose::TryAgain, Ended::NotResponding),
            then: |r, dos| {
                assert!(!to_ours(dos));
                let s = r.sit();
                assert_eq!(s.pick_failed.map(|p| (p.by, p.why)), Some((SwitchBy::TryAgain, PickWhy::NotResponding)));
                assert_eq!(s.spot, Spot::ThisPc(Some(out("speakers"))));
                assert_eq!(cause(r), Some(Cause::DidntGetReady { speaker: id(K), why: PickWhy::NotResponding }));
                assert_eq!(button(r), Some(NoteButton::TryAgain(id(K))));
                assert_eq!(row(r, K), RowState::NotResponding);
                // The note about the move is back once the panel has closed.
                r.close_panel();
                assert!(matches!(cause(r), Some(Cause::StoppedResponding { .. })));
                assert_eq!(button(r), Some(NoteButton::TryAgain(id(K))));
            },
        },
        Row {
            name: "when it takes effect the sound moves and the note goes",
            given: trying,
            when: |r| {
                r.end(Purpose::TryAgain, Ended::Ready);
                r.wait(500);
            },
            then: |r, dos| {
                assert!(to_ours(dos) && asks_no_player(dos));
                let s = r.sit();
                assert_eq!((s.spot.clone(), s.doing), (Spot::Speaker(id(K)), Doing::Playing));
                assert_eq!((s.note.clone(), popup(r), s.amber), (None, None, false));
                assert_eq!(row(r, K), RowState::Plain);
            },
        },
        Row {
            name: "from the pop-up's button a try that fails says so by the clock",
            given: moved,
            when: |r| {
                r.cmd_from(Surface::Notification, Command::TryAgain(id(K))).unwrap();
                r.end(Purpose::TryAgain, Ended::NotResponding);
            },
            then: |r, _| {
                assert_eq!(popup(r), Some(Popup::DidntGetReady { speaker: id(K), why: PickWhy::NotResponding }));
                assert_eq!(button(r), Some(NoteButton::TryAgain(id(K))), "the panel's note offers the same again");
            },
        },
    ]);
}

#[test]
fn first_run_explains_an_output_chosen_before_start_until_a_speaker_is_picked() {
    let mut w = world();
    w.set_playback(OutputRef::Ours);
    let mut r = Rig::with(Kept::default(), w.clone());
    assert!(r.sit().standing.contains(&Standing::NoSpeakerChosen));
    r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
    assert!(!r.sit().standing.contains(&Standing::NoSpeakerChosen));
    let done = Rig::with(Kept { first_run_done: true, ..Kept::default() }, w);
    assert!(!done.sit().standing.contains(&Standing::NoSpeakerChosen));
}

#[test]
fn first_run_rows_only_play_a_chime() {
    fn first_run() -> Rig {
        Rig::with(Kept::default(), world())
    }
    run(&[
        Row {
            name: "step 1: a click plays a chime on that speaker only",
            given: first_run,
            when: |r| {
                assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
                r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
            },
            then: |r, dos| {
                assert!(connects(dos, Purpose::Chime));
                assert!(!connects(dos, Purpose::Switch) && !to_ours(dos));
                let s = r.sit();
                assert_eq!(s.spot, Spot::ThisPc(Some(out("speakers"))), "the sound stays where it is");
                assert_eq!(s.first_run, Some(FirstRunStep::One), "wait for the speaker to play the chime");
            },
        },
        Row {
            name: "on a busy speaker the row asks first",
            given: || {
                let mut r = first_run();
                r.speaker(K, SpeakerSignal::PlayingElse { who: None });
                r
            },
            when: |r| {
                r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
            },
            then: |r, dos| {
                assert!(!connects(dos, Purpose::Chime));
                assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ChimeBusy { .. })));
                assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
            },
        },
        Row {
            name: "I heard it makes Kitchen the place and goes on to step 3",
            given: || {
                let mut r = first_run();
                r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
                r.end(Purpose::Chime, Ended::Ready);
                r
            },
            when: |r| {
                r.cmd(Command::FirstRunAction(FirstRunAction::Heard)).unwrap();
                r.end(Purpose::Switch, Ended::Ready);
            },
            then: |r, _| {
                let s = r.sit();
                assert_eq!(s.spot, Spot::Speaker(id(K)));
                assert_eq!(s.first_run, Some(FirstRunStep::Three { speaker: id(K) }));
                assert!(r.core.kept().first_run_done, "once step 3 has shown, first run is over");
            },
        },
        Row {
            name: "hiding the panel leaves step 2 in the window",
            given: || {
                let mut r = first_run();
                r.open_panel();
                r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
                r.end(Purpose::Chime, Ended::Ready);
                r
            },
            when: |r| r.close_panel(),
            then: |r, _| {
                assert_eq!(r.sit().first_run, Some(FirstRunStep::Two { speaker: id(K), level: Some(25), limit: 100 }));
                assert!(!r.core.kept().first_run_done);
            },
        },
        Row {
            name: "the × ends first run until the next start",
            given: first_run,
            when: |r| {
                r.cmd(Command::FirstRunAction(FirstRunAction::Close)).unwrap();
            },
            then: |r, _| {
                assert_eq!(r.sit().first_run, None);
                assert!(!r.core.kept().first_run_done);
                assert_eq!(r.sit().spot, Spot::ThisPc(Some(out("speakers"))));
            },
        },
        Row {
            name: "first run shows again at each start until it is over",
            given: || {
                let r = first_run();
                Rig::with(r.core.kept(), world())
            },
            when: |_| {},
            then: |r, _| assert_eq!(r.sit().first_run, Some(FirstRunStep::One)),
        },
        Row {
            name: "the sign-in switch acts when it is moved",
            given: first_run,
            when: |r| {
                r.cmd(Command::FirstRunAction(FirstRunAction::StartAtSignIn(false))).unwrap();
            },
            then: |_, dos| assert!(dos.contains(&Do::StartAtSignIn(false))),
        },
    ]);
}

#[test]
fn a_chime_plays_on_one_speaker_and_leaves_the_place() {
    let mut r = Rig::playing_on_kitchen();
    r.cmd(Command::PlayChime { speaker: id(B), confirmed: false }).unwrap();
    let dos = r.take();
    assert!(connects(&dos, Purpose::Chime));
    assert_eq!(r.job(Purpose::Chime).speaker, id(B));
    r.end(Purpose::Chime, Ended::Ready);
    assert_eq!(r.sit().spot, Spot::Speaker(id(K)), "the sound stays where it is");
    assert_eq!(r.sit().doing, Doing::Playing);
}

#[test]
fn using_this_pc_from_welcome_keeps_a_late_tray_pick_on_this_pc() {
    let mut r = Rig::with(Kept::default(), world());
    r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
    let pending = r.job(Purpose::Switch);
    for command in crate::settings::views::tests::use_this_pc_for_now(r.sit()) {
        r.cmd_from(Surface::Settings, command).unwrap();
    }
    assert_eq!(r.sit().first_run, None);
    r.event(Event::Connected { gen: pending.gen, ended: Ended::Ready });
    assert_eq!(r.core.kept().place, None, "the late tray pick replaced This PC");
    assert!(r.w.playback_on(&OutputRef::Pc(out("speakers"))));
}

#[test]
fn the_first_chime_leaves_an_unmeasured_sonos_groups_volume_alone() {
    let mut w = world();
    w.speakers[1].ways.clear();
    w.speakers[1].grouped_with = Some("Kitchen".into());
    let mut r = Rig::with(Kept::default(), w);
    r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
    let job = r.job(Purpose::Chime);
    assert_eq!(job.speaker, id(K));
    assert_eq!(job.welcome_level, None, "the first chime ordered a group volume before the listener chose one");
}

#[test]
fn retrying_a_failed_welcome_chime_from_help_keeps_the_video_on_headphones() {
    let mut w = world();
    let headphones = OutputRef::Pc(out("Headphones"));
    w.outputs.push(OutputWorld { id: out("Headphones"), kind: OutputKind::Headphones, name: "Headphones".into() });
    w.set_playback(headphones.clone());
    let mut r = Rig::with(Kept::default(), w);
    r.play(CHROME);
    r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id(K)))).unwrap();
    r.end(Purpose::Chime, Ended::NotResponding);
    let retry = crate::settings::views::tests::retry_from_welcome_help(r.sit());
    r.cmd_from(Surface::Settings, retry).unwrap();
    let job = r.jobs.last().expect("retry should contact Kitchen").clone();
    assert_eq!(job.speaker, id(K));
    r.end(job.purpose, Ended::Ready);
    assert!(r.w.playback_on(&headphones), "answering the Help retry moved Windows playback off Headphones");
    assert!(matches!(r.sit().first_run, Some(FirstRunStep::Two { speaker, .. }) if speaker == id(K)));
}

#[test]
fn reopening_after_cancelling_a_pairing_code_preserves_the_guided_test() {
    let mut w = world();
    let mut den = w.speakers[2].clone();
    den.id = id("den");
    w.speakers.push(den);
    let mut r = Rig::with(Kept::default(), w);
    r.cmd(Command::FirstRunAction(FirstRunAction::Chime(id("den")))).unwrap();
    r.end(Purpose::Chime, Ended::NeedsSecret(Secret::Code));
    for command in crate::shell::main_window::close_commands(true, true) { r.cmd(command).unwrap(); }
    r.cmd(Command::WindowOpened).unwrap();
    let pick = crate::settings::views::tests::den_tv_after_reopening(r.sit());
    r.cmd(pick).unwrap();
    assert!(!r.has_job(Purpose::Switch), "selecting Den TV after reopening requested playback instead of the unfinished chime test");
    assert_eq!(r.job(Purpose::Chime).speaker, id("den"));
}

/// The rule the first chime keeps: it sets no volume the person didn't
/// choose. A speaker that reports its level keeps it, alone or leading a
/// group, whether the app knows the level or not: the slider starts at its
/// own level, and nothing is set from this PC until the slider is moved.
#[test]
fn the_first_chime_sets_no_level_the_person_did_not_choose() {
    use FirstRunAction as A;
    for (name, level, at_chime, grouped) in [
        ("level not known", None, None, false),
        ("level known", Some(64), None, false),
        ("level given as the chime played", None, Some(57), false),
        ("a group, level not known", None, None, true),
        ("a group, level given as the chime played", None, Some(12), true),
    ] {
        for finish in [A::Heard, A::UseWithoutChecking] {
            let mut w = world();
            if grouped {
                w.speakers[1].ways.clear();
                w.speakers[1].grouped_with = Some("Kitchen".into());
            }
            w.speakers[0].level = level;
            let mut r = Rig::with(Kept::default(), w);
            r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
            assert_eq!(r.job(Purpose::Chime).welcome_level, None, "{name}: the first chime ordered a level");
            r.w.speakers[0].chime_level = at_chime;
            r.end(Purpose::Chime, Ended::Ready);
            let own = level.or(at_chime).unwrap_or(25);
            assert_eq!(r.sit().first_run, Some(FirstRunStep::Two { speaker: id(K), level: Some(own), limit: 100 }), "{name}: where the slider starts");
            r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
            assert_eq!(r.job(Purpose::Chime).welcome_level, None, "{name}: the chime again, with the slider where it was");
            r.end(Purpose::Chime, Ended::Ready);
            r.take();
            r.cmd(Command::FirstRunAction(finish)).unwrap();
            assert_eq!(r.job(Purpose::Switch).welcome_level, None, "{name}: the sound's start, with the slider where it was");
            r.end(Purpose::Switch, Ended::Ready);
            assert!(!r.take().iter().any(|d| matches!(d, Do::SetLevel { .. })), "{name}: a level nobody chose was set");
            assert!(!r.core.kept().levels.contains_key(&id(K)), "{name}: a level nobody chose was kept");
        }
    }
    // Moved, the slider's level is the chime's and then the sound's.
    let mut r = Rig::with(Kept::default(), world());
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    r.end(Purpose::Chime, Ended::Ready);
    r.cmd(Command::FirstRunAction(A::ChimeVolume(41))).unwrap();
    r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
    assert_eq!(r.job(Purpose::Chime).welcome_level, Some(41));
    r.end(Purpose::Chime, Ended::Ready);
    r.cmd(Command::FirstRunAction(A::Heard)).unwrap();
    assert_eq!(r.job(Purpose::Switch).welcome_level, Some(41));
    // An AirPlay speaker's level can't be asked beforehand, and the welcome
    // orders none for it either. Its connection keeps the level the
    // receiver gives and tells it for the slider; only where the receiver
    // gives none does it start at the app's level for it, as when the
    // sound starts on it, and the slider shows that.
    for (name, at_chime, own) in [("the receiver gave its level", Some(34), 34), ("the receiver gave none", None, 25)] {
        for finish in [A::Heard, A::UseWithoutChecking] {
            let mut r = Rig::with(Kept::default(), world());
            assert!(r.w.speakers[2].id == id(OFFICE) && r.w.speakers[2].level_unreadable);
            r.cmd(Command::FirstRunAction(A::Chime(id(OFFICE)))).unwrap();
            assert_eq!(r.job(Purpose::Chime).welcome_level, None, "AirPlay, {name}: the first chime ordered a level");
            r.w.speakers[2].chime_level = at_chime;
            r.end(Purpose::Chime, Ended::Ready);
            assert_eq!(r.sit().first_run, Some(FirstRunStep::Two { speaker: id(OFFICE), level: Some(own), limit: 100 }), "AirPlay, {name}: where the slider starts");
            r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
            assert_eq!(r.job(Purpose::Chime).welcome_level, None, "AirPlay, {name}: the chime again, with the slider where it was");
            r.end(Purpose::Chime, Ended::Ready);
            r.take();
            r.cmd(Command::FirstRunAction(finish)).unwrap();
            assert_eq!(r.job(Purpose::Switch).welcome_level, None, "AirPlay, {name}: the sound's start, with the slider where it was");
            // Connected, its session knows the level it started at (the
            // receiver's own, or the one it wrote): the speaker's level is
            // read from then on, and nothing more is set.
            r.w.speakers[2].level_unreadable = false;
            r.w.speakers[2].level = Some(own);
            r.end(Purpose::Switch, Ended::Ready);
            assert!(!r.take().iter().any(|d| matches!(d, Do::SetLevel { .. })), "AirPlay, {name}: a level nobody chose was set");
        }
    }
    // Moved, the slider's level is the AirPlay chime's too.
    let mut r = Rig::with(Kept::default(), world());
    r.cmd(Command::FirstRunAction(A::Chime(id(OFFICE)))).unwrap();
    r.end(Purpose::Chime, Ended::Ready);
    r.cmd(Command::FirstRunAction(A::ChimeVolume(18))).unwrap();
    r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
    assert_eq!(r.job(Purpose::Chime).welcome_level, Some(18));
}

/// The rule the welcome keeps: a test chime stays a test until the person
/// says they heard it or ends the setup. Trying the speaker again from the
/// app's windows plays its chime again, and the window's close keeps an
/// unanswered test for when the window opens again, where the same row
/// asks for the same thing. None of them moves the PC's sound.
#[test]
fn an_unanswered_welcome_test_stays_a_test() {
    use FirstRunAction as A;
    let fresh = || Rig::with(Kept::default(), world());
    let stays = |r: &Rig, what: &str| {
        assert!(!r.has_job(Purpose::Switch) && !r.has_job(Purpose::TryAgain), "{what}: the sound was asked to move");
        assert!(r.sit().place_speaker().is_none(), "{what}: the place changed");
        assert_eq!(r.sit().spot, Spot::ThisPc(Some(out("speakers"))), "{what}: the sound left this PC");
    };
    // *Try Kitchen again*, in Help and on *Speaker missing?*.
    for from in [Surface::Settings, Surface::Panel] {
        for ended in [Ended::NotResponding, Ended::NotFound, Ended::NeedsSecret(Secret::Code)] {
            let what = format!("try again from {from:?} after {ended:?}");
            let mut r = fresh();
            r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
            r.end(Purpose::Chime, ended);
            r.cmd_from(from, Command::TryAgain(id(K))).unwrap();
            stays(&r, &what);
            assert_eq!(r.job(Purpose::Chime).speaker, id(K), "{what}");
            r.end(Purpose::Chime, Ended::Ready);
            stays(&r, &what);
            assert!(matches!(r.sit().first_run, Some(FirstRunStep::Two { speaker, level: Some(_), .. }) if speaker == id(K)), "{what}");
        }
    }
    // With the welcome over, trying again connects the speaker as before.
    let mut r = Rig::new();
    r.cmd(Command::TryAgain(id(K))).unwrap();
    assert!(r.has_job(Purpose::TryAgain) && !r.has_job(Purpose::Chime));

    // The window's close and the window again.
    let on_its_way = |r: &mut Rig| r.cmd(Command::FirstRunAction(A::Chime(id(K)))).map(|_| ()).unwrap();
    let not_responding = |r: &mut Rig| {
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::NotResponding);
    };
    let code_asked = |r: &mut Rig| {
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::NeedsSecret(Secret::Code));
    };
    let played = |r: &mut Rig| {
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::Ready);
    };
    let cases: [(&str, &dyn Fn(&mut Rig)); 4] = [
        ("a chime on its way", &on_its_way),
        ("a chime that didn't play", &not_responding),
        ("a code asked for", &code_asked),
        ("a chime not answered", &played),
    ];
    let close = |r: &mut Rig| {
        for command in crate::shell::main_window::close_commands(true, true) { r.cmd(command).unwrap(); }
    };
    let failure = |r: &Rig| r.sit().pick_failed.map(|p| (p.speaker, p.why, p.by));
    for (what, test) in cases {
        let mut r = fresh();
        test(&mut r);
        let (step, failed) = (r.sit().first_run, failure(&r));
        close(&mut r);
        assert_eq!(r.sit().first_run, None, "{what}: the close ends the welcome for now");
        // Until the window shows again the test waits, and says so: the
        // tray icon opens the window, not the list whose rows switch.
        assert!(r.sit().welcome_waits, "{what}: nothing says the test waits");
        assert!(crate::shell::main_window::tray_opens_window(true, None, r.sit().welcome_waits), "{what}");
        r.wait(60_000);
        stays(&r, what);
        assert!(r.sit().welcome_waits, "{what}: the test stopped waiting by the clock");
        r.cmd(Command::WindowOpened).unwrap();
        assert!(!r.sit().welcome_waits, "{what}");
        assert_eq!(r.sit().first_run, step, "{what}: the welcome isn't where it stood");
        assert_eq!(failure(&r), failed, "{what}: the row doesn't say what it said");
        stays(&r, what);
        let again = if step == Some(FirstRunStep::One) { A::Chime(id(K)) } else { A::ChimeAgain };
        r.cmd(Command::FirstRunAction(again)).unwrap();
        assert_eq!(r.job(Purpose::Chime).speaker, id(K), "{what}: the row plays the chime");
        stays(&r, what);
        // The setup is over at the next close, where nothing waits.
        if step == Some(FirstRunStep::One) {
            r.end(Purpose::Chime, Ended::Ready);
            r.cmd(Command::FirstRunAction(A::Heard)).unwrap();
            r.end(Purpose::Switch, Ended::Ready);
            close(&mut r);
            r.cmd(Command::WindowOpened).unwrap();
            assert_eq!(r.sit().first_run, None, "{what}: heard, the welcome is over");
        }
    }
    // Nothing was tried: the × ends first run until the next start.
    let mut r = fresh();
    close(&mut r);
    assert!(!r.sit().welcome_waits);
    r.cmd(Command::WindowOpened).unwrap();
    assert_eq!(r.sit().first_run, None);
    for (what, test) in cases {
        // The setup ended in the welcome (*Use this PC for now*); the
        // window closes after it, however soon: its close keeps a test
        // only where it is what ended the welcome.
        for later_ms in [0, 200, 5_000] {
            let mut r = fresh();
            test(&mut r);
            for command in [Command::StayOnThisPc, Command::FirstRunAction(A::Close)] {
                r.cmd_from(Surface::Settings, command).unwrap();
            }
            assert_eq!(r.sit().first_run, None, "{what}");
            r.wait(later_ms);
            for command in crate::shell::main_window::close_commands(true, r.sit().first_run.is_some()) { r.cmd(command).unwrap(); }
            assert!(!r.sit().welcome_waits, "{what}: ended by the person, a test waits ({later_ms} ms)");
            r.cmd(Command::WindowOpened).unwrap();
            assert_eq!(r.sit().first_run, None, "{what}: ended by the person, the welcome came back ({later_ms} ms)");
        }
        // The person chose where the sound plays while the window was closed.
        let mut r = fresh();
        test(&mut r);
        close(&mut r);
        let _ = r.cmd(Command::Switch { place: Place::ThisPc, way: None });
        assert!(!r.sit().welcome_waits, "{what}: after a choice, the test still waits");
        r.cmd(Command::WindowOpened).unwrap();
        assert_eq!(r.sit().first_run, None, "{what}: after a choice by the clock, the welcome came back");
    }
    // The window's close is one command to the engine, so that nothing else
    // can be taken for it; without a tray the app quits, the welcome closed.
    use crate::shell::main_window::close_commands;
    assert_eq!(close_commands(true, true).collect::<Vec<_>>(), [Command::WindowClosed]);
    assert_eq!(close_commands(true, false).collect::<Vec<_>>(), [Command::WindowClosed]);
    assert_eq!(close_commands(false, true).collect::<Vec<_>>(), [Command::FirstRunAction(A::Close), Command::Quit]);
}

#[test]
fn welcome_checks_only_the_chime_then_switches_or_closes() {
    use FirstRunAction as A;
    let start = || Rig::with(Kept::default(), world());
    let chime = |r: &mut Rig| {
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::Ready);
    };
    for finish in [A::Heard, A::UseWithoutChecking] {
        let mut r = start();
        chime(&mut r);
        r.cmd(Command::FirstRunAction(A::ChimeVolume(41))).unwrap();
        r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
        assert_eq!(r.job(Purpose::Chime).welcome_level, Some(41));
        r.end(Purpose::Chime, Ended::Ready);
        r.cmd(Command::FirstRunAction(A::DidntHear)).unwrap();
        r.open_panel();
        r.close_panel();
        assert_eq!(r.sit().first_run, Some(FirstRunStep::Two { speaker: id(K), level: Some(41), limit: 100 }));
        assert!(r.sit().place_speaker().is_none());
        assert_eq!(r.restart(world(), StartKind::Normal).sit().first_run, Some(FirstRunStep::One));
        r.cmd(Command::FirstRunAction(A::ChooseAnother)).unwrap();
        assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
        chime(&mut r);
        r.cmd(Command::FirstRunAction(A::ChimeVolume(37))).unwrap();
        r.cmd(Command::FirstRunAction(finish)).unwrap();
        // The level set for the chime is Kitchen's level from this PC.
        assert_eq!(r.job(Purpose::Switch).welcome_level, Some(37));
        r.end(Purpose::Switch, Ended::Ready);
        assert_eq!(r.core.kept().levels.get(&id(K)).map(|l| l.level), Some(37));
        assert_eq!(r.sit().place_speaker(), Some(&id(K)));
        assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
        assert_eq!(r.restart(world(), StartKind::Normal).sit().first_run, None);
        r.cmd(Command::FirstRunAction(A::Done)).unwrap();
        assert_eq!(r.sit().first_run, None);
    }
    for two in [false, true] {
        let mut r = start();
        if two { chime(&mut r); }
        for command in crate::shell::main_window::close_commands(true, true) { r.cmd(command).unwrap(); }
        assert_eq!(r.sit().first_run, None);
        assert_eq!(popup(&r), Some(Popup::WindowClosed));
        assert!(!r.core.kept().first_run_done);
        assert_eq!(r.restart(world(), StartKind::Normal).sit().first_run, Some(FirstRunStep::One));
        r.switch_to(K);
        assert_eq!(r.restart(world(), StartKind::Normal).sit().first_run, None);
    }
}

#[test]
fn welcome_chime_errors_and_busy_answers_belong_to_the_row() {
    use FirstRunAction as A;
    for (error, state) in [(Ended::NotResponding, RowState::NotResponding), (Ended::NotFound, RowState::NotFound)] {
        let mut r = Rig::with(Kept::default(), world());
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::Busy { who: None });
        r.cmd(r.answer(false)).unwrap();
        assert!(!r.has_job(Purpose::Chime));
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.cmd(r.answer(true)).unwrap();
        assert!(!r.job(Purpose::Chime).look_first);
        assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
        r.end(Purpose::Chime, error);
        assert_eq!(row(&r, K), state);
        assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
        assert!(r.sit().place_speaker().is_none());
    }
}

#[test]
fn the_welcome_switch_sets_the_slider_level_even_on_the_current_speaker() {
    use FirstRunAction as A;
    for current in [false, true] {
        for finish in [Command::FirstRunAction(A::Heard), Command::FirstRunAction(A::UseWithoutChecking),
            Command::Switch { place: Place::Speaker(id(K)), way: None }] {
            let mut r = Rig::with(Kept::default(), world());
            if current { r.switch_to(K); }
            r.w.speakers[0].level = Some(64);
            r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
            r.end(Purpose::Chime, Ended::Ready);
            r.cmd(Command::FirstRunAction(A::ChimeVolume(42))).unwrap();
            r.w.speakers[0].max_level = Some(39);
            r.take();
            r.cmd(finish).unwrap();
            if !current { r.end(Purpose::Switch, Ended::Ready); }
            assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
            assert_eq!(r.core.kept().levels[&id(K)].level, 39);
            assert!(r.take().contains(&Do::SetLevel { speaker: id(K), level: 39 }));
        }
    }
}

#[test]
fn a_speaker_without_a_chime_can_be_chosen_in_first_run() {
    use FirstRunAction as A;
    let mut r = Rig::with(Kept::default(), world());
    r.w.speakers[0].can_chime = false;
    r.cmd(Command::FirstRunAction(A::Chime(id(B)))).unwrap();
    let old = r.job(Purpose::Chime);
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    r.event(Event::Connected { gen: old.gen, ended: Ended::Ready });
    assert_eq!(r.sit().first_run, Some(FirstRunStep::Two { speaker: id(K), level: None, limit: 100 }));
    r.cmd(Command::FirstRunAction(A::ChimeAgain)).unwrap();
    assert!(!r.has_job(Purpose::Chime));
    r.cmd(Command::FirstRunAction(A::ChooseAnother)).unwrap();
    assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    // The page has no slider without a chime: a level sent anyway isn't used.
    r.cmd(Command::FirstRunAction(A::ChimeVolume(31))).unwrap();
    r.cmd(Command::FirstRunAction(A::UseWithoutChecking)).unwrap();
    assert_eq!(r.job(Purpose::Switch).welcome_level, None);
    r.end(Purpose::Switch, Ended::Ready);
    assert!(!r.take().contains(&Do::SetLevel { speaker: id(K), level: 31 }));
    assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
}

#[test]
fn an_ordinary_chime_failure_belongs_to_its_surface() {
    let mut r = Rig::with(Kept::default(), world());
    r.cmd_from(Surface::Settings, Command::PlayTestSound(id(K))).unwrap();
    r.end(Purpose::Chime, Ended::Refused);
    let failure = r.sit().pick_failed.unwrap();
    assert_eq!((failure.by, failure.from), (SwitchBy::Switch, SwitchFrom::Window));
    assert!(!r.core.first_run_failure(&failure));
}

#[test]
fn first_run_keeps_the_chime_failure_until_another_choice_or_close() {
    use FirstRunAction as A;
    for (end, why) in [
        (Ended::NoNetwork, PickWhy::NoNetwork), (Ended::Refused, PickWhy::Refused),
        (Ended::CouldntStart, PickWhy::CouldntStart), (Ended::WrongSecret(Secret::Code), PickWhy::WrongSecret(Secret::Code)),
        (Ended::NeedsSecret(Secret::Code), PickWhy::NeedsSecret(Secret::Code)),
    ] {
        let mut r = Rig::with(Kept::default(), world());
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, end.clone());
        assert_eq!(r.sit().first_run, Some(FirstRunStep::One));
        assert_eq!(r.sit().pick_failed.map(|p| (p.speaker, p.why)), Some((id(K), why.clone())));
        assert_eq!(r.core.recs[&id(K)].last_try, Some(why));
        r.cmd(Command::FirstRunAction(A::Chime(id(B)))).unwrap();
        assert!(r.sit().pick_failed.is_none());
        r.end(Purpose::Chime, end);
        r.cmd(Command::FirstRunAction(A::Close)).unwrap();
        r.cmd(Command::FirstRunAction(A::ShowAgain)).unwrap();
        assert!(r.sit().pick_failed.is_none());
    }
}

#[test]
fn the_welcome_switch_takes_the_level_when_confirmation_is_answered() {
    use FirstRunAction as A;
    let mut r = Rig::with(Kept::default(), world());
    r.w.screen_reader = true;
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    r.end(Purpose::Chime, Ended::Ready);
    r.cmd(Command::FirstRunAction(A::ChimeVolume(40))).unwrap();
    r.cmd(Command::FirstRunAction(A::Heard)).unwrap();
    assert!(matches!(r.sit().confirm_in_panel.map(|q| q.what), Some(Confirm::ScreenReader { .. })));
    r.cmd(Command::FirstRunAction(A::ChimeVolume(10))).unwrap();
    r.cmd(r.answer(true)).unwrap();
    assert_eq!(r.job(Purpose::Switch).welcome_level, Some(10));
    assert!(!r.core.kept().levels.contains_key(&id(K)));
    r.cmd(Command::FirstRunAction(A::ChimeVolume(30))).unwrap();
    r.end(Purpose::Switch, Ended::Ready);
    assert_eq!(r.core.kept().levels[&id(K)].level, 10);
    assert!(r.take().contains(&Do::SetLevel { speaker: id(K), level: 10 }));
}

#[test]
fn another_switch_to_the_welcome_speaker_finishes_step_two() {
    use FirstRunAction as A;
    let mut r = Rig::with(Kept::default(), world());
    r.w.speakers[0].can_chime = false;
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    r.cmd(Command::FirstRunAction(A::UseWithoutChecking)).unwrap();
    r.end(Purpose::Switch, Ended::NeedsSecret(Secret::Code));
    r.open_panel();
    r.close_panel();
    assert_eq!(r.sit().pick_failed.unwrap().why, PickWhy::NeedsSecret(Secret::Code));
    r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
    r.end(Purpose::Switch, Ended::Refused);
    r.open_panel();
    r.close_panel();
    assert_eq!(r.sit().pick_failed.unwrap().why, PickWhy::Refused);
    r.switch_to(B);
    assert!(matches!(r.sit().first_run, Some(FirstRunStep::Two { .. })));
    r.switch_to(K);
    assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
    assert!(r.core.kept().first_run_done);

    r.cmd(Command::FirstRunAction(A::ShowAgain)).unwrap();
    r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
    r.take();
    r.cmd(Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
    assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
    assert!(!r.take().iter().any(|action| matches!(action, Do::SetLevel { .. } | Do::Connect(_))));
}

#[test]
fn the_tray_switch_carries_the_welcome_level_and_heard_can_update_it() {
    use FirstRunAction as A;
    for heard in [false, true] {
        let mut r = Rig::with(Kept::default(), world());
        r.cmd(Command::FirstRunAction(A::Chime(id(K)))).unwrap();
        r.end(Purpose::Chime, Ended::Ready);
        r.cmd(Command::FirstRunAction(A::ChimeVolume(10))).unwrap();
        r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
        let job = r.job(Purpose::Switch);
        assert_eq!(job.welcome_level, Some(10));
        let expected = if heard {
            r.cmd(Command::FirstRunAction(A::ChimeVolume(14))).unwrap();
            r.cmd(Command::FirstRunAction(A::Heard)).unwrap();
            assert_eq!(r.job(Purpose::Switch).gen, job.gen);
            14
        } else { 10 };
        r.event(Event::Connected { gen: job.gen, ended: Ended::Ready });
        assert!(r.take().contains(&Do::SetLevel { speaker: id(K), level: expected }));
        assert_eq!(r.sit().first_run, Some(FirstRunStep::Three { speaker: id(K) }));
    }
}

/// Kitchen, the Sonos room that played, left its group, and Bedroom, which
/// leads the rest, says it plays this PC's stream: the place follows the
/// sound to Bedroom, where it goes on as it was. Nothing is sent to either
/// room, Windows and the players are left alone, and the person is told
/// by the clock where the sound plays now.
#[test]
fn the_place_follows_the_sound_to_the_room_that_leads_the_group_now() {
    let mut r = Rig::playing_on_kitchen();
    r.speaker(K, SpeakerSignal::MovedTo { to: id(B) });
    let sit = r.sit();
    assert_eq!(sit.spot, Spot::Speaker(id(B)));
    assert_eq!(sit.doing, Doing::Playing);
    assert_eq!(popup(&r), Some(Popup::PlayingOn { speaker: id(B) }));
    let dos = r.take();
    assert!(dos.iter().all(|d| matches!(d, Do::Save)), "{dos:?}");
    assert_eq!(r.status(SPOTIFY), PlayerStatus::Playing);
    // Said of a room that isn't the place, it changes nothing.
    r.speaker(K, SpeakerSignal::MovedTo { to: id(OFFICE) });
    assert_eq!(r.sit().spot, Spot::Speaker(id(B)));
    assert!(r.take().is_empty());
}

#[test]
fn a_pick_with_no_completion_leaves_connecting_and_ignores_a_late_success() {
    for from in [Surface::Tray, Surface::Panel] {
        let mut r = Rig::new();
        r.cmd_from(from, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
        let gen = r.job(Purpose::Switch).gen;
        r.wait_long(300_000);
        assert!(r.core.switch_generation().is_none(), "{from:?} still connecting after five minutes");
        assert!(r.sit().pick_failed.is_some());
        assert!(r.out.contains(&Do::Supersede(gen)));
        r.event(Event::Connected { gen, ended: Ended::Ready });
        assert!(matches!(r.sit().spot, Spot::ThisPc(_)));
    }
}

#[test]
fn picks_and_pairing_have_deadlines_on_both_surfaces() {
    for from in [Surface::Tray, Surface::Panel] {
        for (speaker, budget) in [(K, numbers::PICK_NATIVE_MS), (OFFICE, numbers::PICK_AIRPLAY_MS)] {
            let mut r = Rig::new();
            r.cmd_from(from, Command::Switch { place: Place::Speaker(id(speaker)), way: None }).unwrap();
            r.wait_long(budget - 1);
            assert!(r.sit().picking.is_some());
            r.wait(1);
            assert_eq!(r.sit().pick_failed.unwrap().why, PickWhy::NotResponding);
            assert!(r.jobs.is_empty());
        }
        for entered in [false, true] {
            let mut r = Rig::new();
            r.cmd_from(from, Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
            let job = r.job(Purpose::Switch);
            assert!(job.ask_for_secret);
            assert_eq!(job.in_window, from == Surface::Panel);
            r.wait_long(numbers::PICK_AIRPLAY_MS - 1);
            r.core.pairing(job.gen, true, r.now);
            r.wait_long(numbers::PICK_CODE_MS - 1);
            assert!(r.sit().picking.is_some());
            if entered {
                r.core.pairing(job.gen, false, r.now);
                r.wait_long(numbers::PICK_AIRPLAY_MS - 1);
                r.end(Purpose::Switch, Ended::Ready);
                assert_eq!(r.sit().spot, Spot::Speaker(id(OFFICE)));
                assert!(r.sit().pick_failed.is_none());
            } else {
                // A duplicate phase notification cannot extend the code window.
                r.core.pairing(job.gen, true, r.now);
                r.wait(1);
                assert_eq!(r.sit().pick_failed.unwrap().why, PickWhy::NeedsSecret(Secret::Code));
            }
            assert!(r.sit().picking.is_none());
        }
    }
}

#[test]
fn leaving_a_pick_immediately_rejects_its_late_code_and_connection() {
    for from in [Surface::Tray, Surface::Panel] {
        for asking in [false, true] {
            let newer = Command::Switch { place: Place::Speaker(id(B)), way: None };
            let pc = Command::Switch { place: Place::ThisPc, way: None };
            for leave in [Command::CancelSwitch, pc, Command::Quit, newer.clone()] {
                let mut r = Rig::new();
                r.cmd_from(from, Command::Switch { place: Place::Speaker(id(OFFICE)), way: None }).unwrap();
                let old = r.job(Purpose::Switch);
                r.core.pairing(old.gen, asking, r.now);
                r.take();
                r.cmd_from(from, leave.clone()).unwrap();
                assert!(r.take().contains(&Do::Supersede(old.gen)));
                r.core.pairing(old.gen, !asking, r.now);
                r.event(Event::Connected { gen: old.gen, ended: Ended::Ready });
                if leave == newer {
                    assert_eq!(r.job(Purpose::Switch).speaker, id(B));
                    r.end(Purpose::Switch, Ended::Ready);
                    assert_eq!(r.sit().spot, Spot::Speaker(id(B)));
                } else {
                    assert!(matches!(r.sit().spot, Spot::ThisPc(_)));
                }
                assert!(r.sit().picking.is_none());
            }
        }
    }
}

#[test]
fn a_test_chime_with_no_answer_expires_and_a_later_pick_ends_it() {
    for asking in [false, true] {
        let mut r = Rig::new();
        let chime = Command::PlayChime { speaker: id(OFFICE), confirmed: true };
        r.cmd_from(Surface::Panel, chime.clone()).unwrap();
        let gen = r.job(Purpose::Chime).gen;
        r.core.pairing(gen, asking, r.now);
        r.wait_long(if asking { numbers::PICK_CODE_MS } else { numbers::PICK_AIRPLAY_MS });
        assert!(r.out.contains(&Do::Supersede(gen)));
        assert_eq!(r.sit().pick_failed.unwrap().why,
            if asking { PickWhy::NeedsSecret(Secret::Code) } else { PickWhy::NotResponding });

        r.cmd_from(Surface::Panel, chime).unwrap();
        let gen = r.job(Purpose::Chime).gen;
        r.cmd_from(Surface::Tray, Command::Switch { place: Place::Speaker(id(K)), way: None }).unwrap();
        assert!(r.out.contains(&Do::Supersede(gen)));
        r.event(Event::Connected { gen, ended: Ended::Ready });
        r.end(Purpose::Switch, Ended::Ready);
        assert_eq!(r.sit().spot, Spot::Speaker(id(K)));
    }
}
