//! Examples of the situation-based surfaces, including their shared word checks.

use super::by_clock;
use super::command::{Command, DelayStep, NoticeKind, Open, Refusal, VolumeOwner};
use super::facts::*;
use super::panel::*;
use super::scene::*;
use super::situation::*;
use super::state::{PcOutputId, Place, Secret, SpeakerId};
use super::text::{Lang, LocalTime};

use super::samples::*;

fn check_act(act: &Act, check: &impl Fn(&str)) {
    check(&act.label);
    if let Some(spoken) = &act.spoken {
        check(spoken);
    }
}
fn check_question(q: &QuestionView, check: &impl Fn(&str)) {
    check(&q.title);
    check(&q.sentence);
    check_act(&q.yes, check);
    check_act(&q.no, check);
}

// Walk the actual display and accessibility fields.
fn view(s: &Scene) -> Panel {
    let p = panel(s);
    let twins: Vec<_> = s
        .speakers
        .iter()
        .filter(|sp| {
            s.speakers
                .iter()
                .any(|other| other.id != sp.id && other.name == sp.name)
        })
        .filter_map(|sp| sp.address.as_ref().map(|a| format!("{} ({a})", sp.name)))
        .collect();
    let check = |words: &str| {
        check_words_allowing("scene", "surface", words, &twins);
        let lower = words.to_lowercase();
        assert!(!lower.contains("resume"), "{words}");
        if lower.contains("pause") {
            let paused = s.situation.standing.iter().find_map(|v| match v {
                Standing::PausedAtSpeaker { speaker } => {
                    Some(format!("{} is paused", s.speaker_name(speaker)))
                }
                _ => None,
            });
            // A player its pause stopped, while the speaker plays again.
            let player = s.situation.standing.iter().find_map(|v| match v {
                Standing::PausedPlayer { app, .. } => Some(format!("{app} is paused on this PC")),
                _ => None,
            });
            let said_of_player = player.as_ref().is_some_and(|line| {
                words == line || words == format!("Stream To Speaker – {} · {line}", p.place.name)
            });
            assert!(said_of_player || (paused.is_some() && (Some(words) == paused.as_deref() || words == "Paused on the speaker" ||
                words == format!("Stream To Speaker – {} · Paused on the speaker", p.place.name) ||
                words == "It was paused with its own buttons or app, so this PC’s sound isn’t heard there.")), "{words}");
        }
    };
    let optional = |word: &Option<String>| {
        if let Some(w) = word {
            check(w);
        }
    };
    let action = |act: &Option<Act>| {
        if let Some(a) = act {
            check_act(a, &check);
        }
    };
    let figured = |f: &Figured| {
        check(&[f.before.as_str(), &f.figure, &f.after].concat());
    };
    check(&p.place.name);
    optional(&p.place.output);
    check(&p.place.state.text);
    action(&p.place.state.link);
    if let Some(v) = &p.place.volume {
        check(&v.number);
        check(&v.muted_text);
        check(&v.spoken);
        check(&v.mute_spoken);
    }
    let pc = &p.list.this_pc;
    check(&pc.name);
    check(&pc.output);
    optional(&pc.tooltip);
    for o in &pc.outputs {
        check(&o.name);
        check(&o.tooltip);
    }
    if let Some(line) = &p.list.search {
        check(&line.text);
        action(&line.link);
    }
    for row in &p.list.rows {
        check(&row.name);
        optional(&row.text);
        action(&row.link);
        optional(&row.tooltip);
        check_act(&row.gear, &check);
        check(&row.spoken);
    }
    match &p.about {
        About::Empty => (),
        About::Line { text, link } | About::Search(SearchLine { text, link, .. }) => {
            check(text);
            action(link);
        }
        About::Question(q) => check_question(q, &check),
        About::Note(n) => {
            check(&n.title);
            check(&n.sentence);
            action(&n.button);
            action(&n.close);
        }
        About::Delay(d) => {
            match &d.head {
                DelayHead::One(f) => figured(f),
                DelayHead::Ways { label, lines } => {
                    check(label);
                    for l in lines {
                        check(&l.name);
                        figured(&l.gives);
                        action(&l.connecting);
                        check(&l.spoken);
                    }
                }
            }
            for row in &d.rows {
                check(&row.question);
                check(&row.verb);
                check_act(&row.small, &check);
                check_act(&row.large, &check);
            }
            optional(&d.line);
        }
    }
    if let Some(n) = &p.notice {
        check(&n.text);
        action(&n.link);
        for a in &n.other_links { check_act(a, &check); }
        action(&n.close);
    }
    for act in &p.links {
        check_act(act, &check);
    }
    if let Some(shown) = by_clock::popup(s) {
        let v = shown.what;
        check(&v.title);
        optional(&v.sentence);
        action(&v.button);
        check_act(&v.close, &check);
    }
    if let Some(shown) = by_clock::confirmation(s) {
        check_question(&shown.what, &check);
    }
    let tray = by_clock::tray(s);
    check(&tray.tooltip);
    for entry in tray.menu {
        check(&entry.label);
    }
    let w = by_clock::window_words(s);
    if let Some(strip) = &w.strip { check(strip); }
    check(&w.title);
    check(&w.sentence);
    check_act(&w.quit, &check);
    p
}

fn moment(s: &Scene, name: &str, state: &str, sign: Sign) -> About {
    let p = view(s);
    assert_eq!(p.place.name, name);
    assert_eq!(
        p.place.output,
        if name == "This PC" {
            s.outputs.first().map(|o| s.output_label(o))
        } else {
            None
        }
    );
    assert_eq!(
        (p.place.state.text.as_str(), p.place.state.sign),
        (state, sign)
    );
    p.about
}
fn assert_button(button: Option<&Act>, expected: Option<(&str, Command)>) {
    assert_eq!(
        button.map(|a| (a.label.as_str(), &a.command)),
        expected.as_ref().map(|(s, c)| (*s, c))
    );
}
fn assert_note(
    about: About,
    mark: Mark,
    title: &str,
    sentence: &str,
    button: Option<(&str, Command)>,
    close: bool,
) {
    let About::Note(n) = about else {
        panic!("expected a note: {about:?}")
    };
    assert_eq!(
        (n.mark, n.title.as_str(), n.sentence.as_str()),
        (mark, title, sentence)
    );
    assert_button(n.button.as_ref(), button);
    assert_eq!(
        n.close.map(|a| (a.label, a.command)),
        close.then(|| ("Close".to_string(), Command::CloseNote))
    );
}
fn delay(about: About) -> DelayControls {
    let About::Delay(d) = about else {
        panic!("expected delay: {about:?}")
    };
    d
}
fn first_delay(doing: Doing, state: &str, sign: Sign, dimmed: bool) {
    let mut s = scene();
    s.situation.doing = doing;
    let d = delay(moment(&s, "Kitchen", state, sign));
    assert_eq!(d.speaker, kitchen());
    assert_eq!(d.dimmed, dimmed);
    assert_eq!(d.line, None);
    assert_eq!(
        d.head,
        DelayHead::One(Figured {
            before: "Kitchen’s delay is ".into(),
            figure: "about 150 ms".into(),
            after: ".".into()
        })
    );
    for (r, remove) in d.rows.iter().zip([true, false]) {
        assert_eq!(r.enabled, !dimmed);
        let (question, verb) = if remove {
            ("Sound lags the video?", "Less delay")
        } else {
            ("Sound cutting out?", "More delay")
        };
        assert_eq!((r.question.as_str(), r.verb.as_str()), (question, verb));
        for (button, ms) in [(&r.small, 25), (&r.large, 100)] {
            assert_eq!(button.label, format!("{ms} ms"));
            assert_eq!(button.spoken.as_ref().unwrap(), &format!("{ms} ms {}", verb.to_lowercase()));
            let step = if remove {
                DelayStep::Remove(ms)
            } else {
                DelayStep::Add(ms)
            };
            assert_eq!(
                button.command,
                Command::ChangeDelay {
                    speaker: kitchen(),
                    step
                }
            );
        }
    }
}

#[test]
fn the_tray_tooltip_says_why_the_icon_is_amber_over_this_pc() {
    let s = named("pc-kitchen-stopped-responding");
    let tray = by_clock::tray(&s);
    assert!(tray.amber && !tray.accent);
    assert_eq!(tray.tooltip, "Stream To Speaker – This PC · Playing · Kitchen stopped responding");
    // No failure stands: the place and what it does, nothing more.
    let s = named("pc-kitchen-available-again");
    let tray = by_clock::tray(&s);
    assert!(!tray.amber);
    assert_eq!(tray.tooltip, "Stream To Speaker – This PC · Playing");
    // A speaker as the place says its trouble in its own state.
    let s = named("kitchen-not-responding-trying");
    assert_eq!(by_clock::tray(&s).tooltip, "Stream To Speaker – Kitchen · Not responding. Trying again…");
}

/// A pair with a speaker missing says so in its state's place, and what a
/// click does: it can't play yet, so the row is grey and does nothing.
#[test]
fn a_pair_with_a_speaker_missing_says_it_cant_play_yet() {
    let mut s = scene();
    let pair = id("bedroom");
    let mut row = seen(pair.clone(), "Bedroom");
    row.kind = SpeakerKind::HomePodPair;
    s.speakers.push(row);
    s.situation.speakers.push(SpeakerNow {
        id: pair.clone(),
        state: RowState::PairWaiting { found: 1, of: 2 },
        way: WayChoice::Native,
        is_place: false,
        can_chime: false,
    });
    let drawn = speaker_row(&s, s.speaker(&pair).unwrap());
    assert_eq!(drawn.text.as_deref(), Some("1 of 2 found · can’t play yet"));
    assert_eq!(drawn.spoken, "Bedroom, 1 of 2 found, can’t play yet");
    assert!(drawn.grey && drawn.command.is_none());
    assert_eq!(drawn.tooltip.as_deref(), Some("Bedroom needs both HomePods to play. This PC has found 1 of 2."));
    assert_button(drawn.link.as_ref(), Some(("Why?", Command::Open(Open::SpeakerMissing(Some(pair))))));
    view(&s);
}

/// Two speakers that play as one carry the pair glyph: a Sonos stereo
/// pair as a HomePod pair does.
#[test]
fn a_sonos_stereo_pair_shows_the_pair_icon() {
    let s = scene();
    let mut pair = seen(id("bedroom"), "Bedroom");
    pair.kind = SpeakerKind::SonosPair;
    assert_eq!(speaker_row(&s, &pair).icon, RowIcon::HomePodPair);
    assert_eq!(speaker_row(&s, &seen(id("den"), "Den")).icon, RowIcon::Speaker);
}

#[test]
fn sound_plays_on_kitchen() {
    first_delay(Doing::Playing, "Playing", Sign::Bars, false);
}
#[test]
fn nothing_plays_on_kitchen() {
    first_delay(Doing::NothingPlaying, "Nothing playing", Sign::Still, false);
}
#[test]
fn sound_starts_and_connects() {
    first_delay(Doing::Connecting, "Connecting…", Sign::Spinner, true);
}

fn seconds_ahead(doing: Doing, cause: Cause) {
    let mut s = scene();
    s.situation.doing = doing;
    s.situation.note = Some(Note {
        ahead: Some(Ahead::Connecting),
        ..note(cause)
    });
    assert_note(
        moment(
            &s,
            "Kitchen",
            "Not responding. Trying again…",
            Sign::SpinnerWarn,
        ),
        Mark::Warn,
        "Kitchen isn’t responding",
        "Trying again. If that doesn’t work, the sound moves to this PC.",
        Some(("Switch to this PC now", to_pc())),
        false,
    );
}
#[test]
fn start_has_waited_two_seconds() {
    seconds_ahead(
        Doing::Connecting,
        Cause::NotRespondingAtStart {
            speaker: kitchen(),
            why: Away::NotResponding,
        },
    );
}
#[test]
fn speaker_stops_during_play() {
    seconds_ahead(Doing::Trying, stopped());
}

fn moved_note(n: Note, mark: Mark, title: &str, sentence: &str, button: Option<(&str, Command)>) {
    let mut s = pc();
    s.situation.note = Some(n);
    assert_note(
        moment(&s, "This PC", "Playing", Sign::Bars),
        mark,
        title,
        sentence,
        button,
        true,
    );
}
#[test]
fn moved_after_tries() {
    moved_note(
        note(stopped()),
        Mark::Warn,
        "Kitchen stopped responding",
        "The app moved the sound to this PC at 21:14.",
        Some(("Try Kitchen again", Command::TryAgain(kitchen()))),
    );
}
#[test]
fn speaker_can_play_again() {
    moved_note(
        Note {
            available_again: true,
            ..note(stopped())
        },
        Mark::Info,
        "Kitchen is available again",
        "The sound stays on this PC until you switch.",
        Some(("Switch to Kitchen", switch_to(kitchen()))),
    );
}
#[test]
fn someone_else_plays() {
    moved_note(
        note(Cause::PlayingElse {
            speaker: kitchen(),
            who: None,
        }),
        Mark::Warn,
        "Kitchen is playing something else",
        "Switching back stops what is playing there.",
        Some(("Switch to Kitchen", switch_to(kitchen()))),
    );
}
#[test]
fn asks_for_its_code_again() {
    moved_note(
        note(Cause::NeedsSecret {
            speaker: kitchen(),
            secret: Secret::Code,
        }),
        Mark::Warn,
        "Kitchen asks for its code again",
        "The app moved the sound to this PC at 21:14.",
        Some(("Enter the code…", Command::Open(Open::Pair(kitchen())))),
    );
}
#[test]
fn speaker_away_while_quiet() {
    let mut s = scene();
    s.situation.doing = Doing::NothingPlaying;
    s.situation.away = Some(Away::NotFound);
    s.situation.note = Some(Note {
        ahead: Some(Ahead::WhenSoundStarts),
        ..note(Cause::NotRespondingAtStart {
            speaker: kitchen(),
            why: Away::NotFound,
        })
    });
    assert_note(
        moment(&s, "Kitchen", "Not found", Sign::Warn),
        Mark::Warn,
        "Kitchen can’t be found",
        "If Kitchen still can’t play when sound starts, the sound plays on this PC.",
        Some(("Switch to this PC", to_pc())),
        true,
    );
}
fn assert_connecting(s: &Scene) {
    let About::Line { text, link } = moment(s, "This PC", "Playing", Sign::Bars) else {
        panic!("connecting line")
    };
    assert_eq!(
        text,
        "Connecting to Kitchen. The sound stays on this PC and moves when Kitchen is ready."
    );
    assert_button(link.as_ref(), Some(("Cancel", Command::CancelSwitch)));
    assert_eq!(
        link.unwrap().spoken.as_deref(),
        Some("Cancel connecting to Kitchen")
    );
}
#[test]
fn clicked_a_row() {
    let mut s = pc();
    s.situation.picking = Some(pick(kitchen()));
    assert_connecting(&s);
}
#[test]
fn another_speakers_note_stands() {
    let mut s = pc();
    let bed = id("bed");
    s.speakers.push(seen(bed.clone(), "Bedroom"));
    s.situation.picking = Some(pick(kitchen()));
    s.situation.note = Some(note(Cause::StoppedResponding {
        speaker: bed.clone(),
        vpn: None,
    }));
    assert_note(
        moment(&s, "This PC", "Playing", Sign::Bars),
        Mark::Warn,
        "Bedroom stopped responding",
        "The app moved the sound to this PC at 21:14.",
        Some(("Try Bedroom again", Command::TryAgain(bed))),
        true,
    );
}
#[test]
fn clicked_the_notes_own_button() {
    let mut s = pc();
    s.situation.picking = Some(Picking {
        by: SwitchBy::TryAgain,
        ..pick(kitchen())
    });
    s.situation.note = Some(note(stopped()));
    assert_connecting(&s);
}
#[test]
fn switch_didnt_get_ready() {
    moved_note(
        note(Cause::DidntGetReady {
            speaker: kitchen(),
            why: PickWhy::NotResponding,
        }),
        Mark::Warn,
        "Kitchen didn’t respond",
        "The sound is still on this PC.",
        Some(("Try Kitchen again", Command::TryAgain(kitchen()))),
    );
}
#[test]
fn switch_was_blocked_on_this_pc() {
    // Windows refused the connection on this PC (a VPN that blocks what
    // is outside its tunnel, a firewall): the note says that, not that
    // the speaker was silent or can't be found.
    moved_note(
        note(Cause::DidntGetReady {
            speaker: kitchen(),
            why: PickWhy::BlockedHere,
        }),
        Mark::Warn,
        "This PC blocked the connection to Kitchen",
        "The sound is still on this PC.",
        Some(("Try Kitchen again", Command::TryAgain(kitchen()))),
    );
    // Its row says it, with the way to what does that and what to do.
    let p = view(&super::samples::named("pc-kitchen-blocked-here"));
    let row = p.list.rows.iter().find(|r| r.place == Place::Speaker(kitchen())).unwrap();
    assert_eq!(row.text.as_deref(), Some("Blocked on this PC"));
    assert_eq!(row.spoken, "Kitchen, blocked on this PC");
    assert_eq!(row.mark, Some(Mark::Warn));
    assert!(matches!(row.link.as_ref().map(|l| &l.command), Some(Command::Open(Open::CantHear(Some(id)))) if *id == kitchen()));
    // While Kitchen stays the place, the note says what is so now.
    let About::Note(n) = view(&super::samples::named("kitchen-away-blocked-here")).about else { panic!("expected a note") };
    assert_eq!(n.title, "This PC is blocking the connection to Kitchen");
}
#[test]
fn headphones_connected() {
    let mut s = pc();
    s.outputs = vec![output("Headphones", OutputKind::Headphones)];
    s.situation.pc_output = Some(s.outputs[0].id.clone());
    on_pc(&mut s);
    s.situation.note = Some(note(Cause::HeadphonesConnected {
        before: kitchen(),
        name: "Headphones".into(),
    }));
    assert_note(
        moment(&s, "This PC", "Playing", Sign::Bars),
        Mark::Info,
        "Headphones connected",
        "The sound moved here from Kitchen.",
        Some(("Switch to Kitchen", switch_to(kitchen()))),
        true,
    );
}
#[test]
fn headphones_disconnected() {
    for (kind, name, sentence) in [
        (OutputKind::Speakers, "Speakers", "The sound moved to this PC’s speakers at 21:14."),
        (OutputKind::Display, "Desk monitor", "The sound moved to Desk monitor at 21:14."),
        (OutputKind::Other, "USB audio", "The sound moved to USB audio at 21:14."),
    ] {
        let mut s = pc();
        s.outputs = vec![output(name, kind)];
        s.situation.pc_output = Some(s.outputs[0].id.clone());
        on_pc(&mut s);
        s.situation.note = Some(note(Cause::HeadphonesGone { before: kitchen(), name: "Headphones".into() }));
        assert_eq!(view(&s).place.output.as_deref(), Some(name));
        assert_note(
            moment(&s, "This PC", "Playing", Sign::Bars),
            Mark::Info,
            "Headphones disconnected",
            sentence,
            Some(("Switch to Kitchen", switch_to(kitchen()))),
            true,
        );
    }
}
#[test]
fn sound_stayed_at_start() {
    moved_note(
        note(Cause::PlayingAtStart { speaker: kitchen() }),
        Mark::Info,
        "The sound stayed on this PC",
        "It was playing here when the app started.",
        Some(("Switch to Kitchen", switch_to(kitchen()))),
    );
}
#[test]
fn pc_without_an_output() {
    let mut s = pc();
    s.outputs.clear();
    s.situation.pc_output = None;
    on_pc(&mut s);
    s.situation.doing = Doing::NothingToPlayOn;
    assert_eq!(
        moment(
            &s,
            "This PC",
            "This PC has nothing to play on right now.",
            Sign::Warn
        ),
        About::Line {
            text: "Click a speaker to play this PC’s sound on it.".into(),
            link: None
        }
    );
    let v = view(&s).place.volume.unwrap();
    assert!(v.dimmed);
    assert!(v.owner.is_none());
}

#[test]
fn pc_whose_output_windows_cant_play_on_says_so_under_the_outputs_name_and_keeps_its_list() {
    let mut s = pc();
    s.situation.doing = Doing::OutputWontPlay;
    moment(&s, "This PC", "This output isn’t playing. Still trying.", Sign::Warn);
    assert_eq!(view(&s).place.output, Some(s.output_label(&s.outputs[0])));
    // An output that left the list meanwhile is nothing to play on.
    s.outputs.clear();
    assert_eq!(view(&s).place.state.text, "This PC has nothing to play on right now.");
}

#[test]
fn every_cause_and_form_has_the_rules_button_mark_and_close() {
    use Cause::*;
    let k = kitchen();
    let mut causes = vec![
        stopped(),
        NetworkLost {
            speaker: k.clone(),
            kind: ConnKind::WiFi,
        },
        NetworkLost {
            speaker: k.clone(),
            kind: ConnKind::Wired,
        },
        NeedsSecret {
            speaker: k.clone(),
            secret: Secret::Code,
        },
        NeedsSecret {
            speaker: k.clone(),
            secret: Secret::Password,
        },
        PlayingElse {
            speaker: k.clone(),
            who: None,
        },
        PlayingElse {
            speaker: k.clone(),
            who: Some("LAPTOP-7Q2K".into()),
        },
        Disconnected { speaker: k.clone() },
        GroupedInto {
            speaker: k.clone(),
            with: "Living Room".into(),
        },
        OtherNetwork { speaker: k.clone() },
        Removed { speaker: k.clone() },
        PlayingAtStart { speaker: k.clone() },
        HeadphonesGone {
            before: k.clone(),
            name: "Headphones".into(),
        },
        HeadphonesConnected {
            before: k.clone(),
            name: "Display".into(),
        },
        SwitchedAfterQuiet { from: k.clone() },
    ];
    for name in [None, Some("Corp VPN".into())] {
        causes.push(StoppedResponding {
            speaker: k.clone(),
            vpn: Some(NetJoined {
                name,
                at: LocalTime::new(21, 13),
            }),
        });
    }
    for why in [Away::NotResponding, Away::NotFound, Away::NoNetwork] {
        causes.push(NotRespondingAtStart {
            speaker: k.clone(),
            why,
        });
    }
    for why in [
        PickWhy::NotResponding,
        PickWhy::NotFound,
        PickWhy::NoNetwork,
        PickWhy::NeedsSecret(Secret::Code),
        PickWhy::NeedsSecret(Secret::Password),
        PickWhy::WrongSecret(Secret::Code),
        PickWhy::WrongSecret(Secret::Password),
        PickWhy::CouldntStart,
        PickWhy::Refused,
    ] {
        causes.push(DidntGetReady {
            speaker: k.clone(),
            why,
        });
    }
    for cause in causes {
        for (ahead, available_again) in [
            (None, false),
            (None, true),
            (Some(Ahead::Connecting), false),
            (Some(Ahead::WhenSoundStarts), false),
        ] {
            for at in [None, Some(LocalTime::new(21, 14))] {
                let n = Note {
                    cause: cause.clone(),
                    ahead,
                    available_again,
                    at,
                };
                let mut s = if ahead.is_none() { pc() } else { scene() };
                s.situation.doing = match ahead {
                    Some(Ahead::Connecting) => Doing::Trying,
                    Some(Ahead::WhenSoundStarts) => Doing::NothingPlaying,
                    None => Doing::Playing,
                };
                s.situation.note = Some(n.clone());
                if !n.shows() {
                    assert!(!matches!(view(&s).about, About::Note(_)));
                    continue;
                }
                if ahead.is_none() {
                    s.situation.popups.popup = Some(shown(Popup::Note(n.clone())));
                }
                let About::Note(v) = view(&s).about else {
                    panic!("{n:?}")
                };
                assert_eq!(v.mark, if n.failure() { Mark::Warn } else { Mark::Info });
                assert_eq!(
                    v.close.as_ref().map(|a| &a.command),
                    n.can_close().then_some(&Command::CloseNote)
                );
                let expected = n.button().map(|b| match b {
                    NoteButton::TryAgain(id) => ("Try Kitchen again", Command::TryAgain(id)),
                    NoteButton::SwitchTo(id) => ("Switch to Kitchen", switch_to(id)),
                    NoteButton::SwitchToThisPc => (
                        if ahead == Some(Ahead::Connecting) {
                            "Switch to this PC now"
                        } else {
                            "Switch to this PC"
                        },
                        to_pc(),
                    ),
                    NoteButton::EnterSecret(id, secret) => (
                        if secret == Secret::Code {
                            "Enter the code…"
                        } else {
                            "Enter the password…"
                        },
                        Command::Open(Open::Pair(id)),
                    ),
                });
                assert_button(v.button.as_ref(), expected);
                if available_again {
                    assert_eq!(v.title, "Kitchen is available again");
                    assert_eq!(v.sentence, "The sound stays on this PC until you switch.");
                }
                if let Some(a) = ahead {
                    assert_eq!(
                        v.sentence,
                        if a == Ahead::Connecting {
                            "Trying again. If that doesn’t work, the sound moves to this PC."
                        } else if matches!(cause, Cause::Disconnected { .. }) {
                            "Another device may be using Kitchen, so the next sound plays on this PC."
                        } else {
                            "If Kitchen still can’t play when sound starts, the sound plays on this PC."
                        }
                    );
                }
                if let Some(p) = by_clock::popup(&s) {
                    assert_eq!(p.what.title, v.title);
                    let current = !available_again && !matches!(cause, HeadphonesGone { .. } | HeadphonesConnected { .. }
                        | PlayingAtStart { .. } | SwitchedAfterQuiet { .. } | DidntGetReady { .. } | OtherNetwork { .. });
                    assert_eq!(p.what.sentence.as_deref(), Some(if current { "The sound is on this PC." } else { &v.sentence }));
                    assert_eq!(p.what.button, v.button);
                    assert_eq!(p.what.close.command, Command::ClosePopup);
                }
            }
        }
    }
}

#[test]
fn status_lines_follow_precedence_and_link_to_the_right_page() {
    let k = kitchen();
    let app = Standing::AppElsewhere {
        app: "Chrome".into(),
        output: PcOutputId::new("o"),
    };
    for (doing, standing, away, sign, text, link) in [
        (
            Doing::Playing,
            vec![
                app.clone(),
                Standing::RoomJoined {
                    room: "Bedroom".into(),
                },
            ],
            None,
            Sign::Bars,
            "Playing · Chrome on this PC",
            Some(("Why?", Open::CantHear(Some(k.clone())))),
        ),
        (
            Doing::Playing,
            vec![Standing::RoomJoined { room: "Bedroom".into() }],
            None,
            Sign::Bars,
            "Playing · now also in Bedroom",
            None,
        ),
        (
            Doing::Playing,
            vec![app.clone()],
            None,
            Sign::Bars,
            "Playing · Chrome on this PC",
            Some(("Why?", Open::CantHear(Some(k.clone())))),
        ),
        (
            Doing::NothingPlaying,
            vec![app],
            None,
            Sign::Still,
            "Chrome plays on this PC",
            Some(("Why?", Open::CantHear(Some(k.clone())))),
        ),
        (
            Doing::Playing,
            vec![Standing::OnlySomeApps {
                none_playing: false,
                apps: vec![],
            }],
            None,
            Sign::Bars,
            "Playing · only selected apps",
            None,
        ),
        (Doing::Playing, vec![Standing::OnlySomeApps { none_playing: false, apps: vec!["Music".into()] }], None, Sign::Bars, "Playing · Music", None),
        (Doing::Playing, vec![Standing::OnlySomeApps { none_playing: false, apps: vec!["Music".into(), "Radio".into()] }], None, Sign::Bars, "Playing · Music and Radio", None),
        (Doing::Playing, vec![Standing::OnlySomeApps { none_playing: false, apps: vec!["Music".into(), "Radio".into(), "Video".into()] }], None, Sign::Bars, "Playing · only selected apps", None),
        (
            Doing::NothingPlaying,
            vec![Standing::OnlySomeApps { none_playing: true, apps: vec![] }],
            None,
            Sign::Still,
            "Selected apps are quiet",
            Some(("Select apps in Windows…", Open::VolumeMixer)),
        ),
        (
            Doing::Playing,
            vec![
                Standing::PausedAtSpeaker { speaker: k.clone() },
                Standing::CantReadSound { speaker: k.clone() },
            ],
            None,
            Sign::Warn,
            "Can’t get this PC’s sound",
            None,
        ),
        (
            Doing::Playing,
            vec![
                Standing::MusicAssistantNotStarted,
                Standing::PausedAtSpeaker { speaker: k.clone() },
            ],
            Some(Away::NotFound),
            Sign::Still,
            "Paused on the speaker",
            None,
        ),
        (
            Doing::Playing,
            vec![Standing::MusicAssistantNotStarted],
            Some(Away::NotFound),
            Sign::Still,
            "Not playing yet",
            None,
        ),
        (
            Doing::Playing,
            vec![Standing::MusicAssistantNotConnected],
            None,
            Sign::Warn,
            "Not connected",
            None,
        ),
        (
            Doing::NothingPlaying,
            vec![],
            Some(Away::NotResponding),
            Sign::Warn,
            "Not responding",
            None,
        ),
        (
            Doing::NothingPlaying,
            vec![],
            Some(Away::BlockedHere),
            Sign::Warn,
            "Blocked on this PC",
            None,
        ),
        (
            Doing::NothingPlaying,
            vec![],
            Some(Away::NoNetwork),
            Sign::Warn,
            "No network connection",
            None,
        ),
    ] {
        let mut s = scene();
        s.situation.doing = doing;
        s.situation.standing = standing;
        s.situation.away = away;
        let l = view(&s).place.state;
        assert_eq!((l.sign, l.text.as_str()), (sign, text));
        assert_button(
            l.link.as_ref(),
            link.map(|(label, page)| (label, Command::Open(page))),
        );
    }
    for doing in [Doing::Trying, Doing::Connecting] {
        for (cause, text) in [
            (
                Cause::NetworkLost {
                    speaker: k.clone(),
                    kind: ConnKind::WiFi,
                },
                "No network connection. Trying again…",
            ),
            (
                Cause::NotRespondingAtStart {
                    speaker: k.clone(),
                    why: Away::NoNetwork,
                },
                "Waiting for this PC’s network…",
            ),
        ] {
            let mut s = scene();
            s.situation.doing = doing;
            s.situation.note = Some(Note {
                ahead: Some(Ahead::Connecting),
                ..note(cause)
            });
            let l = view(&s).place.state;
            assert_eq!((l.sign, l.text.as_str()), (Sign::SpinnerWarn, text));
            assert_button(l.link.as_ref(), Some(("Cancel", Command::CancelSwitch)));
        }
    }
}

#[test]
fn a_missing_device_without_repair_points_to_an_action_that_can_install_it() {
    let mut s = pc();
    s.situation.standing.push(Standing::OutputMissing);
    s.repair = RepairNow::Unavailable;
    let About::Note(note) = view(&s).about else { panic!("missing repair notice") };
    assert!(!note.sentence.contains("Turn it back on")
        && note.button.as_ref().is_none_or(|a| a.command != Command::Open(Open::SoundSettings)),
        "missing device: {} ({:?})", note.sentence, note.button);
}

#[test]
fn lasting_notes_and_repairs() {
    for (state, mark, title, body, button) in [
        (RepairNow::Unavailable, Mark::Warn, "The Stream To Speaker output device is missing", "Reinstall the app to put it back.", Some(("Open the download page", Command::Open(Open::DownloadPage)))),
        (RepairNow::NotAsked, Mark::Warn, "The Stream To Speaker output device is missing", "The sound stays on this PC. Repair puts it back; it needs administrator approval.", Some(("Repair", Command::RepairOutput))),
        (RepairNow::TurnedOff, Mark::Warn, "The Stream To Speaker output device is turned off in Windows", "Repair turns it back on.", Some(("Repair", Command::TurnOnOutput))),
        (RepairNow::TurnOnFailed, Mark::Warn, "The Stream To Speaker output device is turned off in Windows", "Windows didn’t turn it back on. Turn it on in Windows’ sound settings.", Some(("Open Windows’ sound settings", Command::Open(Open::SoundSettings)))),
        (RepairNow::Running, Mark::Busy, "Repairing the Stream To Speaker output device…", "The sound stays on this PC meanwhile.", None),
        (RepairNow::DidntWork, Mark::Warn, "Repair didn’t work: the Stream To Speaker output device is still missing", "Restarting the PC may help; if not, report the problem.", Some(("Report a problem", Command::Open(Open::ReportProblem)))),
        (RepairNow::FilesChanged, Mark::Warn, "Repair didn’t work: the Stream To Speaker output device is still missing", "Some of the app’s files have changed since Setup installed them. Run Setup again.", Some(("Open the download page", Command::Open(Open::DownloadPage)))),
        (RepairNow::NoRecord, Mark::Warn, "Repair didn’t work: the Stream To Speaker output device is still missing", "This copy was installed without Setup, or by an older one. Run the current Setup.", Some(("Open the download page", Command::Open(Open::DownloadPage)))),
        (RepairNow::NotApproved, Mark::Warn, "Repair needs administrator approval, and it wasn’t given", "The sound stays on this PC.", Some(("Repair", Command::RepairOutput))),
        (RepairNow::Worked, Mark::Info, "The Stream To Speaker output device is back", "You can switch to a speaker again.", None),
    ] {
        let mut s = pc(); s.repair = state;
        if state != RepairNow::Worked { s.situation.standing.push(Standing::OutputMissing); }
        assert_note(view(&s).about, mark, title, body, button, false);
    }
    for (condition, mark, title, body, button) in [
        (Standing::WindowsDidntSwitch { speaker: kitchen() }, Mark::Warn, "Windows didn’t switch its sound output to Kitchen", "Try again, or choose the Stream To Speaker output device in Windows’ sound settings.", ("Open Windows’ sound settings", Command::Open(Open::SoundSettings))),
        (Standing::MusicAssistantNotStarted, Mark::Warn, "Music Assistant hasn’t started playing", "In Music Assistant, play this PC’s line-in, or set Music Assistant to play it automatically.", ("How to start it", Command::Open(Open::MusicAssistantHowTo))),
        (Standing::MusicAssistantNotConnected, Mark::Warn, "Music Assistant isn’t connected", "This PC’s sound isn’t heard until it connects.", ("How to connect it", Command::Open(Open::MusicAssistantSettings))),
        (Standing::PausedAtSpeaker { speaker: kitchen() }, Mark::Warn, "Kitchen is paused", "It was paused with its own buttons or app, so this PC’s sound isn’t heard there.", ("Play on Kitchen", Command::PlayOnSpeaker(kitchen()))),
        (Standing::CantReadSound { speaker: kitchen() }, Mark::Warn, "Stream To Speaker can’t get this PC’s sound", "It keeps trying. Kitchen is silent meanwhile.", ("Switch to this PC", to_pc())),
        (Standing::CallOn { speaker: kitchen() }, Mark::Info, "A microphone is in use", "If this is a call, you will hear the other person late on Kitchen.", ("Switch to this PC", to_pc())),
    ] {
        let mut s = scene(); s.situation.standing.push(condition); assert_note(view(&s).about, mark, title, body, Some(button), false);
    }
    // The app's own trouble is said before what the speaker does.
    let mut s = scene();
    s.situation.standing = vec![Standing::PausedAtSpeaker { speaker: kitchen() }, Standing::CantReadSound { speaker: kitchen() }];
    assert_note(view(&s).about, Mark::Warn, "Stream To Speaker can’t get this PC’s sound", "It keeps trying. Kitchen is silent meanwhile.", Some(("Switch to this PC", to_pc())), false);
}

#[test]
fn part_three_chooses_one_thing_in_order() {
    let mut s = scene();
    s.situation.standing = vec![
        Standing::CallOn { speaker: kitchen() },
        Standing::PausedAtSpeaker { speaker: kitchen() },
        Standing::MusicAssistantNotStarted,
        Standing::WindowsDidntSwitch { speaker: kitchen() },
        Standing::OutputMissing,
    ];
    s.situation.picking = Some(pick(id("other")));
    s.situation.note = Some(note(stopped()));
    s.situation.confirm_in_panel = Some(shown(Confirm::MayBeInUse {
        speaker: kitchen(),
        way: WayChoice::Native,
    }));
    assert!(matches!(view(&s).about, About::Question(_)));
    s.situation.confirm_in_panel = None;
    let title = |s: &Scene| match view(s).about {
        About::Note(v) => v.title,
        v => panic!("{v:?}"),
    };
    assert_eq!(title(&s), "The Stream To Speaker output device is missing");
    s.situation.standing.pop();
    assert_eq!(title(&s), "Kitchen stopped responding");
    s.situation.note = None;
    assert!(matches!(view(&s).about, About::Line { link: Some(_), .. }));
    s.situation.picking = None;
    for expected in [
        "Windows didn’t switch its sound output to Kitchen",
        "Music Assistant hasn’t started playing",
        "Kitchen is paused",
        "A microphone is in use",
    ] {
        assert_eq!(title(&s), expected);
        s.situation.standing.pop();
    }
    assert!(matches!(view(&s).about, About::Delay(_)));
    s.speakers[0].ways.clear();
    assert_eq!(view(&s).about, About::Empty);
    on_pc(&mut s);
    assert!(matches!(view(&s).about, About::Line { link: None, .. }));
    s.situation.speakers[0].state = RowState::NotFound;
    assert_eq!(view(&s).about, About::Empty);
}

fn way_lines(s: &Scene) -> Vec<WayLine> {
    let DelayHead::Ways { label, lines } = delay(view(s).about).head else {
        panic!("expected ways")
    };
    assert_eq!(
        label,
        format!(
            "How this PC sends sound to {}",
            s.speaker_name(s.situation.place_speaker().unwrap())
        )
    );
    lines
}
#[test]
fn video_sync_advice_respects_the_listeners_last_report_of_silence() {
    let d = delay(panel(&named("airplay-silence")).about);
    let DelayHead::Ways { lines, .. } = d.head else { panic!("missing connection choices") };
    let short = lines.iter().find(|l| l.way == WayChoice::AirPlayShort).unwrap();
    assert!(short.history.iter().any(|line| line.contains("Played nothing")));
    if let Some(advice) = d.line {
        let recommends_short = advice.contains(&short.name) && advice.to_lowercase().contains("choose");
        assert!(!recommends_short || advice.contains("played nothing") || advice.contains("silent"),
            "the advice recommends the connection that played nothing: {advice}");
    }
}

#[test]
fn only_a_way_the_listener_has_not_reported_silent_is_suggested() {
    use crate::airplay::record::Heard;
    use WayChoice::{AirPlayShort, AirPlaySteady, Native};
    for answer in [None, Some(Heard::Plays), Some(Heard::Silent)] {
        for native in [false, true] {
            let mut s = named("airplay-silence");
            let row = s.speakers.iter_mut().find(|s| s.id == kitchen()).unwrap();
            row.realtime.heard = answer;
            if native { row.ways.push(way(Native, 150)); }
            let suggested = if answer != Some(Heard::Silent) { Some(AirPlayShort) } else { native.then_some(Native) };
            assert_eq!(row.adjustable_way(), suggested);
            let expected_name = suggested.map(|w| row.way_name(s.lang, w));
            let snap = super::view::view(s.clone(), None, false, 1);
            let cli = super::view::refusal_text(s.lang, &Refusal::FixedOnSteady { speaker: kitchen() }, &snap);
            let text = delay(snap.panel.about.clone()).line.unwrap();
            assert_eq!(super::phone::status(&snap).delay.unwrap().line.as_deref(), Some(text.as_str()));
            if let Some(name) = expected_name {
                assert!(text.contains(&name) && cli.contains(&name));
            } else {
                assert_eq!(text, "Kitchen’s delay can’t be changed on AirPlay · Buffered.");
                assert_eq!(cli, text);
            }
            let row = s.speakers.iter_mut().find(|s| s.id == kitchen()).unwrap();
            row.way = Native;
            row.airplay = Some(AirPlayShort);
            for buffered in [true, false] {
                if !buffered { row.ways.retain(|w| w.way != AirPlaySteady); }
                assert_eq!(row.airplay_way(), if answer == Some(Heard::Silent) { buffered.then_some(AirPlaySteady) } else { Some(AirPlayShort) });
            }
            assert!(row.offers(AirPlayShort));
        }
    }
}

#[test]
fn airplay_controls_say_what_the_listener_can_do() {
    let make = |name| delay(super::panel::panel(&super::samples::named(name)).about);
    let d = make("airplay-recovery");
    let (prefix, action) = d.recovery.unwrap();
    assert_eq!((prefix.as_str(), action.label.as_str()), ("No sound?", "Back to Buffered"));
    assert_eq!(action.spoken.as_deref(), Some("Back to AirPlay · Buffered"));
    let d = make("airplay-offer");
    assert_eq!(d.line.as_deref(), Some("Kitchen’s sound keeps cutting out."));
    assert_eq!(d.offer.unwrap().label, "Switch Kitchen to AirPlay · Buffered");
    let mut connecting = super::samples::named("airplay-offer");
    connecting.situation.doing = Doing::Connecting;
    let panel = super::panel::panel(&connecting);
    assert_eq!((panel.place.state.text.as_str(), panel.place.state.sign), ("Connecting…", Sign::Spinner));
    let controls = delay(panel.about);
    assert!(controls.dimmed && controls.offer.is_none() && controls.line.is_none());
    let d = make("airplay-floor");
    assert_eq!(d.line.as_deref(), Some("Kitchen can’t play with less delay than 0.12 s."));
    assert!(!d.rows[0].enabled && d.rows[1].enabled);
    for (sample, words) in [("airplay-silence", "Played nothing on Kitchen last time"),
        ("airplay-failed", "Didn’t start on Kitchen last time")] {
        let DelayHead::Ways { lines, .. } = make(sample).head else { panic!() };
        assert_eq!(lines[0].history, [words]);
        assert!(lines[0].command.is_some());
    }
}

#[test]
fn every_offered_way_names_its_connection() {
    let real = "AirPlay · Real time";
    let buffered = "AirPlay · Buffered";
    for (kind, native) in [
        (SpeakerKind::Sonos, "Sonos"),
        (SpeakerKind::Other { maker: Some("Denon".into()) }, "Denon"),
        (SpeakerKind::Other { maker: None }, "UPnP"),
        (SpeakerKind::Other { maker: Some("  ".into()) }, "UPnP"),
    ] {
        let mut scene = named("airplay-upnp");
        scene.speakers.iter_mut().find(|s| s.id == kitchen()).unwrap().kind = kind;
        let lines = way_lines(&scene);
        assert_eq!(lines.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), [native, real, buffered]);
        for line in lines { assert!(line.spoken.starts_with(&format!("{} · about ", line.name))); }
    }
    let names = |id| {
        let About::Delay(d) = view(&named(id)).about else { panic!("expected delay") };
        let DelayHead::Ways { lines, .. } = d.head else { panic!("expected choices") };
        lines.into_iter().map(|line| line.name).collect::<Vec<_>>()
    };
    assert_eq!(names("airplay-homepod"), [real, buffered]);
    assert_eq!(names("homepod-steady-only"), [buffered]);
    assert!(matches!(delay(view(&scene()).about).head, DelayHead::One(_)));
}

#[test]
fn figures_ways_and_a_press() {
    use WayChoice::*;
    let mut s = scene();
    for (own_ms, change_ms, measured, expected) in [
        (149, 0, false, "about 149 ms"),
        (1975, 0, false, "about 1.975 s"),
        (2000, 0, false, "about 2 s"),
        (2000, 0, true, "about 2.00 s"),
        (150, 0, true, "about 0.15 s"),
        (1, -25, true, "about 0.00 s"),
    ] {
        s.speakers[0].ways[0].delay = SpeakerDelay {
            own_ms,
            change_ms,
            floor_ms: 0,
            from: if measured { DelayFrom::Measured(own_ms.saturating_add_signed(change_ms)) } else { DelayFrom::Asked },
        };
        let DelayHead::One(f) = delay(view(&s).about).head else {
            panic!()
        };
        assert_eq!(f.figure, expected);
    }
    s.speakers[0].ways = vec![
        way(Native, 150),
        way(AirPlayShort, 500),
        way(AirPlaySteady, 2000),
    ];
    for (from, expected) in [(DelayFrom::Asked, "about 0.135 s"), (DelayFrom::Reported, "about 0.135 s"),
        (DelayFrom::Measured(135), "about 0.135 s")] {
        s.speakers[0].ways[1].delay = SpeakerDelay { own_ms: 135, floor_ms: 0, change_ms: 0, from };
        assert_eq!(way_lines(&s)[1].gives.figure, expected);
    }
    s.speakers[0].ways[1].delay = SpeakerDelay::asked(500);
    let lines = way_lines(&s);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].spoken, "Sonos · about 0.15 s delay");
    assert!(lines[0].chosen && lines[0].command.is_none());
    assert_eq!(
        lines[2].spoken,
        "AirPlay · Buffered · about 2 s delay · cuts out less"
    );
    assert_eq!(
        lines[2].command,
        Some(Command::ChooseWay {
            speaker: kitchen(),
            way: AirPlaySteady
        })
    );
    let d = delay(view(&s).about);
    let Command::ChangeDelay { step, speaker } = d.rows[0].small.command.clone() else {
        panic!()
    };
    assert_eq!(speaker, kitchen());
    assert_eq!(step, DelayStep::Remove(25));
    let current = &mut s.speakers[0].ways[0];
    current.delay.change_ms =
        super::facts::press(current.range, current.delay.change_ms, step).after_ms;
    assert_eq!(way_lines(&s)[0].gives.figure, "about 0.125 s");
    s.speakers[0].airplay = Some(AirPlayShort);
    assert_eq!(way_lines(&s)[1].way, AirPlayShort);
    s.situation.picking = Some(Picking {
        way: AirPlayShort,
        by: SwitchBy::Way,
        ..pick(kitchen())
    });
    let lines = way_lines(&s);
    assert!(lines.iter().all(|l| l.command.is_none()));
    assert_eq!(lines[1].spoken, "AirPlay · Real time · Connecting…");
    assert_button(
        lines[1].connecting.as_ref(),
        Some(("Cancel", Command::CancelSwitch)),
    );
    let d = delay(view(&s).about);
    assert!(d.dimmed && d.rows.iter().all(|r| !r.enabled));
    s.situation.picking = None;
    s.speakers[0].ways.remove(0);
    s.speakers[0].way = AirPlaySteady;
    let lines = way_lines(&s);
    assert_eq!(lines[0].name, "AirPlay · Real time");
    assert_eq!(lines[1].name, "AirPlay · Buffered");
    assert!(lines[1].chosen);
}

#[test]
fn a_delay_button_near_the_sonos_limit_names_the_change_it_makes() {
    use crate::delay::{setting, Kind, Request};
    let mut native = setting(Kind::Upnp, &Default::default(), &Default::default(), &Default::default());
    native.change_ms = -150;
    let mut s = scene();
    let way = &mut s.speakers[0].ways[0];
    way.delay = SpeakerDelay::asked(native.own_ms);
    way.delay.change_ms = native.change_ms;
    let limits = native.limits.unwrap();
    way.range = DelayRange { max_removed_ms: limits.remove_ms, max_added_ms: limits.add_ms };
    let controls = delay(view(&s).about);
    let less = &controls.rows[0];
    if less.enabled {
        let Command::ChangeDelay { step: DelayStep::Remove(ms), .. } = less.large.command else { panic!("expected Less delay") };
        let (after, _) = native.after(Request::Remove(ms)).unwrap();
        let removed = native.change_ms - after;
        let before = native.change_ms;
        native.change_ms = after;
        s.speakers[0].ways[0].delay.change_ms = after;
        let more = &delay(view(&s).about).rows[1];
        if more.enabled && more.large.label == less.large.label {
            let Command::ChangeDelay { step: DelayStep::Add(ms), .. } = more.large.command else { panic!("expected More delay") };
            assert_eq!(native.after(Request::Add(ms)).unwrap().0, before,
                "opposite buttons both labelled {} did not restore the starting delay", less.large.label);
        }
        assert_eq!(less.large.label, format!("{removed} ms"), "the enabled Less delay button overstates the remaining step");
    }
}

/// The rule the delay buttons keep: an enabled button names the amount it
/// applies, in the panel and on the phone page, so that the same amount in
/// the other row takes it back. Checked at every setting a speaker can have.
/// And a row never offers one thing twice: where no more than the small
/// step is left before the limit, the small button applies all of it and
/// the large one stays in its place, greyed, under its usual amount.
#[test]
fn every_enabled_delay_button_applies_the_amount_it_names() {
    use crate::delay::{setting, Kind, Request};
    let at = |change: i32| {
        let mut native = setting(Kind::Upnp, &Default::default(), &Default::default(), &Default::default());
        native.change_ms = change;
        native
    };
    let limits = at(0).limits.unwrap();
    let mut s = scene();
    s.speakers[0].ways[0].delay = SpeakerDelay::asked(at(0).own_ms);
    s.speakers[0].ways[0].range = DelayRange { max_removed_ms: limits.remove_ms, max_added_ms: limits.add_ms };
    let (mut checked, mut cut, mut greyed) = (0, 0, 0);
    let mut change = -(limits.remove_ms as i32);
    while change <= limits.add_ms as i32 {
        s.speakers[0].ways[0].delay.change_ms = change;
        let controls = delay(view(&s).about);
        let phone = crate::model::phone::status(&crate::model::view::view(s.clone(), None, false, 1)).delay.expect("the phone page's delay");
        assert_eq!(controls.rows.len(), phone.columns.len());
        for (row, column) in controls.rows.iter().zip(&phone.columns) {
            assert_eq!(row.enabled, column.enabled, "at {change} ms");
            assert!(row.enabled || !row.large_enabled, "at {change} ms a disabled row offers its large step");
            assert_eq!((column.buttons[0].enabled, column.buttons[1].enabled), (row.large_enabled, row.enabled), "at {change} ms the phone page and the panel offer different buttons");
            if !row.enabled { continue; }
            let mut applied = Vec::new();
            for (act, step, nominal, offered) in [(&row.large, &column.buttons[0], s.steps.large_ms, row.large_enabled), (&row.small, &column.buttons[1], s.steps.small_ms, true)] {
                let Command::ChangeDelay { step: asked, .. } = &act.command else { panic!("a delay button changes the delay") };
                if !offered {
                    // Greyed in its place, under its usual amount.
                    assert_eq!(act.label, format!("{nominal} ms"), "at {change} ms");
                    assert_eq!(step.ms, nominal, "at {change} ms");
                    greyed += 1;
                    continue;
                }
                let (request, back) = match asked {
                    DelayStep::Remove(ms) => (Request::Remove(*ms), Request::Add(*ms)),
                    DelayStep::Add(ms) => (Request::Add(*ms), Request::Remove(*ms)),
                    other => panic!("a delay button asked for {other:?}"),
                };
                let (after, _) = at(change).after(request).expect("an enabled button changes the delay");
                let moved = (after - change).unsigned_abs();
                assert!(moved > 0, "at {change} ms an enabled button changes nothing");
                assert_eq!(act.label, format!("{moved} ms"), "at {change} ms the panel's button names another amount than it applies");
                assert_eq!(step.ms, moved, "at {change} ms the phone page asks for another amount than it applies");
                assert!(step.label.starts_with(&format!("{moved} ms ")), "at {change} ms the phone page says {:?} and applies {moved} ms", step.label);
                assert_eq!(at(after).after(back).map(|(to, _)| to), Some(change), "at {change} ms the same amount in the other row doesn't take {} back", act.label);
                checked += 1;
                if moved < nominal { cut += 1; } else { assert_eq!(moved, nominal, "at {change} ms"); }
                applied.push((moved, act.label.clone(), act.spoken.clone(), step.label.clone()));
            }
            // The buttons a row offers differ in what they do and say. The
            // large one is missing only where the small one already goes
            // all the way to the limit.
            match applied.as_slice() {
                [large, small] => {
                    assert!(large.0 > small.0, "at {change} ms the row offers {} ms twice", small.0);
                    assert!(large.1 != small.1 && large.2 != small.2 && large.3 != small.3, "at {change} ms two buttons of a row read the same: {large:?}");
                }
                [(moved, ..)] => {
                    let limit = if matches!(row.small.command, Command::ChangeDelay { step: DelayStep::Remove(_), .. }) { -(limits.remove_ms as i32) } else { limits.add_ms as i32 };
                    assert_eq!(change.abs_diff(limit), *moved, "at {change} ms the large step is greyed though the small one stops short of the limit");
                    assert!(*moved <= s.steps.small_ms, "at {change} ms");
                }
                other => panic!("at {change} ms an enabled row offers {other:?}"),
            }
        }
        change += 5;
    }
    assert!(checked > 0 && cut > 0 && greyed > 0, "{checked} buttons checked, {cut} of them near a limit, {greyed} greyed in their place");
}

#[test]
fn delay_limits_fixed_progress_and_dimmed_states() {
    let mut s = scene();
    for (change, remove, add, line) in [
        (
            -100,
            false,
            true,
            "Kitchen can’t play with less delay than 50 ms.",
        ),
        (
            200,
            true,
            false,
            "Kitchen can’t play with more delay than this.",
        ),
    ] {
        s.speakers[0].ways[0].delay.change_ms = change;
        let d = delay(view(&s).about);
        assert_eq!(
            (d.rows[0].enabled, d.rows[1].enabled, d.line.as_deref()),
            (remove, add, Some(line))
        );
    }
    s.speakers[0].ways[0].applies = Applies::Reconnect;
    s.speakers[0].ways[0].delay.change_ms = 0;
    assert_eq!(
        delay(view(&s).about).line.as_deref(),
        Some("Changing the delay stops Kitchen’s sound for a few seconds.")
    );
    s.speakers[0].name = "Den TV".into();
    s.speakers[0].ways.push(way(WayChoice::AirPlaySteady, 2000));
    s.speakers[0].way = WayChoice::AirPlaySteady;
    s.speakers[0].ways[1].applies = Applies::Fixed;
    let d = delay(view(&s).about);
    assert!(d.rows.iter().all(|r| !r.enabled));
    assert_eq!(
        d.line.as_deref(),
        Some("To change the delay, choose Sonos above.")
    );
    let refusal = |s: &Scene, id: &SpeakerId| {
        let snap = super::view::view(s.clone(), None, false, 1);
        super::view::refusal_text(s.lang, &Refusal::FixedOnSteady { speaker: id.clone() }, &snap)
    };
    assert!(refusal(&s, &kitchen()).contains("Choose “Sonos”"));
    let homepod = super::samples::named("homepod-steady-only");
    let fixed = delay(view(&homepod).about);
    assert!(fixed.rows.iter().all(|r| !r.enabled));
    assert_eq!(fixed.line.as_deref(), Some("HomePod’s delay can’t be changed. For videos, choose a speaker with less delay."));
    // Both Short and Sonos can change the delay. Only the first should be suggested.
    let mut three = s.clone();
    three.speakers[0].ways.insert(0, way(WayChoice::AirPlayShort, 125));
    assert!(refusal(&three, &kitchen()).contains("Choose “AirPlay · Real time”"));
    let d = delay(view(&three).about);
    assert_eq!(d.line.as_deref(), Some("To change the delay, choose AirPlay · Real time above."));
    assert!(way_lines(&three).iter().any(|l| l.name == "AirPlay · Real time" && l.command == Some(Command::ChooseWay {
        speaker: kitchen(), way: WayChoice::AirPlayShort,
    })));
    for (progress, expected) in [
        (Progress::Live { to_go_ms: -75 }, "Removing… 75 ms to go"),
        (Progress::Live { to_go_ms: 75 }, "Adding… 75 ms to go"),
        (Progress::ReconnectPending, "Applying the new delay…"),
        (Progress::Reconnecting, "Applying the new delay…"),
    ] {
        s.progress = progress;
        assert_eq!(delay(view(&s).about).line.as_deref(), Some(expected));
    }
    for (doing, away) in [
        (Doing::Connecting, None),
        (Doing::Trying, None),
        (Doing::NothingPlaying, Some(Away::NotFound)),
    ] {
        s.situation.doing = doing;
        s.situation.away = away;
        let d = delay(view(&s).about);
        assert!(d.dimmed && d.rows.iter().all(|r| !r.enabled));
        assert!(way_lines(&s).iter().all(|l| l.command.is_none()));
    }
}

#[test]
fn a_paused_speaker_and_a_paused_player_are_each_said_as_what_they_are() {
    let kitchen = crate::model::samples::kitchen();
    let mut s = named("kitchen-playing");
    s.situation.standing.push(Standing::PausedAtSpeaker { speaker: kitchen.clone() });
    s.situation.standing.push(Standing::PausedPlayer { speaker: kitchen.clone(), app: "Spotify".into() });
    assert_eq!(view(&s).place.state.text, "Paused on the speaker");
    // The speaker plays again; the player its pause stopped doesn't yet.
    s.situation.standing.retain(|v| !matches!(v, Standing::PausedAtSpeaker { .. }));
    assert_eq!(view(&s).place.state.text, "Spotify is paused on this PC");
}

#[test]
fn music_assistant_that_is_not_connected_says_so_and_opens_its_own_page() {
    let p = view(&named("pc-music-assistant-not-connected"));
    let r = p.list.rows.iter().find(|r| r.place == Place::MusicAssistant).unwrap();
    assert_eq!(
        (r.text.as_deref(), r.spoken.as_str(), r.grey, &r.command),
        (Some("Not connected"), "Music Assistant, not connected", true, &None)
    );
    assert_button(r.link.as_ref(), Some(("Why?", Command::Open(Open::MusicAssistantSettings))));
    assert_eq!(r.link.as_ref().unwrap().spoken.as_deref(), Some("Why? Opens Music Assistant’s settings"));
    assert_button(Some(&r.gear), Some(("Music Assistant’s settings", Command::Open(Open::MusicAssistantSettings))));
    // While it is the place and can't play, the line under its name says
    // the same.
    let mut s = named("music-assistant-playing");
    s.situation.doing = Doing::NothingPlaying;
    s.situation.away = Some(Away::NotFound);
    assert_eq!(view(&s).place.state.text, "Not connected");
    // A speaker keeps its own words.
    let mut s = named("kitchen-nothing-playing");
    s.situation.away = Some(Away::NotFound);
    assert_eq!(view(&s).place.state.text, "Not found");
    // Chosen with no server connected, the app is sending all the same:
    // the line, the row and the note say why nothing is heard.
    let p = view(&named("music-assistant-not-connected"));
    assert_eq!((p.place.state.sign, p.place.state.text.as_str()), (Sign::Warn, "Not connected"));
    let r = p.list.rows.iter().find(|r| r.place == Place::MusicAssistant).unwrap();
    assert_eq!(r.text.as_deref(), Some("Not connected"));
    assert_button(r.link.as_ref(), Some(("Why?", Command::Open(Open::MusicAssistantSettings))));
    match p.about {
        About::Note(n) => assert_eq!((n.title.as_str(), n.sentence.as_str()), ("Music Assistant isn’t connected", "This PC’s sound isn’t heard until it connects.")),
        v => panic!("{v:?}"),
    }
}

#[test]
fn music_assistant_whose_server_left_says_where_the_sound_is_and_how_to_connect_it() {
    let ma = SpeakerId::music_assistant();
    let note_of = |s: &Scene| match view(s).about {
        About::Note(n) => n,
        v => panic!("{v:?}"),
    };
    // Its server left while it played.
    let mut s = named("pc-music-assistant-moved");
    let n = note_of(&s);
    assert_eq!((n.title.as_str(), n.sentence.as_str()), ("Music Assistant isn’t connected", "The app moved the sound to this PC at 21:14."));
    assert_button(n.button.as_ref(), Some(("How to connect it", Command::Open(Open::MusicAssistantSettings))));
    assert_eq!(by_clock::tray(&s).tooltip, "Stream To Speaker – This PC · Playing · Music Assistant isn’t connected");
    // Sound started while it wasn't connected, and a switch to it then.
    for cause in [
        Cause::NotRespondingAtStart { speaker: ma.clone(), why: Away::NotFound },
        Cause::DidntGetReady { speaker: ma.clone(), why: PickWhy::NotFound },
    ] {
        s.situation.note = Some(note(cause));
        let n = note_of(&s);
        assert_eq!(n.title, "Music Assistant isn’t connected");
        assert_button(n.button.as_ref(), Some(("How to connect it", Command::Open(Open::MusicAssistantSettings))));
    }
    // Before sound starts.
    s.situation.note = Some(Note { ahead: Some(Ahead::WhenSoundStarts), ..note(Cause::NotRespondingAtStart { speaker: ma.clone(), why: Away::NotFound }) });
    assert_eq!(note_of(&s).title, "Music Assistant isn’t connected");
    // This PC without a network is the reason then, whatever the speaker.
    s.situation.note = Some(note(Cause::NotRespondingAtStart { speaker: ma.clone(), why: Away::NoNetwork }));
    assert_eq!(note_of(&s).title, "This PC isn’t connected to a network");
    // Its server is back: the switch is offered, as for a speaker.
    s.situation.speakers.iter_mut().find(|n| n.id == ma).unwrap().state = RowState::Plain;
    s.situation.note = Some(Note { available_again: true, ..note(Cause::StoppedResponding { speaker: ma.clone(), vpn: None }) });
    let n = note_of(&s);
    assert_eq!(n.title, "Music Assistant is available again");
    assert_button(n.button.as_ref(), Some(("Switch to Music Assistant", Command::Switch { place: Place::MusicAssistant, way: None })));
    // A switch that failed for another reason while its server is there can
    // be tried again.
    s.situation.note = Some(note(Cause::DidntGetReady { speaker: ma.clone(), why: PickWhy::CouldntStart }));
    assert_button(note_of(&s).button.as_ref(), Some(("Try Music Assistant again", Command::TryAgain(ma))));
}

#[test]
fn rows_show_the_state_and_its_actions() {
    let mut s = pc();
    for (state, word, spoken, mark, why, grey) in [
        (RowState::Plain, None, "Kitchen", None, false, false),
        (
            RowState::Connecting,
            Some("Connecting…"),
            "Kitchen, connecting…",
            Some(Mark::Busy),
            false,
            false,
        ),
        (
            RowState::NotResponding,
            Some("Not responding"),
            "Kitchen, not responding",
            Some(Mark::Warn),
            true,
            false,
        ),
        (
            RowState::NotFound,
            Some("Not found"),
            "Kitchen, not found",
            None,
            true,
            true,
        ),
        (RowState::CantPlay, Some("Can’t play"), "This PC found Kitchen but can’t play to it.", None, true, true),
        (
            RowState::PlayingElse,
            Some("Playing something else"),
            "Kitchen, playing something else",
            None,
            false,
            false,
        ),
        (
            RowState::MayBeInUse,
            Some("May be in use"),
            "Kitchen, may be in use",
            None,
            false,
            false,
        ),
        (
            RowState::RepairFirst,
            Some("App needs repair"),
            "Kitchen, can’t play, app needs repair",
            None,
            false,
            true,
        ),
    ] {
        s.situation.speakers[0].state = state;
        let r = &view(&s).list.rows[0];
        assert_eq!(
            (r.text.as_deref(), r.spoken.as_str(), r.mark, r.grey),
            (word, spoken, mark, grey)
        );
        assert_eq!(r.command, (!grey).then(|| switch_to(kitchen())));
        assert_eq!(r.tooltip.as_deref(), Some(match state {
            RowState::RepairFirst => "Kitchen can be picked once the Stream To Speaker output device is repaired.",
            RowState::CantPlay => "This PC found Kitchen but can’t play to it.",
            RowState::NotFound => "Kitchen hasn’t been found on this network. It can be picked when it’s found again.",
            _ => "Switch to Kitchen",
        }));
        assert_button(
            r.link.as_ref(),
            why.then_some(("Why?", Command::Open(if state == RowState::NotResponding { Open::CantHear(Some(kitchen())) } else { Open::SpeakerMissing(Some(kitchen())) }))),
        );
        if why {
            assert_eq!(
                r.link.as_ref().unwrap().spoken.as_deref(),
                Some(if state == RowState::NotResponding { "Why? Opens “Can’t hear it?” for Kitchen" } else { "Why? Opens “Speaker missing?” for Kitchen" })
            );
        }
        assert_button(
            Some(&r.gear),
            Some((
                "Kitchen’s settings: tone, delay, name",
                Command::Open(Open::SpeakerSettings(kitchen())),
            )),
        );
    }
    s.situation.speakers[0].state = RowState::Plain;
    s.speakers[0].ways.push(way(WayChoice::AirPlaySteady, 2000));
    assert_eq!(
        view(&s).list.rows[0].tooltip.as_deref(),
        Some("Switch to Kitchen by Sonos")
    );
    s.speakers[0].way = WayChoice::AirPlaySteady;
    assert_eq!(
        view(&s).list.rows[0].tooltip.as_deref(),
        Some("Play on Kitchen with AirPlay · Buffered")
    );
    s.situation.spot = Spot::Speaker(kitchen());
    assert!(view(&s).list.rows[0].command.is_none());
    s.situation.picking = Some(pick(id("other")));
    let r = &view(&s).list.rows[0];
    assert!(r.marked && r.tooltip.is_none());
    assert_eq!(r.command, Some(Command::CancelSwitch));
    s.situation.picking.as_mut().unwrap().can_cancel = false;
    assert!(view(&s).list.rows[0].command.is_none());
}

#[test]
fn every_speaker_has_its_row_in_one_order_and_search() {
    let mut s = pc();
    let mut twin = seen(id("twin"), "Kitchen");
    twin.address = Some("192.168.1.8".into());
    s.speakers[0].address = Some("192.168.1.7".into());
    s.speakers.push(twin);
    let rows = view(&s).list.rows;
    assert_eq!(rows[0].name, "Kitchen (192.168.1.7)");
    assert_eq!(rows[1].name, "Kitchen (192.168.1.8)");
    assert_eq!(s.speaker_name(&kitchen()), rows[0].name);
    let menu = by_clock::tray(&s).menu;
    let at = menu.iter().position(|e| e.label == rows[0].name).unwrap();
    assert_eq!(menu[at + 1].label, rows[1].name);
    s.speakers.pop();
    assert_eq!(view(&s).list.rows[0].name, "Kitchen");
    // Fourteen speakers, half of them never used from this PC: every one
    // has its row, in the app's order, behind no click.
    for i in 1..14 {
        let name = format!("Room {i}");
        let mut sp = seen(id(&name), &name);
        sp.used_here = i % 2 == 0;
        s.speakers.push(sp);
    }
    let names = |s: &Scene| view(s).list.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
    let all: Vec<String> = s.speakers.iter().map(|sp| sp.name.clone()).collect();
    s.speakers.reverse();
    assert_eq!(names(&s), all);
    // A speaker used for the first time keeps its row where it was.
    s.speakers[5].used_here = true;
    assert_eq!(names(&s), all);
    // None used yet (an office, a friend's home): still every row, with
    // no caption over them.
    for sp in &mut s.speakers {
        sp.used_here = false;
    }
    assert_eq!(names(&s), all);
    // While one connects, it stays where it is too.
    s.situation.spot = Spot::Speaker(kitchen());
    s.situation.picking = Some(pick(s.speakers[3].id.clone()));
    assert_eq!(names(&s), all);
    s.speakers.clear();
    s.situation.picking = None;
    on_pc(&mut s);
    s.search.phase = SearchPhase::Looking;
    assert!(view(&s).list.search.is_none());
    let About::Search(search) = view(&s).about else { panic!("missing search status") };
    assert!(search.spinner && search.link.is_none());
    assert_eq!(search.text, "Searching for speakers…");
    s.search.phase = SearchPhase::NoneFound;
    assert!(view(&s).list.search.is_none());
    let About::Note(note) = view(&s).about else { panic!("missing search result"); };
    assert_eq!(note.title, "No network speakers in the list yet.");
    assert_button(note.button.as_ref(), Some(("Search again", Command::SearchAgain)));
    s.speakers.push(seen(kitchen(), "Kitchen"));
    assert!(view(&s).list.search.is_none());
}

#[test]
fn the_notice_line_says_one_thing_in_order() {
    let mut s = scene();
    assert_eq!(view(&s).notice, None);
    s.notices = NoticeFacts {
        listening: None,
        adapter_off: Some("Wi-Fi".into()),
        update: Some(offer(false)),
        updated_to: Some("0.2.0".into()),
        donation_due: true,
        ..NoticeFacts::default()
    };
    use super::command::NoticeKind as K;
    for (kind, text, link, close) in [
        (K::AdapterOff, "You chose to search only on Wi-Fi. It isn’t connected.", ("Search all networks", Command::SearchAllNetworks), None),
        (K::UpdateReady, "Version 0.2.1 is available.", ("Open the download page", Command::Open(Open::DownloadPage)), None),
        (K::Updated, "Updated to 0.2.0.", ("What’s new", Command::Open(Open::WhatsNew)), Some("Close")),
        (K::Donation, "Stream To Speaker is free. Donations pay for signing its sound driver.", ("Donate", Command::Open(Open::Donate)), Some("Don’t ask me to donate again")),
    ] {
        // One line at a time: the first that applies.
        let n = view(&s).notice.unwrap();
        assert_eq!((n.kind, n.text.as_str()), (kind, text));
        assert_button(n.link.as_ref(), Some(link));
        assert_button(n.close.as_ref(), close.map(|label| (label, Command::DismissNotice(kind))));
        if kind == K::UpdateReady {
            assert_button(n.other_links.first(), Some(("Remind me next week", Command::HideUpdate("0.2.1".into()))));
        }
        match kind {
            K::AdapterOff => { assert_eq!(n.other_links[0].command, Command::Open(Open::SearchNetworks)); s.notices.adapter_off = None; }
            K::UpdateReady => s.notices.update = None,
            K::Updated => s.notices.updated_to = None,
            _ => s.notices.donation_due = false,
        }
    }
    assert_eq!(view(&s).notice, None);
    for (sample, action, close) in [
        ("notice-settings-kept-file", Some(("Show the file", Command::Open(Open::ShowSettingsCopy))), false),
        ("notice-settings-load", None, true),
        ("notice-settings-refused", Some(("Open the settings folder", Command::Open(Open::SettingsFolder))), false),
        ("notice-settings-disk-full", None, false),
    ] {
        let n = view(&named(sample)).notice.unwrap();
        assert_button(n.link.as_ref(), action);
        assert_eq!(n.close.is_some(), close);
    }
    // The panel starts the offered update and names the sound it will interrupt.
    s.notices.update = Some(offer(true));
    let notice = view(&s).notice.unwrap();
    assert_button(notice.link.as_ref(), Some(("Update now", Command::Open(Open::Update("0.2.1".into())))));
    assert_eq!(notice.text, "Version 0.2.1 is available. Kitchen plays nothing from this PC while Setup installs the update.");
    assert_button(notice.other_links.first(), Some(("Remind me next week", Command::HideUpdate("0.2.1".into()))));
    on_pc(&mut s);
    s.notices.update.as_mut().unwrap().progress = crate::update_install::Progress::Ready { version: "0.2.1".into() };
    let notice = view(&s).notice.unwrap();
    assert_button(notice.link.as_ref(), Some(("Install", Command::Open(Open::InstallUpdate))));
    assert_eq!(notice.text, "Version 0.2.1 is ready to install. Sound on this PC may stop briefly while Setup installs the update.");
    s.notices.update.as_mut().unwrap().stopped = Some(crate::update_install::Stop::SetupCancelled);
    let notice = view(&s).notice.unwrap();
    assert_eq!(notice.text, "Version 0.2.1 is ready to install. Sound on this PC may stop briefly while Setup installs the update. Setup was cancelled, so nothing was installed.");
    s.notices.update.as_mut().unwrap().stopped = None;
    s.notices.update.as_mut().unwrap().progress = crate::update_install::Progress::Starting { version: "0.2.1".into() };
    let notice = view(&s).notice.unwrap();
    assert_eq!(notice.text, "Starting Setup for version 0.2.1…");
    assert_button(notice.link.as_ref(), Some(("Cancel", Command::Open(Open::CancelUpdate))));
    s.notices.update.as_mut().unwrap().progress = crate::update_install::Progress::SetupOpen { version: "0.2.1".into() };
    let notice = view(&s).notice.unwrap();
    assert_eq!(notice.text, "Setup for version 0.2.1 is running. Sound on this PC may stop briefly while Setup installs the update.");
    assert!(notice.link.is_none() && notice.close.is_none());

}

#[test]
fn the_donation_line_waits_while_a_problem_shows_and_during_first_run() {
    use super::command::NoticeKind as K;
    for sample in [
        "pc-kitchen-stopped-responding",
        "kitchen-not-responding-trying",
        "kitchen-away",
        "pc-kitchen-didnt-respond",
        "repair-needed",
        "repair-running",
        "none-found",
    ] {
        let mut s = named(sample);
        s.notices.donation_due = true;
        assert_eq!(view(&s).notice, None, "{sample}");
        // The other lines don't wait.
        s.notices.updated_to = Some("0.2.1".into());
        assert_eq!(view(&s).notice.map(|n| n.kind), Some(K::Updated), "{sample}");
    }
    let mut s = named("kitchen-nothing-playing");
    s.notices.donation_due = true;
    assert_eq!(view(&s).notice, None, "Garage is missing");
    s.situation.speakers.iter_mut().find(|r| r.id == id("garage")).unwrap().state = RowState::Plain;
    assert_eq!(view(&s).notice.map(|n| n.kind), Some(K::Donation));
    s.situation.confirm_in_panel = Some(shown(Confirm::ChimeBusy { speaker: kitchen(), who: None }));
    assert_eq!(view(&s).notice, None);
    s.situation.confirm_in_panel = None;
    s.situation.first_run = Some(FirstRunStep::One);
    assert_eq!(view(&s).notice, None);
}

#[test]
fn while_the_app_isnt_looking_the_list_claims_no_search_and_it_is_said_once() {
    use super::command::NoticeKind as K;
    let mut s = named("none-found");
    assert!(matches!(view(&s).about, About::Note(_)));
    s.notices.adapter_off = Some("Wi-Fi".into());
    s.notices.donation_due = true;
    // Nothing listed: the line under the list says why, and the notice
    // line doesn't say it again (nor ask for donations meanwhile).
    let p = view(&s);
    assert_eq!(p.list.search, None);
    let About::Line { text, link } = &p.about else { panic!("{:?}", p.about) };
    assert_eq!(text, "You chose to search only on Wi-Fi. It isn’t connected.");
    assert_button(link.as_ref(), Some(("Search all networks", Command::SearchAllNetworks)));
    assert_eq!(p.notice, None);
    // With speakers listed (added by address, say), the notice line says it.
    let mut s = named("pc-plain");
    s.notices.adapter_off = Some("Wi-Fi".into());
    let p = view(&s);
    assert_eq!(p.about, About::Line { text: "Click a speaker to play this PC’s sound on it.".into(), link: None });
    assert_eq!(p.notice.map(|n| n.kind), Some(K::AdapterOff));
}

#[test]
fn an_output_goes_by_its_own_name_until_another_output_shares_it() {
    let mut s = scene();
    s.outputs.push(output("Headphones", OutputKind::Headphones));
    on_pc(&mut s);
    let names = |s: &Scene| view(s).list.this_pc.outputs.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&s), ["Speakers", "Headphones"]);
    assert_eq!(view(&s).place.output.as_deref(), Some("Speakers"));
    assert_eq!(view(&s).list.this_pc.output, "Speakers");
    // A second "Speakers": Windows' full names tell the two apart, and
    // the other output keeps its own.
    let mut usb = output("USB", OutputKind::Speakers);
    usb.name = "Speakers".into();
    usb.friendly = "Speakers (USB Audio)".into();
    s.outputs.push(usb);
    assert_eq!(names(&s), ["Speakers (Realtek Audio)", "Headphones", "Speakers (USB Audio)"]);
    assert_eq!(view(&s).place.output.as_deref(), Some("Speakers (Realtek Audio)"));
    assert_eq!(view(&s).list.this_pc.output, "Speakers (Realtek Audio)");
    assert_eq!(view(&s).list.this_pc.outputs[1].tooltip, "Play on this PC using Headphones (Realtek Audio)");
    // An output Windows gives no name of its own goes by the full one.
    s.outputs[1].name.clear();
    assert_eq!(names(&s)[1], "Headphones (Realtek Audio)");
}

#[test]
fn outputs_and_volume_belong_to_the_place() {
    let mut s = scene();
    let p = view(&s);
    assert_eq!(
        (
            p.list.this_pc.output.as_str(),
            p.list.this_pc.outputs.len(),
            p.list.this_pc.marked
        ),
        ("Speakers", 0, false)
    );
    assert_eq!(p.list.this_pc.spoken, "This PC, Speakers");
    assert_eq!(p.list.this_pc.command, Some(to_pc()));
    assert_eq!(p.list.this_pc.tooltip.as_deref(), Some("Switch to this PC"));
    let v = p.place.volume.unwrap();
    assert_eq!(v.owner, Some(VolumeOwner::Speaker(kitchen())));
    assert_eq!(v.spoken, "Kitchen volume");
    assert_eq!(v.mute_spoken, "Mute Kitchen");
    assert_eq!(v.number, "35");
    s.outputs.push(output("Headphones", OutputKind::Headphones));
    let outputs = view(&s).list.this_pc.outputs;
    assert!(outputs.iter().all(|row| !row.marked));
    assert_eq!(outputs[0].spoken, "This PC: Speakers");
    assert_eq!(outputs[0].tooltip, "Play on this PC using Speakers (Realtek Audio)");
    on_pc(&mut s);
    assert_eq!(view(&s).list.this_pc.outputs.len(), 2);
    s.volume.pc = Some(Level {
        value: 42,
        muted: true,
        limit: Some(80),
    });
    let p = view(&s);
    let row = p.list.this_pc;
    assert!(row.marked && row.command.is_none());
    assert_eq!(row.outputs.len(), 2);
    assert!(row.outputs[0].marked && !row.outputs[1].marked);
    for (row, output) in row.outputs.iter().zip(&s.outputs) {
        assert_eq!(row.name, output.name);
        assert_eq!(row.tooltip, if row.marked { output.friendly.clone() } else { format!("Play on this PC using {}", output.friendly) });
        assert_eq!(row.spoken, format!("This PC: {}", output.name));
        assert_eq!(row.command, Command::SwitchOutput(output.id.clone()));
    }
    let v = p.place.volume.unwrap();
    assert_eq!(
        v.owner,
        Some(VolumeOwner::PcOutput(s.outputs[0].id.clone()))
    );
    // Muted: the level stays the slider's, the word takes the number's place.
    assert_eq!(
        (v.level, v.muted, v.limit, v.number.as_str()),
        (42, true, Some(80), "Muted")
    );
    assert_eq!(v.mute_spoken, "Unmute This PC");
    let ma = SpeakerId::music_assistant();
    s.speakers.push(seen(ma.clone(), "ignored"));
    s.situation.spot = Spot::Speaker(ma.clone());
    let p = view(&s);
    assert_eq!(p.place.name, "Music Assistant");
    assert_eq!(p.place.volume.as_ref().unwrap().spoken, "Level this PC sends to Music Assistant");
    assert_eq!(
        p.place.volume.unwrap().owner,
        Some(VolumeOwner::MusicAssistant)
    );
    assert_eq!(
        p.list.rows[1].gear.command,
        Command::Open(Open::MusicAssistantSettings)
    );
    on_pc(&mut s);
    assert_eq!(
        view(&s).list.rows[1].command,
        Some(Command::Switch {
            place: Place::MusicAssistant,
            way: None
        })
    );
    s.situation.pc_output = None;
    on_pc(&mut s);
    s.outputs.clear();
    s.volume.pc = None;
    let p = view(&s);
    assert!(p.place.volume.is_none() && p.list.this_pc.outputs.is_empty());
    assert_eq!(p.list.this_pc.output, "No output connected");
    assert_eq!(
        p.links.map(|a| (a.label, a.command)),
        [
            ("Can’t hear it?".into(), Command::Open(Open::CantHear(None))),
            (
                "Speaker missing?".into(),
                Command::Open(Open::SpeakerMissing(None))
            ),
            ("Settings".into(), Command::Open(Open::Settings))
        ]
    );
}

#[test]
fn no_speaker_chosen_names_the_list_in_the_panel_and_the_icon_in_the_popup() {
    let mut scene = named("pc-plain");
    scene.situation.popups.popup = Some(shown(Popup::NoSpeakerChosen));
    let popup = by_clock::popup(&scene).unwrap().what;
    scene.situation.standing.push(Standing::NoSpeakerChosen);
    let About::Note(note) = view(&scene).about else { panic!("expected the panel note") };
    assert_eq!(note.title, popup.title);
    assert_eq!(note.sentence, "The sound is still on this PC. Choose a speaker in the list.");
    assert_eq!(popup.sentence.as_deref(), Some("The sound is still on this PC. Click the app’s icon in the system tray to choose a speaker."));
    assert_eq!(note.close.unwrap().command, Command::CloseNote);
}

#[test]
fn popup_words_and_actions() {
    let mut s = scene();
    assert!(by_clock::popup(&s).is_none());
    s.speakers[0].ways.push(way(WayChoice::AirPlaySteady, 2000));
    for (popup, title, sentence, button) in [
        (Popup::PlayingOn { speaker: kitchen() }, "Playing on Kitchen", None, Some(("Switch to this PC", to_pc()))),
        (Popup::OtherDevicePlaying { reading: true, speaker: kitchen(), name: Some("Office".into()), address: "192.0.2.7".parse().unwrap() }, "Office is playing the stream too", Some("You picked Kitchen. Open Stream To Speaker to stop it or allow it."), None),
        (Popup::AlsoPlayingIn { room: "Bedroom".into() }, "Now also playing in Bedroom", Some("Bedroom was grouped with Kitchen in the Sonos app."), None),
        (Popup::DidntGetReady { speaker: kitchen(), why: PickWhy::Refused }, "Kitchen refused the connection", Some("The sound is still on Kitchen."), None),
        (Popup::DidntGetReady { speaker: kitchen(), why: PickWhy::RealtimeFailed }, "AirPlay · Real time couldn’t start on Kitchen",
            Some("The sound is still on Kitchen."), Some(("Play on Kitchen with AirPlay · Buffered",
            Command::Switch { place: Place::of_speaker(&kitchen()), way: Some(WayChoice::AirPlaySteady) }))),
        (Popup::NoSpeakerChosen, "No speaker chosen", Some("The sound is still on Kitchen. Click the app’s icon in the system tray to choose a speaker."), None),
        (Popup::CallOn { speaker: kitchen() }, "A microphone is in use", Some("If this is a call, you will hear the other person late on Kitchen."), Some(("Switch to this PC", to_pc()))),
    ] {
        s.situation.popups.popup = Some(shown(popup)); view(&s);
        let p = by_clock::popup(&s).unwrap(); assert_eq!((p.seq,p.since_ms), (7,2000));
        assert_eq!((p.what.title.as_str(), p.what.sentence.as_deref()), (title, sentence)); assert_button(p.what.button.as_ref(), button); assert_eq!(p.what.close.command, Command::ClosePopup);
    }
}
#[test]
fn confirmations_share_words_and_answers() {
    let mut s = pc();
    let k = kitchen();
    let way = WayChoice::Native;
    assert!(by_clock::confirmation(&s).is_none());
    for (confirm, title, body, yes) in [
        (Confirm::ChimeBusy { speaker: k.clone(), who: None }, "Kitchen is playing something else", "A test chime stops it, and it may not start again by itself.", "Play a test chime"),
        (Confirm::ChimeBusy { speaker: k.clone(), who: Some("LAPTOP-7Q2K".into()) }, "Kitchen is playing LAPTOP-7Q2K’s sound", "A test chime stops it, and it may not start again by itself.", "Play a test chime"),
        (Confirm::Busy { speaker: k.clone(), way, who: None }, "Kitchen is playing something else", "Switching to Kitchen stops what it is playing.", "Switch to Kitchen"),
        (Confirm::Busy { speaker: k.clone(), way, who: Some("LAPTOP-7Q2K".into()) }, "Kitchen is playing LAPTOP-7Q2K’s sound", "Switching to Kitchen stops what it is playing.", "Switch to Kitchen"),
        (Confirm::MayBeInUse { speaker: k.clone(), way }, "Kitchen may be in use", "The app can’t tell whether another device is playing on Kitchen. Switching to Kitchen stops anything playing on it.", "Switch to Kitchen"),
        (Confirm::ScreenReader { speaker: k.clone(), way }, "Your screen reader’s voice would play on Kitchen too", "It would be late there. To keep it on this PC, choose this PC’s output in the screen reader’s own settings.", "Switch to Kitchen"),
    ] {
        let chime = matches!(confirm, Confirm::ChimeBusy { .. }); s.situation.confirm_in_panel = Some(shown(confirm.clone())); s.situation.popups.confirmation = Some(shown(confirm));
        let About::Question(q) = view(&s).about else { panic!() };
        assert_eq!((q.title.as_str(),q.sentence.as_str()), (title,body)); assert_button(Some(&q.yes), Some((yes,Command::Confirm { seq: 7, yes:true })));
        assert_button(Some(&q.no), Some(("Cancel",Command::Confirm { seq: 7, yes:false })));
        let clock = by_clock::confirmation(&s).unwrap(); assert_eq!((clock.seq, clock.since_ms), (7,2000));
        assert_eq!(clock.what, QuestionView { sentence: if chime { body.into() } else { format!("{body} Until you switch, the sound stays on this PC.") }, ..q });
    }
    s.situation.confirm_in_panel = Some(shown(Confirm::ScreenReader { speaker: k, way }));
    s.situation.popups.confirmation = None;
    for (routing, yes) in [(RoutingQuestion::StartSwitch, "Switch to Kitchen"), (RoutingQuestion::TakePlayback, "Play this PC’s sound on Kitchen")] {
        s.situation.confirm_under_routing = Some(routing);
        let About::Question(q) = view(&s).about else { panic!() };
        assert_button(Some(&q.yes), Some((yes, Command::Confirm { seq: 7, yes: true })));
        assert_button(Some(&q.no), Some(("Cancel", Command::Confirm { seq: 7, yes: false })));
    }
}

#[test]
fn tray_and_window_words() {
    let mut s = scene();
    s.speakers[0].last_used = Some(15);
    s.situation.amber = true;
    for i in 0..10 {
        let name = format!("Room {i}");
        let mut sp = seen(id(&name), &name);
        sp.used_here = i % 2 == 0;
        sp.last_used = Some(i);
        let state = match i {
            6 => RowState::NotFound,
            4 => RowState::RepairFirst,
            _ => RowState::Plain,
        };
        s.situation.speakers.push(SpeakerNow {
            can_chime: true,
            id: sp.id.clone(),
            is_place: false,
            way: sp.way,
            state,
        });
        s.speakers.push(sp);
    }
    view(&s);
    let tray = by_clock::tray(&s);
    assert_eq!(tray.tooltip, "Stream To Speaker – Kitchen · Playing");
    assert!(tray.accent && tray.amber);
    let labels: Vec<_> = tray.menu.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Stream To Speaker",
            "Open",
            "This PC",
            "Kitchen",
            "Room 0",
            "Room 1",
            "Room 2",
            "Room 3",
            "Room 4",
            "Room 5",
            "Room 6",
            "Room 7",
            "Room 8",
            "Room 9",
            "Settings",
            "Quit (sound returns to this PC)"
        ]
    );
    assert_eq!(tray.menu.iter().filter(|e| e.checked).count(), 1);
    assert!(tray.menu[3].checked);
    assert_eq!(tray.menu[10].status.as_deref(), Some("Not found"));
    assert_eq!(tray.menu[10].command, None);
    assert!(!tray.menu[10].enabled);
    assert_eq!(tray.menu[0].command, None);
    assert_eq!(tray.menu[1].command, Some(Command::Open(Open::Panel)));
    assert_eq!(tray.menu[2].command, Some(to_pc()));
    assert_eq!(tray.menu[3].command, None);
    assert_eq!(tray.menu[4].command, Some(switch_to(id("Room 0"))));
    assert_eq!(tray.menu[13].command, Some(switch_to(id("Room 9"))));
    assert_eq!(tray.menu[14].command, Some(Command::Open(Open::Settings)));
    assert_eq!(tray.menu[15].command, Some(Command::Quit));
    let w = by_clock::window_words(&s);
    assert_eq!(w.strip.as_deref().unwrap(), "Closing this window keeps the sound playing. Click the app’s icon to open the controls.");
    s.situation.window_close_explained = true;
    assert!(by_clock::window_words(&s).strip.is_none());
    assert_eq!(w.title, "The app is still running");
    assert_eq!(
        w.sentence,
        "Look for the app’s icon in the system tray on the taskbar or under its ^ arrow (Show hidden icons)."
    );
    assert_button(
        Some(&w.quit),
        Some(("Quit (sound returns to this PC)", Command::Quit)),
    );
    on_pc(&mut s);
    s.speakers.truncate(1);
    s.situation.amber = false;
    view(&s);
    let tray = by_clock::tray(&s);
    assert!(!tray.accent && !tray.amber);
    assert_eq!(tray.tooltip, "Stream To Speaker – This PC · Playing");
    assert!(tray.menu[2].checked && tray.menu[2].command.is_none());
    assert_eq!(tray.menu.last().unwrap().label, "Quit");
    assert_button(
        Some(&by_clock::window_words(&s).quit),
        Some(("Quit", Command::Quit)),
    );
}

/// Exercise the same scenes on the thread recording the sentence keys.
#[test]
fn notes_follow_the_apps_sent_to_the_speaker() {
    let mut s = pc();
    s.situation.only_some_apps = true;
    assert_eq!(by_clock::tray(&s).menu.last().unwrap().label, "Quit, leaving selected apps silent");
    assert_button(Some(&by_clock::window_words(&s).quit), Some(("Quit, leaving selected apps silent", Command::Quit)));
    let mut connecting = named("pc-connecting-to-kitchen");
    connecting.situation.only_some_apps = true;
    assert!(matches!(panel(&connecting).about, About::Line { text, .. } if text == "Connecting to Kitchen…"));
    let mut n = note(stopped());
    for (ahead, words) in [
        (Some(Ahead::Connecting), "Trying again. If that doesn’t work, the sound from your selected apps moves to this PC."),
        (Some(Ahead::WhenSoundStarts), "If Kitchen still can’t play when your selected apps make sound, they play on this PC."),
        (None, "The sound from your selected apps moved to this PC at 21:14."),
    ] {
        n.ahead = ahead;
        assert_eq!(super::notes::note(&s, &n).sentence, words);
    }
    let unplugged = Note { ahead: Some(Ahead::WhenSoundStarts), cause: Cause::Disconnected { speaker: kitchen() }, ..n.clone() };
    assert_eq!(super::notes::note(&s, &unplugged).sentence, "Another device may be using Kitchen, so your selected apps play on this PC when they make sound.");
    s.situation.popups.popup = Some(shown(Popup::Note(n.clone())));
    assert_eq!(by_clock::popup(&s).unwrap().what.sentence.as_deref(), Some("Your selected apps now play on this PC."));
    s.situation.popups.popup = Some(shown(Popup::DidntGetReady { speaker: kitchen(), why: PickWhy::Refused }));
    assert_eq!(by_clock::popup(&s).unwrap().what.sentence.as_deref(), Some("Selected apps play on this PC."));
    n.available_again = true;
    assert_eq!(super::notes::note(&s, &n).sentence, "Selected apps play on this PC.");
}

#[test]
fn muted_and_zero_volume_rest_the_playing_bars() {
    for mut scene in [scene(), pc()] {
        let active = "Playing";
        for (level, text, sign) in [
            (Some(Level { muted: true, ..Level::at(35) }), format!("{active} · Muted"), Sign::Still),
            (Some(Level::at(0)), format!("{active} · Volume 0"), Sign::Still),
            (None, active.to_string(), Sign::Bars),
        ] {
            if scene.situation.place_speaker().is_some() { scene.volume.place = level; } else { scene.volume.pc = level; }
            let state = panel(&scene).place.state;
            assert_eq!((state.text.as_str(), state.sign), (text.as_str(), sign));
            assert!(by_clock::tray(&scene).tooltip.ends_with(&text));
        }
    }
}

#[test]
fn other_devices_notes_and_actions() {
    for (sample, sentence, actions) in [
        ("listening-playing", "Kitchen Sub is playing the stream too. You picked Kitchen.\nYou can change this in Settings.",
            vec!["Stop Kitchen Sub", "Allow Kitchen Sub", "Always allow other devices", "Always block other devices"]),
        ("listening-playing-unknown", "A device at 192.168.1.51 is playing the stream too. You picked Kitchen.\nYou can change this in Settings.",
            vec!["Stop it", "Allow this device", "Always allow other devices", "Always block other devices"]),
        ("listening-allowed", "Kitchen Sub (192.168.1.51) can play the stream whenever Kitchen plays. If it stays silent, try Kitchen again. You can stop allowing it in Kitchen’s settings.", vec!["Undo", "Try Kitchen again"]),
        ("listening-refused", "Kitchen lists Kitchen Sub (192.168.1.51) as part of its group. It tried to play the stream and wasn’t allowed. Once allowed, it can play the stream whenever Kitchen plays. Allowing all devices applies to every speaker until you change this in Settings.", vec!["Allow Kitchen Sub", "Always allow other devices", "Show 2 more"]),
        ("listening-blocked", "Kitchen Sub is blocked from playing the stream.", vec!["Undo"]),
        ("listening-any", "Other devices can play the stream, and the app won’t tell you.", vec!["Undo"]),
        ("listening-others-blocked", "Besides this PC, only Kitchen, the rooms grouped with it and devices you allow can play the stream.", vec!["Undo"]),
    ] {
        let line = panel(&named(sample)).notice.unwrap();
        assert_eq!(line.text, sentence);
        assert_eq!(line.link.iter().chain(&line.other_links).map(|a| a.label.as_str()).collect::<Vec<_>>(), actions);
        assert_eq!(line.close.unwrap().label, "Close");
    }
    for (known, sentence) in [
        (true, "Kitchen Sub (192.168.1.51) can play the stream whenever Kitchen plays."),
        (false, "The device at 192.168.1.51 can play the stream when Kitchen plays, until this app closes."),
    ] {
        let mut scene = named("listening-playing");
        let r = scene.notices.listening.as_mut().unwrap();
        r.state = super::facts::ListeningState::AllowedWhilePlaying;
        r.temporary = !known;
        if !known { r.name = None; }
        let line = panel(&scene).notice.unwrap();
        assert_eq!(line.text, sentence);
        assert_eq!(line.link.unwrap().label, "Undo");
    }
}

#[test]
fn a_refused_devices_link_only_uses_a_distinct_name() {
    let mut scene = named("listening-refused");
    assert!(panel(&named("listening-part-unnamed")).notice.unwrap().text.contains("Kitchen lists the speaker at 192.168.1.51 as part of its group."));
    assert!(panel(&named("listening-unknown-v4")).notice.unwrap().text.contains("Allow it only if you recognize it as part of Kitchen"));
    let mut allowed = named("listening-allowed");
    allowed.notices.listening.as_mut().unwrap().name = None;
    assert!(panel(&allowed).notice.unwrap().text.starts_with("The device at 192.168.1.51 can play the stream whenever Kitchen plays."));
    for (name, ambiguous, label) in [
        (None, false, "Allow this device"),
        (Some("fe80::1%12"), false, "Allow this device"),
        (Some("Kitchen"), false, "Allow this device"),
        (Some("Sub"), true, "Allow this device"),
        (Some("Kitchen Sub"), false, "Allow Kitchen Sub"),
    ] {
        let request = scene.notices.listening.as_mut().unwrap();
        request.name = name.map(str::to_owned);
        request.ambiguous = ambiguous;
        let notice = panel(&scene).notice.unwrap();
        assert_eq!(notice.link.unwrap().label, label);
        assert_eq!(notice.other_links[0].label, "Always allow other devices");
    }
}

#[test]
fn a_held_reminder_names_its_original_place_after_a_switch() {
    let notice = panel(&named("notice-quiet-popup")).notice.unwrap();
    assert_eq!(notice.text, "Pop-up held at 14:05 · Connected to Kitchen.");
    assert_eq!(notice.close.unwrap().command, Command::DismissNotice(NoticeKind::MissedPopup));
}

#[test]
fn words_about_sound_follow_the_available_output_and_reader() {
    let mut scene = named("pc-headphones-connected");
    for kind in [OutputKind::Headphones, OutputKind::Display] {
        scene.outputs[1].kind = kind;
        for speakers_after in [true, false] {
            scene.situation.disconnect_to_speakers = speakers_after;
            let sentence = super::notes::note(&scene, scene.situation.note.as_ref().unwrap()).sentence;
            assert!(sentence.starts_with("The sound moved here from Kitchen."));
            assert_eq!(sentence.contains("this PC’s speakers"), speakers_after);
        }
    }
    let mut no_output = named("pc-no-output");
    no_output.situation.standing.push(Standing::NoSpeakerChosen);
    let About::Note(note) = panel(&no_output).about else { panic!("missing note") };
    assert_eq!(note.sentence, "Choose a speaker in the list.");
    assert_eq!(by_clock::popup_words(&no_output, &Popup::NoSpeakerChosen).sentence.as_deref(),
        Some("Click the app’s icon in the system tray to choose a speaker."));
    no_output.situation.standing = vec![Standing::OutputMissing];
    for state in [RepairNow::NotAsked, RepairNow::Running, RepairNow::NotApproved] {
        no_output.repair = state;
        assert!(!super::notes::repair(&no_output).sentence.contains("stays on this PC"));
    }
    let mut observer = named("listening-playing");
    for reading in [false, true] {
        observer.notices.listening.as_mut().unwrap().reading = reading;
        let notice = panel(&observer).notice.unwrap();
        assert_eq!(notice.text.contains("is playing the stream"), reading);
        assert_eq!(notice.text.contains("asked to play the stream"), !reading);
        let r = observer.notices.listening.as_ref().unwrap();
        let popup = by_clock::popup_words(&observer, &Popup::OtherDevicePlaying {
            reading, speaker: r.speaker.clone(), name: r.name.clone(), address: r.address,
        });
        assert_eq!(popup.title.contains("is playing the stream"), reading);
        assert_eq!(popup.title.contains("asked to play the stream"), !reading);
    }
}

pub(super) fn check_all_scenes() {
    words_about_sound_follow_the_available_output_and_reader();
    a_held_reminder_names_its_original_place_after_a_switch();
    the_volume_limit_and_music_assistant_level_have_specific_words();
    other_devices_notes_and_actions();
    a_refused_devices_link_only_uses_a_distinct_name();
    muted_and_zero_volume_rest_the_playing_bars();
    notes_follow_the_apps_sent_to_the_speaker();
    sound_plays_on_kitchen();
    nothing_plays_on_kitchen();
    sound_starts_and_connects();
    start_has_waited_two_seconds();
    clicked_a_row();
    speaker_away_while_quiet();
    headphones_connected();
    headphones_disconnected();
    pc_without_an_output();
    every_cause_and_form_has_the_rules_button_mark_and_close();
    status_lines_follow_precedence_and_link_to_the_right_page();
    lasting_notes_and_repairs();
    figures_ways_and_a_press();
    delay_limits_fixed_progress_and_dimmed_states();
    rows_show_the_state_and_its_actions();
    every_speaker_has_its_row_in_one_order_and_search();
    the_notice_line_says_one_thing_in_order();
    outputs_and_volume_belong_to_the_place();
    no_speaker_chosen_names_the_list_in_the_panel_and_the_icon_in_the_popup();
    popup_words_and_actions();
    confirmations_share_words_and_answers();
    tray_and_window_words();
}

#[test]
fn a_move_names_its_time_only_when_the_core_supplies_one() {
    let mut s = pc();
    let vpn = |name| Cause::StoppedResponding {
        speaker: kitchen(),
        vpn: Some(NetJoined {
            name,
            at: LocalTime::new(21, 13),
        }),
    };
    for (cause, title, body) in [
        (stopped(), "Kitchen stopped responding", "The app moved the sound to this PC at 08:02."),
        (Cause::WayFailed { speaker: kitchen(), why: PickWhy::Refused }, "Kitchen refused the connection", "The app moved the sound to this PC at 08:02."),
        (vpn(Some("Corp VPN".into())), "Kitchen stopped responding", "The app moved the sound to this PC at 08:02, just after this PC connected to “Corp VPN”."),
        (vpn(None), "Kitchen stopped responding", "The app moved the sound to this PC at 08:02, just after this PC made a new network connection."),
        (Cause::GroupedInto { speaker: kitchen(), with: "Living Room".into() }, "Kitchen was grouped with Living Room", "The app moved the sound to this PC at 08:02. Kitchen can play it again once it leaves that group."),
        (Cause::SwitchedAfterQuiet { from: kitchen() }, "Nothing played for 30 minutes", "The app moved the sound from Kitchen to this PC at 08:02."),
        (Cause::HeadphonesGone { before: kitchen(), name: "Headphones".into() }, "Headphones disconnected", "The sound moved to this PC’s speakers at 08:02."),
        (Cause::Removed { speaker: kitchen() }, "You removed Kitchen", "The app moved the sound to this PC."),
    ] {
        for at in [Some(LocalTime::new(8,2)), None] {
            s.situation.note = Some(Note { at, ..note(cause.clone()) });
            let About::Note(v) = view(&s).about else { panic!() };
            assert_eq!(v.title,title);
            assert_eq!(v.sentence, if at.is_some() { body.into() } else { body.replace(" at 08:02", "") });
        }
    }
    s.lang = Lang::Test;
    s.situation.note = Some(Note {
        at: Some(LocalTime::new(8, 2)),
        ..note(stopped())
    });
    let About::Note(v) = view(&s).about else {
        panic!()
    };
    assert_eq!(v.sentence, "The app moved the sound to this PC at 8.02.");
}

#[test]
fn a_speaker_on_its_own_way_can_be_switched_to_the_airplay_way_it_offers() {
    let mut s = seen(kitchen(), "Kitchen");
    assert_eq!(s.airplay_way(), None, "it offers no AirPlay way");
    s.ways.push(way(WayChoice::AirPlayShort, 300));
    assert_eq!(s.airplay_way(), Some(WayChoice::AirPlayShort));
    // The steadier one of the two.
    s.ways.push(way(WayChoice::AirPlaySteady, 2_000));
    assert_eq!(s.airplay_way(), Some(WayChoice::AirPlaySteady));
    // The one it last used by AirPlay, while it is offered.
    s.airplay = Some(WayChoice::AirPlayShort);
    assert_eq!(s.airplay_way(), Some(WayChoice::AirPlayShort));
    s.ways.retain(|w| w.way != WayChoice::AirPlayShort);
    assert_eq!(s.airplay_way(), Some(WayChoice::AirPlaySteady));
    // On AirPlay already: there is nothing to switch to.
    s.way = WayChoice::AirPlaySteady;
    assert_eq!(s.airplay_way(), None);
}

#[test]
fn a_stale_repair_result_and_a_missing_name() {
    let mut s = pc();
    s.repair = RepairNow::Worked;
    s.situation.standing.push(Standing::OutputMissing);
    assert_note(
        view(&s).about,
        Mark::Warn,
        "The Stream To Speaker output device is missing",
        "The sound stays on this PC. Repair puts it back; it needs administrator approval.",
        Some(("Repair", Command::RepairOutput)),
        false,
    );
    s.repair = RepairNow::NotAsked;
    s.situation.standing.clear();
    s.speakers.clear();
    s.situation.note = Some(note(Cause::Removed { speaker: kitchen() }));
    assert_note(
        view(&s).about,
        Mark::Info,
        "You removed Speaker",
        "The app moved the sound to this PC.",
        None,
        true,
    );
}

const NEVER: &[&str] = &[
    "streaming enabled",
    "standing by",
    "resync",
    "rescan",
    "latency",
    "timing",
    "trim",
    "drain",
    "in sync",
    "packet",
    "listener",
    "ppm",
    "raop",
    "et=4",
    "coordinator",
    "0.0.0.0",
    "earlier",
    "airplay 2",
    "buffer",
    "error",
];

fn has_address(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.')).any(|w| {
        let parts: Vec<&str> = w.split('.').collect();
        parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3)
    })
}

/// `twins`: the names that may carry an address, because two entries share
/// them.
pub(super) fn check_words_allowing(what: &str, kind: &str, text: &str, twins: &[String]) {
    assert!(!text.trim().is_empty() || kind == "delay button", "{what}: empty {kind}");
    assert!(!text.contains('{') && !text.contains('}'), "{what}: unfilled placeholder in {kind}: {text}");
    let lower = text.replace("Buffered", "").to_lowercase();
    for w in NEVER {
        assert!(!lower.contains(w), "{what}: “{w}” in {kind}: {text}");
    }
    assert!(!lower.split(|c: char| !c.is_alphanumeric()).any(|w| w == "pad" || w == "later"), "{what}: {text}");
    if has_address(text) {
        assert!(twins.iter().any(|t| text.contains(t.as_str())), "{what}: an address in {kind}: {text}");
    }
}

#[test]
fn every_pickable_speaker_and_pc_output_has_its_own_tray_command() {
    let mut s = named("thirty-speakers");
    s.outputs = named("pc-outputs-open").outputs;
    s.speakers[0].name = "rOOM 10".into();
    s.speakers[1].name = "Room 2".into();
    s.speakers.push(seen(SpeakerId::music_assistant(), "A"));
    s.speakers.reverse();
    let list = view(&s).list;
    let menu = by_clock::tray(&s).menu;
    // Several outputs: each is an entry that says it is this PC's, in place
    // of the one "This PC" entry; the one that plays is ticked and does nothing.
    assert_eq!(menu.iter().filter(|e| e.group_start).map(|e| e.label.as_str()).collect::<Vec<_>>(), [menu[2].label.as_str(), "Settings"]);
    let mut playing = named("kitchen-playing");
    playing.outputs.clone_from(&s.outputs);
    let playing_menu = by_clock::tray(&playing).menu;
    assert_eq!(playing_menu.iter().filter(|e| e.checked).map(|e| &e.label).collect::<Vec<_>>(), [&playing.speaker_name(&kitchen())]);
    for (entry, output) in playing_menu[2..].iter().zip(view(&playing).list.this_pc.outputs) {
        assert_eq!(entry.checked, output.marked);
    }
    let outputs = &menu[2..2 + s.outputs.len()];
    assert_eq!(outputs.len(), 3);
    assert!(!menu.iter().any(|e| e.label == "This PC"));
    for (entry, row) in outputs.iter().zip(list.this_pc.outputs) {
        assert_eq!(entry.label, format!("This PC: {}", row.name));
        assert_eq!(entry.checked, row.marked);
        assert_eq!(entry.command, (!row.marked).then_some(row.command));
    }
    assert_eq!(outputs.iter().filter(|e| e.checked).count(), 1);
    let speakers = &menu[2 + s.outputs.len()..menu.len() - 2];
    let rows = &list.rows;
    assert_eq!(speakers.len(), rows.len());
    assert_eq!(rows.last().unwrap().place, Place::MusicAssistant);
    let two = list.rows.iter().position(|r| r.name == "Room 2").unwrap();
    let ten = list.rows.iter().position(|r| r.name == "rOOM 10").unwrap();
    assert!(two < ten);
    for (entry,row) in speakers.iter().zip(rows) {
        assert_eq!((&entry.label, &entry.status, &entry.command), (&row.name, &row.text, &row.command));
    }
}

#[test]
fn the_group_slider_names_the_room_or_group_that_accepts_its_command() {
    let mut scene = named("kitchen-volume-limit");
    scene.speakers.iter_mut().find(|s| s.id == kitchen()).unwrap().kind = SpeakerKind::SonosGroup;
    scene.volume.place.as_mut().unwrap().limit = Some(30);
    for room in [None, Some("East room")] {
        scene.volume.room_only = room.map(str::to_owned);
        let volume = view(&scene).place.volume.unwrap();
        assert_eq!(volume.tip.as_ref().unwrap().contains("group as a whole"), room.is_none());
        if let Some(room) = room {
            assert!(volume.spoken.contains(room) && volume.mute_spoken.contains(room));
        }
    }
}

#[test]
fn the_volume_limit_and_music_assistant_level_have_specific_words() {
    let mut s = super::samples::named("kitchen-volume-limit");
    let v = view(&s).place.volume.unwrap();
    assert_eq!(v.spoken, "Kitchen volume, limited to 60");
    assert_eq!(v.tip.as_deref(), Some("Kitchen’s volume limit is 60. You can change it in the speaker’s settings."));
    s.speakers.iter_mut().find(|s| s.id == kitchen()).unwrap().kind = SpeakerKind::SonosGroup;
    assert_eq!(view(&s).place.volume.unwrap().tip.as_deref(), Some("Kitchen’s volume limit is 60 for the group as a whole. One room can be louder. You can change the limit in the group’s settings."));
    let v = view(&super::samples::named("music-assistant-playing")).place.volume.unwrap();
    assert_eq!(v.spoken, "Level this PC sends to Music Assistant");
    assert_eq!(v.tip.as_ref(), Some(&v.spoken));
}

#[test]
fn a_note_only_invites_picking_a_speaker_if_a_speaker_can_be_picked() {
    for sample in ["pc-plain", "pc-welcome-pair-only", "pc-welcome-none-found", "pc-welcome-search-off"] {
        let mut scene = named(sample);
        scene.situation.standing.push(Standing::NoSpeakerChosen);
        let panel = view(&scene);
        let About::Note(note) = panel.about else { panic!("missing note for {sample}") };
        assert_eq!(note.sentence.contains("Choose a speaker in the list."), panel.list.rows.iter().any(|r| r.command.is_some()), "{sample}");
    }
}
