use super::{by_clock, panel, samples, view::view, SpeakerId};

#[test]
fn every_sample_supplies_all_the_surfaces() {
    for sample in samples::all() {
        let s = sample.scene;
        let v = view(s.clone(), None, false, 7);
        assert_eq!(v.version, 7);
        assert_eq!(v.lang, s.lang);
        assert_eq!(v.scene, s, "{}", sample.name);
        assert_eq!(v.panel, panel::panel(&s));
        assert_eq!(v.tray, by_clock::tray(&s));
        assert_eq!(v.popup, by_clock::popup(&s));
        assert_eq!(v.confirmation, by_clock::confirmation(&s));
        assert_eq!(v.window, by_clock::window_words(&s));
    }
}

#[test]
fn windows_name_follows_the_named_speaker_and_device_presence() {
    let s = samples::named("pc-plain");
    let name = |id: Option<&SpeakerId>, missing| view(s.clone(), id, missing, 1).device_name;
    assert_eq!(name(None, false).as_deref(), Some("Stream To Speaker"));
    assert_eq!(
        name(Some(&samples::kitchen()), false).as_deref(),
        Some("Kitchen (Stream To Speaker)")
    );
    assert_eq!(
        name(Some(&SpeakerId::music_assistant()), false).as_deref(),
        Some("Music Assistant (Stream To Speaker)")
    );
    assert_eq!(name(Some(&samples::kitchen()), true), None);
}

#[test]
fn real_time_airplay_without_a_hearing_confirmation_does_not_claim_playback() {
    let s = samples::named("airplay-recovery");
    let speaker = s.speaker(&samples::kitchen()).unwrap();
    assert_eq!(speaker.way, super::situation::WayChoice::AirPlayShort);
    assert_eq!(speaker.realtime.heard, None);
    let state = panel::panel(&s).place.state;
    assert!(!state.text.eq_ignore_ascii_case("Playing"),
        "unconfirmed Real time AirPlay is labelled {:?}", state.text);
}

#[test]
fn short_and_cli_status_use_the_visible_panel_words() {
    for (sample, status, cli) in [
        ("kitchen-playing", "Kitchen: Playing", "Kitchen: Playing · Sonos · about 0.15 s delay · volume 32"),
        ("kitchen-muted", "Kitchen: Playing · Muted", "Kitchen: Playing · Muted · Sonos · about 0.15 s delay · muted"),
        ("airplay-upnp", "Kitchen: Playing", "Kitchen: Playing · AirPlay · Real time · about 0.3 s delay · volume 32"),
        ("office-playing", "Office: Playing", "Office: Playing · Office’s delay is about 150 ms. · volume 32"),
        ("pc-plain", "This PC · Speakers: Playing", "This PC · Speakers: Playing · volume 40"),
        ("pc-headphones-connected", "This PC · Headphones: Playing", "This PC · Headphones: Playing · volume 40"),
        ("music-assistant-playing", "Music Assistant: Playing", "Music Assistant: Playing · volume 32"),
    ] {
        let v = view(samples::named(sample), None, false, 1);
        assert_eq!(v.status, status, "{sample}");
        assert_eq!(v.cli_status, cli, "{sample}");
    }
}

#[test]
fn tray_and_phone_name_all_three_connections_to_an_unknown_maker() {
    let view = view(samples::named("airplay-upnp"), None, false, 1);
    let ways = super::phone::status(&view).delay.unwrap().ways.unwrap();
    assert_eq!(ways.options.len(), 3);
    for (option, name) in ways.options.iter().zip(["UPnP", "AirPlay · Real time", "AirPlay · Buffered"]) {
        assert_eq!(option.name, name);
        assert_eq!(option.spoken, format!("{name} · {}", option.gives));
        let entry = view.tray.menu.iter().find(|entry| entry.label == option.spoken).unwrap();
        assert_eq!(entry.checked, option.chosen);
    }
}

#[test]
fn cli_replies_use_the_published_place_and_delay() {
    use super::command::{DelayOutcome, DelayStep, Effect, Outcome};
    use super::view::cli_reply;
    use std::sync::Arc;
    let snapshot = Arc::new(view(samples::named("kitchen-removing"), None, false, 7));
    let reply = |effect| cli_reply(snapshot.lang, &Outcome { snapshot: snapshot.clone(), result: Ok(effect) });
    assert_eq!(reply(Effect::Done).text, snapshot.lang.sentence(&snapshot.status));
    let delay = DelayOutcome { speaker: samples::kitchen(), step: DelayStep::Remove(25), before_ms: -25, after_ms: -50, stopped_at_limit: false };
    assert_eq!(reply(Effect::Delay(delay.clone())).text, "Kitchen: removed 25 ms — 50 ms removed in all. Removing…");
    let mut scene = samples::named("kitchen-change-stops-sound");
    scene.progress = super::facts::Progress::ReconnectPending;
    let snapshot = Arc::new(view(scene, None, false, 8));
    let reply = cli_reply(snapshot.lang, &Outcome { snapshot: snapshot.clone(), result: Ok(Effect::Delay(delay)) });
    assert_eq!(reply.text, "Kitchen: removed 25 ms — 50 ms removed in all. Applying it: the sound stops for a few seconds.");
}

#[test]
fn first_run_does_not_change_the_panel() {
    for sample in ["pc-welcome-pick", "pc-welcome-chime", "kitchen-welcome-done"] {
        let mut s = samples::named(sample);
        for speaker in &mut s.speakers { speaker.used_here = false; }
        let first = panel::panel(&s);
        s.situation.first_run = None;
        assert_eq!(first, panel::panel(&s));
    }
}

#[test]
fn every_surface_word_is_used() {
    use super::{command::*, facts::Progress, text::{Key, Lang, USED}, view::*};
    use std::sync::Arc;
    USED.with(|used| used.borrow_mut().clear());
    super::scene_tests::check_all_scenes();
    settings_file_notices_describe_what_the_app_can_recover();
    crate::settings::views::tests::draw_welcome_words();
    for sample in samples::all() { super::phone::status(&view(sample.scene, Some(&samples::kitchen()), false, 1)); }
    super::phone::page_words(Lang::English, "Laptop");
    super::phone::act_gone(Lang::English);
    for enabled in [false, true] { super::phone::scripts_access_error(Lang::English, enabled); }
    assert_eq!(refused_stream(Lang::English, "Desk radio"), "Desk radio tried to play the stream and wasn’t allowed. Only the speaker you pick and devices you allow can play the stream. You can allow this device in Settings.");
    device_name_not_running(Lang::English);
    window_cant_draw_lines(Lang::English, true);
    crate::watcher::tests::say_everything();
    crate::watcher::window_text(Lang::English, &crate::watcher::Window::InstanceBusy { closing: false }, String::new());
    for pc in [None, Some("Laptop")] { busy_reply(Lang::English, "Kitchen", pc); }
    let mut scene = samples::named("kitchen-playing");
    let k = samples::kitchen();
    // A player the speaker's pause stopped, once the speaker plays again.
    let mut player_paused = scene.clone();
    player_paused.situation.standing.push(super::situation::Standing::PausedPlayer { speaker: k.clone(), app: "Spotify".into() });
    super::panel::panel(&player_paused);
    for progress in [Progress::Settled, Progress::Live { to_go_ms: -25 }, Progress::Live { to_go_ms: 25 }, Progress::ReconnectPending] {
        scene.progress = progress;
        for limit in [0, 100] {
            scene.speakers.iter_mut().find(|s| s.id == k).unwrap().ways[0].range.max_removed_ms = limit;
            let snapshot = Arc::new(view(scene.clone(), None, false, 1));
            let reply = |result| cli_reply(snapshot.lang, &Outcome { result, snapshot: snapshot.clone() });
            for step in [DelayStep::Reset, DelayStep::Remove(25), DelayStep::Add(25), DelayStep::SetTotal(0), DelayStep::SetTotal(100)] {
                for (before_ms, after_ms, stopped_at_limit) in [(25, 25, true), (25, 0, false), (0, -25, false), (0, 25, false), (0, 25, true)] {
                    reply(Ok(Effect::Delay(DelayOutcome { speaker: k.clone(), step, before_ms, after_ms, stopped_at_limit })));
                }
            }
            for why in [Refusal::NoDelayHere, Refusal::MusicAssistantDelay, Refusal::FixedOnSteady { speaker: k.clone() },
                Refusal::UnknownPlace { name: "Office".into() }, Refusal::OnlyFromWindow { speaker: k.clone() }] {
                reply(Err(why));
            }
        }
    }
    for kind in [super::facts::SpeakerKind::HomePod, super::facts::SpeakerKind::HomePodPair, super::facts::SpeakerKind::AppleTv,
        super::facts::SpeakerKind::SonosGroup, super::facts::SpeakerKind::SonosPair, super::facts::SpeakerKind::Other { maker: None },
        super::facts::SpeakerKind::AirPlay, super::facts::SpeakerKind::Sendspin] {
        crate::settings::words::kind_short(Lang::English, &kind);
    }
    // The native menu is built on Windows. Count the words its production
    // menu builder requests, alongside the surfaces drawn by this test.
    let native_menu = include_str!("../shell/tray.rs").split("#[cfg(test)]").next().unwrap();
    // The preview gallery and network-error diagnostics have their own rendering tests.
    let gallery = [include_str!("../ui/gallery.rs"), include_str!("../ui/delay.rs")];
    let diagnostics = include_str!("../airplay/ap2_session.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
    let unused: Vec<_> = USED.with(|used| Key::ALL.iter()
        .filter(|k| !crate::settings::words::is_settings_key(**k) && !used.borrow().contains(k)
            && !(format!("{k:?}").starts_with("Gallery") && gallery.iter().any(|s| s.contains(&format!("t!(Lang::English, {k:?}"))))
            && !(format!("{k:?}").ends_with("Advice") && diagnostics.contains(&format!("t!(Lang::English, {k:?})")))
            && !native_menu.contains(&format!("t!(lang, {k:?})"))).collect());
    assert!(unused.is_empty(), "sentences no surface uses: {unused:?}");
}

#[test]
fn settings_file_notices_describe_what_the_app_can_recover() {
    use crate::{model::text::Lang, user_config::{LoadNotice, SaveProblem}};
    let lang = Lang::English;
    let read = |n: LoadNotice| n.panel_text(lang, &|_| None).unwrap();
    assert!(read(LoadNotice { all_reset: true, ..Default::default() }).contains("default settings"));
    assert!(read(LoadNotice { restored_from_backup: true, ..Default::default() }).contains("backup copy"));
    for (kind, cause) in [(crate::user_config::FailKind::Refused, "read-only"), (crate::user_config::FailKind::DiskFull, "disk is full")] {
        assert!(SaveProblem::Failed { why: String::new(), kind }.panel_text(lang).contains(cause));
    }
    for (field, expected) in [("delay_choice", "choice of AirPlay · Real time or AirPlay · Buffered"), ("realtime_answer", "answer about AirPlay · Real time")] {
        let notice = LoadNotice { reset: vec![vec!["speaker_settings".into(), "k".into(), field.into()]], ..Default::default() };
        assert!(read(notice).contains(expected));
    }
    let notice = LoadNotice { reset: ["show_as", "delay_change_ms", "tone", "volume_limit", "song_titles"].iter()
        .map(|field| vec!["speaker_settings".into(), "id".into(), (*field).into()]).collect(), reset_kept_as: Some("copy".into()), ..Default::default() };
    let line = read(notice);
    assert!(line.contains("A speaker’s name, A speaker’s delay, A speaker’s tone, and 2 more."));
    assert!(line.contains("copy of the original settings"));
    assert!(SaveProblem::CopyNotKept { why: String::new() }.panel_text(lang).contains("start it again to retry"));
}

#[test]
fn truth_every_playback_status_describes_the_signal_and_its_volume() {
    use super::situation::Standing;
    for (detail, playing) in [(None, "Playing"), (Some(Standing::RoomJoined { room: "Den".into() }), "Playing · now also in Den"),
        (Some(Standing::AppElsewhere { app: "Chrome".into(), output: super::PcOutputId::new("Speakers") }), "Playing · Chrome on this PC"),
        (Some(Standing::OnlySomeApps { none_playing: false, apps: vec![] }), "Playing · only selected apps")] {
        for (volume, muted, suffix) in [(32, false, ""), (32, true, " · Muted"), (0, false, " · Volume 0")] {
            let mut scene = samples::named("kitchen-playing");
            scene.situation.standing.extend(detail.clone());
            let level = scene.volume.place.as_mut().unwrap();
            level.value = volume;
            level.muted = muted;
            let v = view(scene, None, false, 1);
            let phone = super::phone::status(&v);
            let expected = format!("{playing}{suffix}");
            assert_eq!(v.panel.place.state.text, expected);
            assert_eq!(phone.place.state, expected);
            for line in [&v.tray.tooltip, &v.status, &v.cli_status] {
                assert!(line.contains(&expected), "{expected} missing from {line}");
            }
        }
    }
}

#[test]
fn truth_recovery_and_quit_never_promise_unavailable_playback() {
    use super::situation::{Ahead, Popup, Spot};
    for sample in samples::all() {
        for selected_apps in [false, true] {
            let mut scene = sample.scene.clone();
            scene.situation.only_some_apps = selected_apps;
            scene.situation.pc_output = None;
            scene.outputs.clear();
            if scene.situation.place_speaker().is_none() { scene.situation.spot = Spot::ThisPc(None); }
            let v = view(scene.clone(), None, false, 1);
            assert!(!v.tray.menu.last().unwrap().label.contains("returns") && !v.window.quit.label.contains("returns"), "Quit on {}", sample.name);
            if scene.situation.place_speaker().is_some() {
                assert!(v.panel.list.this_pc.command.is_none() && !super::phone::status(&v).places[0].can_switch);
                assert!(v.tray.menu.iter().filter(|e| e.label == "This PC").all(|e| !e.enabled));
            }
            if let Some(n) = &scene.situation.note {
                let note = super::notes::note(&scene, n);
                let popup = by_clock::popup_words(&scene, &Popup::Note(n.clone()));
                if n.ahead.is_some() || scene.situation.place_speaker().is_none() {
                    assert!(note.sentence.contains("nothing to play on"), "{}: {}", sample.name, note.sentence);
                    assert_eq!(popup.sentence.as_ref(), Some(&note.sentence));
                }
                if n.ahead == Some(Ahead::Connecting) {
                    let original = super::notes::note(&sample.scene, n);
                    assert!(!original.sentence.contains("in a few seconds"), "{}", original.sentence);
                }
            }
        }
    }
}

#[test]
fn quit_names_the_return_only_when_the_sound_can_follow() {
    let at_home = view(samples::named("pc-plain"), None, false, 1);
    assert_eq!(at_home.tray.menu.last().unwrap().label, "Quit");
    assert_eq!(at_home.window.quit.label, "Quit");
    for output in [true, false] {
        for apps in [None, Some(vec![]), Some(vec!["Music".into()])] {
            for selected in [false, true] {
                let mut scene = samples::named("kitchen-playing");
                if !output { scene.outputs.clear(); scene.situation.pc_output = None; }
                scene.situation.only_some_apps = selected;
                scene.apps_on_ours = apps.clone();
                let expected = if selected { "Quit, leaving selected apps silent" }
                    else if output && apps.as_ref().is_none_or(Vec::is_empty) { "Quit (sound returns to this PC)" }
                    else { "Quit" };
                let v = view(scene, None, false, 1);
                assert_eq!(v.tray.menu.last().unwrap().label, expected);
                assert_eq!(v.window.quit.label, expected);
            }
        }
    }
}
