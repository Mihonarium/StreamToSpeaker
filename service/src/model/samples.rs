//! Named examples of the facts that drive the panel.

use super::command::Command;
use super::facts::*;
use super::scene::*;
use super::situation::*;
use super::state::{PcOutputId, Place, SpeakerId};
use super::text::{Lang, LocalTime};

pub fn id(name: &str) -> SpeakerId {
    SpeakerId::new(name)
}
pub fn kitchen() -> SpeakerId {
    id("kitchen")
}
pub fn way(choice: WayChoice, own_ms: u32) -> WaySeen {
    WaySeen {
        way: choice,
        delay: SpeakerDelay::asked(own_ms),
        adjustment_floor_ms: 0,
        range: DelayRange {
            max_removed_ms: 100,
            max_added_ms: 200,
        },
        applies: Applies::Live,
        offer: None,
    }
}
pub fn seen(id: SpeakerId, name: &str) -> SpeakerSeen {
    SpeakerSeen {
        realtime: Default::default(),
        carried_delay: false,
        airplay_id: None,
        needs_airplay_password: false,
        id,
        name: name.into(),
        kind: SpeakerKind::Sonos,
        ways: vec![way(WayChoice::Native, 150)],
        way: WayChoice::Native,
        airplay: None,
        used_here: true,
        last_used: None,
        address: None,
    }
}
pub fn output(name: &str, kind: OutputKind) -> PcOutput {
    PcOutput {
        id: PcOutputId::new(name),
        friendly: format!("{name} (Realtek Audio)"),
        name: name.into(),
        device: "Realtek Audio".into(),
        kind,
    }
}
pub fn scene() -> Scene {
    let output = output("Speakers", OutputKind::Speakers);
    Scene {
        connection: 1, attempt: None, playback_issue: None,
        lang: Lang::English,
        start_at_sign_in: true,
        apps_on_ours: Some(Vec::new()),
        situation: Situation {
            disconnect_to_speakers: false,
            only_some_apps: false,
            spot: Spot::Speaker(kitchen()),
            pc_output: Some(output.id.clone()),
            away: None,
            doing: Doing::Playing,
            input_active: true,
            amber: false,
            note: None,
            picking: None,
            pick_failed: None,
            standing: vec![],
            speakers: vec![SpeakerNow {
                can_chime: true,
                id: kitchen(),
                state: RowState::Plain,
                way: WayChoice::Native,
                is_place: true,
            }],
            confirm_in_panel: None,
            confirm_under_routing: None,
            popups: Popups::default(),
            window_close_explained: false,
            first_run: None,
            heard_at_welcome: false,
            welcome_waits: false,
        },
        outputs: vec![output],
        speakers: vec![seen(kitchen(), "Kitchen")],
        unlisted: Vec::new(),
        volume: VolumeFacts {
            room_only: None,
            pc: Some(Level::at(62)),
            place: Some(Level::at(35)),
        },
        progress: Progress::Settled,
        steps: DelaySteps::default(),
        search: SearchFacts::default(),
        networks: Vec::new(),
        repair: RepairNow::NotAsked,
        notices: NoticeFacts::default(),
    }
}
pub fn on_pc(s: &mut Scene) {
    s.situation.spot = Spot::ThisPc(s.situation.pc_output.clone());
    for now in &mut s.situation.speakers {
        now.is_place = false;
    }
}
pub fn pc() -> Scene {
    let mut s = scene();
    on_pc(&mut s);
    s
}
pub fn note(cause: Cause) -> Note {
    Note {
        cause,
        at: Some(LocalTime::new(21, 14)),
        ahead: None,
        available_again: false,
    }
}
pub fn stopped() -> Cause {
    Cause::StoppedResponding {
        speaker: kitchen(),
        vpn: None,
    }
}
pub fn pick(speaker: SpeakerId) -> Picking {
    Picking {
        speaker,
        way: WayChoice::Native,
        by: SwitchBy::Switch,
        from: SwitchFrom::Window,
        can_cancel: true,
    }
}
pub fn shown<T>(what: T) -> Shown<T> {
    Shown {
        seq: 7,
        what,
        since_ms: 2000,
    }
}
pub fn switch_to(speaker: SpeakerId) -> Command {
    Command::Switch {
        place: Place::of_speaker(&speaker),
        way: None,
    }
}
pub fn to_pc() -> Command {
    Command::Switch {
        place: Place::ThisPc,
        way: None,
    }
}

/// A model scene and its stable name in the preview gallery.
pub struct Sample {
    pub name: &'static str,
    pub scene: Scene,
}

fn home() -> Scene {
    let mut s = scene();
    s.outputs.push(output("Headphones", OutputKind::Headphones));
    s.volume.pc = Some(Level::at(40));
    s.volume.place = Some(Level::at(32));
    let mut kitchen = s.speakers.remove(0);
    kitchen.ways.push(way(WayChoice::AirPlaySteady, 2000));
    let mut bedroom = seen(id("bedroom"), "Bedroom");
    bedroom.kind = SpeakerKind::HomePodPair;
    let mut group = seen(id("living"), "Living Room + Dining Room");
    group.kind = SpeakerKind::SonosGroup;
    s.speakers = vec![
        bedroom,
        seen(id("garage"), "Garage"),
        kitchen,
        group,
        seen(id("office"), "Office"),
    ];
    s.situation.speakers = s
        .speakers
        .iter()
        .map(|sp| SpeakerNow {
            can_chime: true,
            id: sp.id.clone(),
            is_place: sp.id == self::kitchen(),
            way: sp.way,
            state: if sp.id == id("garage") {
                RowState::NotFound
            } else {
                RowState::Plain
            },
        })
        .collect();
    s
}

/// A newer version on offer, as the samples have it.
pub fn offer(installs_here: bool) -> UpdateOffer {
    UpdateOffer {
        progress: Default::default(),
        stopped: None,
        version: "0.2.1".into(),
        installs_here,
    }
}

fn row_state(s: &mut Scene, id: &SpeakerId, state: RowState) {
    let row = s.situation.speakers.iter_mut().find(|r| r.id == *id).unwrap();
    row.state = state;
    if matches!(state, RowState::PairWaiting { .. } | RowState::CantPlay) {
        row.can_chime = false;
    }
}

fn speaker_mut<'a>(s: &'a mut Scene, id: &SpeakerId) -> &'a mut SpeakerSeen {
    s.speakers.iter_mut().find(|sp| &sp.id == id).unwrap()
}
fn add_speaker(s: &mut Scene, sp: SpeakerSeen) {
    s.situation.speakers.push(SpeakerNow {
        can_chime: true,
        id: sp.id.clone(),
        state: RowState::Plain,
        way: sp.way,
        is_place: false,
    });
    s.speakers.push(sp);
}
fn on_speaker(s: &mut Scene, id: SpeakerId) {
    for r in &mut s.situation.speakers {
        r.is_place = r.id == id;
    }
    s.situation.spot = Spot::Speaker(id);
}

/// Build one example. An unknown name is a programming error.
pub fn named(name: &str) -> Scene {
    if name.starts_with("apps-") {
        return apps(name);
    }
    let mut s = home();
    let k = kitchen();
    if name.starts_with("pc-") {
        on_pc(&mut s);
    }
    match name {
        "pc-plain" => {}
        "pc-unsupported-airplay" => {
            let receiver = speaker_mut(&mut s, &k);
            receiver.name = "Den TV".into();
            receiver.kind = SpeakerKind::AppleTv;
            receiver.ways.clear();
            row_state(&mut s, &k, RowState::CantPlay);
        }
        "pc-sound-on-headphones" => {
            s.situation.doing = Doing::NothingPlaying;
            s.situation.standing.push(Standing::SoundOnOutput(s.outputs[1].id.clone()));
        }
        "kitchen-muted-except-chrome" => {
            s = named("kitchen-except-an-app");
            s.volume.place.as_mut().unwrap().muted = true;
        }
        "kitchen-no-pc-output" => {
            s.outputs.clear();
            s.situation.pc_output = None;
        }
        "kitchen-retrying-no-output" => {
            s = named("kitchen-not-responding-trying");
            s.outputs.clear();
            s.situation.pc_output = None;
        }
        "pc-connecting-no-output" => {
            s = named("pc-no-output");
            s.situation.picking = Some(pick(k.clone()));
            row_state(&mut s, &k, RowState::Connecting);
        }
        "pc-no-output-after-retry" => {
            s = named("pc-no-output");
            let n = note(stopped());
            s.situation.note = Some(n.clone());
            s.situation.popups.popup = Some(shown(Popup::Note(n)));
        }
        "pc-welcome-pick" => s.situation.first_run = Some(FirstRunStep::One),
        "pc-welcome-no-speaker-chosen" | "pc-welcome-no-speaker-before-switch" => {
            s.situation.first_run = Some(if name.ends_with("switch") {
                FirstRunStep::Two { speaker: k, level: None, limit: 100 }
            } else { FirstRunStep::One });
            s.situation.standing.push(Standing::NoSpeakerChosen);
        }
        "updated-from-earlier" => {
            on_pc(&mut s);
            s.notices.updated_to = Some("0.2.0".into());
        }
        "pc-welcome-code" => {
            s = named("pc-den-needs-code");
            s.situation.first_run = Some(FirstRunStep::One);
            s.situation.pick_failed = Some(PickFailed { password_request: None, speaker: id("den"), why: PickWhy::NeedsSecret(super::state::Secret::Code),
                by: SwitchBy::FirstRun, from: SwitchFrom::Window });
        }
        "pc-welcome-password" => {
            s = named("pc-office-needs-password");
            s.situation.first_run = Some(FirstRunStep::One);
            s.situation.pick_failed.as_mut().unwrap().by = SwitchBy::FirstRun;
        }
        "pc-welcome-looking" | "pc-welcome-none-found" | "pc-welcome-search-off" | "pc-welcome-wifi-disconnected" => {
            s.situation.first_run = Some(FirstRunStep::One);
            s.situation.speakers.clear();
            s.speakers.clear();
            s.search.phase = match name {
                "pc-welcome-looking" => SearchPhase::Looking,
                "pc-welcome-none-found" => SearchPhase::NoneFound,
                _ => SearchPhase::Off,
            };
            if name.ends_with("disconnected") { s.notices.adapter_off = Some("Wi-Fi".into()); }
        }
        "pc-welcome-busy" => {
            s.situation.first_run = Some(FirstRunStep::One);
            row_state(&mut s, &k, RowState::PlayingElse);
            s.situation.confirm_in_panel = Some(shown(Confirm::ChimeBusy { speaker: k, who: None }));
        }
        "pc-welcome-retry-busy" | "pc-welcome-retry-failed" => {
            s = named("pc-welcome-chime");
            if name.ends_with("busy") {
                s.situation.confirm_in_panel = Some(shown(Confirm::ChimeBusy { speaker: k, who: None }));
            } else {
                s.situation.pick_failed = Some(PickFailed { password_request: None, speaker: k, why: PickWhy::NotResponding, by: SwitchBy::FirstRun, from: SwitchFrom::Window });
            }
        }
        "pc-welcome-mixed" => {
            s = named("pc-music-assistant-not-connected");
            row_state(&mut s, &SpeakerId::music_assistant(), RowState::Plain);
            s.situation.first_run = Some(FirstRunStep::One);
        }
        "pc-welcome-pair-only" => {
            s.speakers.retain(|r| r.id == id("bedroom"));
            row_state(&mut s, &id("bedroom"), RowState::PairWaiting { found: 1, of: 2 });
            s.search.phase = SearchPhase::NoneFound;
            s.situation.first_run = Some(FirstRunStep::One);
        }
        "pc-pair-only-no-speaker-chosen" => {
            s = named("pc-welcome-pair-only");
            s.situation.first_run = None;
            s.situation.standing.push(Standing::NoSpeakerChosen);
        }
        "pc-welcome-connecting" | "pc-welcome-confirm-switch" | "pc-welcome-volume-limit" => {
            s = named("pc-welcome-chime");
            if name.ends_with("connecting") {
                s.situation.picking = Some(Picking { by: SwitchBy::FirstRun, ..pick(k.clone()) });
                row_state(&mut s, &k, RowState::Connecting);
            } else if name.ends_with("confirm-switch") {
                s.situation.confirm_in_panel = Some(shown(Confirm::Busy { speaker: k, way: WayChoice::Native, who: None }));
            } else {
                s.situation.first_run = Some(FirstRunStep::Two { speaker: k, level: Some(35), limit: 35 });
            }
        }
        "pc-welcome-chime" => s.situation.first_run = Some(FirstRunStep::Two { speaker: k, level: Some(25), limit: 100 }),
        "kitchen-welcome-done" => {
            s.situation.first_run = Some(FirstRunStep::Three { speaker: k });
            s.situation.heard_at_welcome = true;
        }
        "kitchen-playing" => {
            s.situation.popups.popup = Some(shown(Popup::PlayingOn { speaker: k }));
        }
        "pc-den-needs-code" => {
            let den = id("den");
            add_speaker(&mut s, seen(den.clone(), "Den TV"));
            s.situation.note = Some(note(Cause::NeedsSecret { speaker: den, secret: super::state::Secret::Code }));
        }
        "pc-office-needs-password" => {
            speaker_mut(&mut s, &id("office")).needs_airplay_password = true;
            s.situation.pick_failed = Some(PickFailed { password_request: None, speaker: id("office"), why: PickWhy::WrongSecret(super::state::Secret::Password), by: SwitchBy::Switch, from: SwitchFrom::Window });
        }
        "kitchen-nothing-playing" => s.situation.doing = Doing::NothingPlaying,
        "kitchen-not-responding-trying" => {
            s.situation.amber = true;
            s.situation.doing = Doing::Trying;
            row_state(&mut s, &k, RowState::NotResponding);
            s.situation.note = Some(Note {
                ahead: Some(Ahead::Connecting),
                ..note(stopped())
            });
        }
        "pc-kitchen-stopped-responding" | "pc-kitchen-available-again" => {
            let available_again = name == "pc-kitchen-available-again";
            if !available_again {
                row_state(&mut s, &k, RowState::NotResponding);
            }
            s.situation.amber = !available_again;
            s.situation.note = Some(Note {
                available_again,
                ..note(stopped())
            });
        }
        "pc-connecting-to-kitchen" => {
            s.situation.picking = Some(pick(k.clone()));
            row_state(&mut s, &k, RowState::Connecting);
        }
        "pc-kitchen-didnt-respond" | "pc-long-name-didnt-respond" => {
            let target = if name == "pc-long-name-didnt-respond" {
                id("living")
            } else {
                k
            };
            row_state(&mut s, &target, RowState::NotResponding);
            s.situation.note = Some(note(Cause::DidntGetReady {
                speaker: target,
                why: PickWhy::NotResponding,
            }));
        }
        // A VPN or a firewall on this PC refused the connection.
        "pc-kitchen-blocked-here" => {
            row_state(&mut s, &k, RowState::BlockedHere);
            s.situation.note = Some(note(Cause::DidntGetReady {
                speaker: k,
                why: PickWhy::BlockedHere,
            }));
        }
        "kitchen-connecting" => {
            s.situation.doing = Doing::Connecting;
            row_state(&mut s, &k, RowState::Connecting);
        }
        "pc-headphones-connected" => {
            s.situation.disconnect_to_speakers = true;
            s.situation.pc_output = Some(s.outputs[1].id.clone());
            on_pc(&mut s);
            s.situation.note = Some(note(Cause::HeadphonesConnected {
                before: k,
                name: "Headphones".into(),
            }));
        }
        "pc-headphones-disconnected" => {
            s.outputs[1] = output("Display audio", OutputKind::Display);
            s.situation.note = Some(note(Cause::HeadphonesGone {
                before: k,
                name: "Headphones".into(),
            }));
        }
        "pc-kitchen-playing-something-else" => {
            row_state(&mut s, &k, RowState::PlayingElse);
            s.situation.note = Some(note(Cause::PlayingElse {
                speaker: k,
                who: None,
            }));
        }
        "office-playing" => on_speaker(&mut s, id("office")),
        "living-room-playing" => on_speaker(&mut s, id("living")),
        "kitchen-pairs" => {
            row_state(&mut s, &id("bedroom"), RowState::PairWaiting { found: 1, of: 2 });
            let mut den = seen(id("den"), "Den");
            den.kind = SpeakerKind::SonosPair;
            add_speaker(&mut s, den);
        }
        "kitchen-changing-way" => {
            s.situation.picking = Some(Picking {
                way: WayChoice::AirPlaySteady,
                by: SwitchBy::Way,
                ..pick(k)
            });
        }
        "kitchen-removing" => s.progress = Progress::Live { to_go_ms: -75 },
        "kitchen-least-delay" => {
            let w = &mut speaker_mut(&mut s, &k).ways[0];
            w.delay.change_ms = -(w.range.max_removed_ms as i32);
        }
        "airplay-recovery" | "airplay-silence" | "airplay-offer" | "airplay-floor" | "airplay-carried"
        | "airplay-failed" | "airplay-homepod" | "airplay-three-ways" | "airplay-upnp" | "pc-airplay-failed" => {
            let sp = speaker_mut(&mut s, &k);
            use crate::delay;
            let native = matches!(name, "airplay-three-ways" | "airplay-upnp");
            let (base, floor, max) = if name == "airplay-upnp" {
                (delay::SHORT_BASE_MS, delay::AIRPLAY_MIN_MS, delay::SHORT_MAX_MS)
            } else if native {
                (delay::SHORT_BASE_MS, delay::SONOS_RAOP_FLOOR_MS, delay::SHORT_MAX_MS)
            } else {
                (delay::HOMEPOD_BASE_MS, delay::HOMEPOD_MINI_FLOOR_MS, delay::HOMEPOD_MAX_MS)
            };
            let mut short = way(WayChoice::AirPlayShort, base);
            short.delay.floor_ms = floor;
            short.adjustment_floor_ms = floor;
            short.range = DelayRange { max_removed_ms: base - floor, max_added_ms: max - base };
            short.applies = Applies::Reconnect;
            if name == "airplay-floor" { short.delay.change_ms = -80; }
            if name == "airplay-offer" { short.offer = Some(CutOutOffer::Add { ms: 50 }); }
            if name == "airplay-carried" { short.delay.change_ms = 100; sp.carried_delay = true; }
            sp.realtime.back_to_buffered = name == "airplay-recovery";
            sp.realtime.failed = name.ends_with("-failed");
            let silent = name == "airplay-silence";
            if silent { sp.realtime.heard = Some(crate::airplay::record::Heard::Silent); }
            sp.way = if silent || sp.realtime.failed { WayChoice::AirPlaySteady } else { short.way };
            let mut steady = way(WayChoice::AirPlaySteady, delay::STEADY_BASE_MS);
            steady.applies = Applies::Fixed;
            if native {
                steady.delay.floor_ms = floor;
                steady.adjustment_floor_ms = floor;
                steady.range = DelayRange { max_removed_ms: delay::STEADY_BASE_MS - delay::STEADY_MIN_MS,
                    max_added_ms: delay::STEADY_MAX_MS - delay::STEADY_BASE_MS };
                steady.applies = Applies::Reconnect;
            }
            sp.ways = vec![short, steady];
            sp.kind = SpeakerKind::HomePod;
            if name == "airplay-homepod" { sp.name = "HomePod".into(); }
            if native {
                sp.kind = if name == "airplay-upnp" { SpeakerKind::Other { maker: None } } else { SpeakerKind::Sonos };
                let mut native = way(WayChoice::Native, delay::UPNP_OWN_MS);
                native.delay.change_ms = -50;
                native.range = DelayRange { max_removed_ms: delay::UPNP_REMOVE_MAX_MS, max_added_ms: delay::UPNP_ADD_MAX_MS };
                sp.ways.insert(0, native);
            }
            let selected = sp.way;
            s.situation.speakers.iter_mut().find(|r| r.id == k).unwrap().way = selected;
            if name == "pc-airplay-failed" {
                s.situation.note = Some(Note { cause: Cause::WayFailed { speaker: k, why: PickWhy::RealtimeFailed },
                    at: Some(LocalTime::new(8, 2)), ahead: None, available_again: false });
            }
        }
        "kitchen-fixed-way" => {
            let sp = speaker_mut(&mut s, &k);
            sp.way = WayChoice::AirPlaySteady;
            sp.ways[1].applies = Applies::Fixed;
            s.situation
                .speakers
                .iter_mut()
                .find(|r| r.id == k)
                .unwrap()
                .way = WayChoice::AirPlaySteady;
        }
        "homepod-steady-only" => {
            let id = id("homepod");
            let mut sp = seen(id.clone(), "HomePod");
            sp.kind = SpeakerKind::HomePod;
            sp.way = WayChoice::AirPlaySteady;
            sp.ways = vec![WaySeen {
                applies: Applies::Fixed,
                ..way(sp.way, 2000)
            }];
            add_speaker(&mut s, sp);
            on_speaker(&mut s, id);
        }
        "kitchen-change-stops-sound" => {
            speaker_mut(&mut s, &k).ways[0].applies = Applies::Reconnect
        }
        "kitchen-away" | "kitchen-away-blocked-here" => {
            let (why, row) = if name == "kitchen-away" { (Away::NotResponding, RowState::NotResponding) } else { (Away::BlockedHere, RowState::BlockedHere) };
            s.situation.away = Some(why);
            s.situation.doing = Doing::NothingPlaying;
            row_state(&mut s, &k, row);
            s.situation.note = Some(Note {
                ahead: Some(Ahead::WhenSoundStarts),
                ..note(Cause::NotRespondingAtStart {
                    speaker: k,
                    why,
                })
            });
        }
        "kitchen-except-an-app" => s.situation.standing.push(Standing::AppElsewhere {
            app: "Chrome".into(),
            output: s.outputs[0].id.clone(),
        }),
        "kitchen-cant-read-sound" => {
            s.situation.standing.push(Standing::CantReadSound { speaker: k.clone() });
            s.situation.amber = true;
        }
        "kitchen-only-chosen-apps" => {
            s.situation.only_some_apps = true;
            s.situation.doing = Doing::NothingPlaying;
            s.situation
                .standing
                .push(Standing::OnlySomeApps { none_playing: true, apps: vec![] });
        }
        "kitchen-muted" => s.volume.place.as_mut().unwrap().muted = true,
        "kitchen-full-volume" => s.volume.place = Some(Level::at(100)),
        "kitchen-volume-zero" => s.volume.place = Some(Level::at(0)),
        "kitchen-volume-limit" => {
            s.volume.place = Some(Level {
                value: 60,
                limit: Some(60),
                muted: false,
            })
        }
        "question" => {
            on_pc(&mut s);
            row_state(&mut s, &k, RowState::PlayingElse);
            s.situation.confirm_in_panel = Some(shown(Confirm::Busy {
                speaker: k,
                way: WayChoice::Native,
                who: None,
            }));
        }
        "repair-needed" | "repair-unavailable" | "restart-needed" | "repair-running" | "repair-not-approved"
        | "repair-files-changed" | "repair-no-record"
        | "output-turned-off" | "output-turned-off-refused" | "pc-welcome-repair" | "pc-welcome-output-turned-off" => {
            s.repair = match name {
                "repair-unavailable" => RepairNow::Unavailable,
                "restart-needed" => RepairNow::DidntWork,
                "repair-running" => RepairNow::Running,
                "repair-files-changed" => RepairNow::FilesChanged,
                "repair-no-record" => RepairNow::NoRecord,
                "repair-not-approved" => RepairNow::NotApproved,
                "output-turned-off" | "pc-welcome-output-turned-off" => RepairNow::TurnedOff,
                "output-turned-off-refused" => RepairNow::TurnOnFailed,
                _ => RepairNow::NotAsked,
            };
            on_pc(&mut s);
            if name.starts_with("pc-welcome-") { s.situation.first_run = Some(FirstRunStep::One); }
            s.situation.standing.push(Standing::OutputMissing);
            for r in &mut s.situation.speakers {
                r.state = RowState::RepairFirst;
            }
        }
        "repair-worked" => {
            on_pc(&mut s);
            s.repair = RepairNow::Worked;
        }
        "pc-outputs-open" => {
            s.outputs.push(output(
                "Digital Audio (High Definition Audio Device on DisplayPort)",
                OutputKind::Display,
            ));
        }
        "pc-no-output" => {
            s.outputs.clear();
            s.situation.pc_output = None;
            on_pc(&mut s);
            s.situation.doing = Doing::NothingToPlayOn;
        }
        "pc-output-wont-play" => {
            on_pc(&mut s);
            s.situation.doing = Doing::OutputWontPlay;
        }
        "twelve-speakers" | "first-speakers" | "many-speakers" | "many-speakers-far" | "many-speakers-notice"
        | "six-speakers" | "six-speakers-on-office" | "twelve-speakers-on-office" | "thirty-speakers"
        | "thirty-speakers-notice" | "thirty-speakers-on-room-15" | "thirty-speakers-on-room-15-notice"
        | "thirty-speakers-connecting-kitchen" | "thirty-speakers-on-kitchen"
        | "thirty-speakers-connecting-room-7" | "thirty-speakers-on-room-7" => {
            let (count, used) = match name {
                "first-speakers" => (6, 0),
                n if n.starts_with("six-") => (6, 6),
                n if n.starts_with("twelve-") => (12, 7),
                n if n.starts_with("thirty-") => (30, 14),
                _ => (14, 14),
            };
            on_pc(&mut s);
            // These speaker-list layouts have one local output. The far
            // opening also exercises a scroll past shorter output rows.
            if name != "many-speakers-far" { s.outputs.truncate(1); }
            for index in s.speakers.len()..count {
                let room = format!("Room {}", index + 1);
                add_speaker(&mut s, seen(id(&room), &room));
            }
            for (i, sp) in s.speakers.iter_mut().enumerate() {
                sp.used_here = i < used;
            }
            if used == 0 {
                // Nothing used from this PC yet: nothing remembered either.
                row_state(&mut s, &id("garage"), RowState::Plain);
            }
            let connecting = |s: &mut Scene, to: SpeakerId| {
                s.situation.picking = Some(pick(to.clone()));
                row_state(s, &to, RowState::Connecting);
            };
            match name {
                // The place far down the list.
                "many-speakers-far" => on_speaker(&mut s, id("Room 12")),
                "many-speakers-notice" | "thirty-speakers-notice" => s.notices.update = Some(offer(false)),
                "six-speakers-on-office" | "twelve-speakers-on-office" => on_speaker(&mut s, id("office")),
                "thirty-speakers-on-room-15" => on_speaker(&mut s, id("Room 15")),
                "thirty-speakers-on-room-15-notice" => {
                    on_speaker(&mut s, id("Room 15"));
                    s.notices.update = Some(offer(false));
                }
                // A click on a row, and that speaker once it plays.
                "thirty-speakers-connecting-kitchen" => connecting(&mut s, k.clone()),
                "thirty-speakers-on-kitchen" => on_speaker(&mut s, k.clone()),
                "thirty-speakers-connecting-room-7" => connecting(&mut s, id("Room 7")),
                "thirty-speakers-on-room-7" => on_speaker(&mut s, id("Room 7")),
                _ => {}
            }
        }
        "listening-playing" | "listening-playing-unknown" | "listening-blocked" | "listening-others-blocked" | "listening-refused" | "listening-allowed" | "listening-any" | "listening-unknown" | "listening-part-unnamed" | "listening-unknown-v4" => {
            let address = if name == "listening-unknown" { "fe80::1234:abcd:5678:90ab%12" } else if name == "listening-unknown-v4" { "192.168.1.34" } else { "192.168.1.51" };
            s.notices.listening = Some(super::facts::ListeningNotice {
                reading: name.starts_with("listening-playing"),
                speaker: k, session: 3, address: address.parse().unwrap(),
                part_of: !name.starts_with("listening-unknown"),
                name: (!name.starts_with("listening-unknown") && name != "listening-part-unnamed" && name != "listening-playing-unknown").then(|| "Kitchen Sub".into()),
                temporary: name == "listening-unknown", state: {
                    use super::facts::ListeningState::*;
                    match name { "listening-any" => AllAllowed, "listening-allowed" => Allowed,
                        "listening-playing" | "listening-playing-unknown" => Playing, "listening-blocked" => Blocked,
                        "listening-others-blocked" => OthersBlocked, _ => Refused }
                },
                more: usize::from(name == "listening-refused") * 2, ambiguous: false,
            });
        }
        "companion-request-popup" => {
            let popup = Popup::OtherDevicePlaying { reading: false, speaker: k, name: Some("Desk radio".into()), address: "192.0.2.7".parse().unwrap() };
            s.situation.popups.popup = Some(shown(popup));
        }
        "notice-quiet-popup" => {
            on_pc(&mut s);
            s.situation.popups.missed = Some(MissedPopup { what: Popup::PlayingOn { speaker: k.clone() },
                at: LocalTime::new(14, 5), place: Some(k), only_some_apps: false });
        }
        "notice-update" => s.notices.update = Some(offer(false)),
        "notice-update-here" => s.notices.update = Some(offer(true)),
        "notice-updated" => s.notices.updated_to = Some("0.2.1".into()),
        "notice-donation" => {
            row_state(&mut s, &id("garage"), RowState::Plain);
            s.notices.donation_due = true;
        }
        "notice-settings-save" | "notice-settings-refused" | "notice-settings-disk-full" => {
            use crate::user_config::{FailKind, SaveProblem};
            let kind = match name {
                "notice-settings-refused" => FailKind::Refused,
                "notice-settings-disk-full" => FailKind::DiskFull,
                _ => FailKind::Other,
            };
            s.notices.settings_save = Some(SaveProblem::Failed { why: String::new(), kind }.panel_notice(s.lang));
        }
        "notice-settings-load" | "notice-settings-kept-file" => {
            let kept = name == "notice-settings-kept-file";
            let n = crate::user_config::LoadNotice {
                reset_kept_as: kept.then(|| "config.json.original".into()),
                reset: vec![vec!["speaker_settings".into(), "kitchen".into(), "delay_change_ms".into()],
                            vec!["speaker_settings".into(), "office".into(), "show_as".into()]],
                ..Default::default()
            };
            s.notices.settings_load = n.panel_text(s.lang, &|id| Some(s.speaker_name(&SpeakerId::new(id)))).map(|text| super::facts::SettingsNotice { text, open: kept.then_some(super::Open::ShowSettingsCopy) });
        }
        "notice-not-looking" => {
            on_pc(&mut s);
            s.speakers.clear();
            s.situation.speakers.clear();
            s.search.phase = SearchPhase::NoneFound;
            s.notices.adapter_off = Some("Wi-Fi".into());
        }
        // Speakers listed all the same (added by address, say).
        "notice-not-looking-listed" => {
            on_pc(&mut s);
            s.notices.adapter_off = Some("Wi-Fi".into());
        }
        "notice-with-problem" => {
            s = named("pc-kitchen-stopped-responding");
            s.notices.update = Some(offer(false));
        }
        "looking" | "none-found" => {
            on_pc(&mut s);
            s.speakers.clear();
            s.situation.speakers.clear();
            s.search.phase = if name == "looking" {
                SearchPhase::Looking
            } else {
                SearchPhase::NoneFound
            };
        }
        "music-assistant-playing" => {
            let ma = SpeakerId::music_assistant();
            // As the app lists it: Music Assistant sets its own delay.
            let row = SpeakerSeen { kind: SpeakerKind::Sendspin, ways: Vec::new(), ..seen(ma.clone(), "Music Assistant") };
            add_speaker(&mut s, row);
            on_speaker(&mut s, ma);
        }
        "pc-music-assistant-not-connected" | "music-assistant-not-connected" => {
            let ma = SpeakerId::music_assistant();
            let row = SpeakerSeen { kind: SpeakerKind::Sendspin, ways: Vec::new(), ..seen(ma.clone(), "Music Assistant") };
            add_speaker(&mut s, row);
            // No server is connected: no chime can play there.
            let now = s.situation.speakers.last_mut().unwrap();
            now.can_chime = false;
            now.state = RowState::NotFound;
            if name == "music-assistant-not-connected" {
                // It is the place all the same: sound that plays isn't
                // heard until its server connects.
                on_speaker(&mut s, ma);
                s.situation.standing.push(Standing::MusicAssistantNotConnected);
            }
        }
        "pc-music-assistant-moved" => {
            // Its server left while it played: the sound went on from this
            // PC.
            let ma = SpeakerId::music_assistant();
            let row = SpeakerSeen { kind: SpeakerKind::Sendspin, ways: Vec::new(), ..seen(ma.clone(), "Music Assistant") };
            add_speaker(&mut s, row);
            let now = s.situation.speakers.last_mut().unwrap();
            now.can_chime = false;
            now.state = RowState::NotFound;
            s.situation.amber = true;
            s.situation.note = Some(note(Cause::StoppedResponding { speaker: ma, vpn: None }));
        }
        "twins" => {
            speaker_mut(&mut s, &k).address = Some("192.168.1.7".into());
            let mut twin = seen(id("second"), "Kitchen");
            twin.address = Some("192.168.1.8".into());
            add_speaker(&mut s, twin);
        }
        "long-names" => {
            on_pc(&mut s);
            // Two outputs with one name go by Windows' full names.
            s.outputs[0].friendly = "Speakers (Realtek High Definition Audio)".into();
            s.outputs[1].friendly = "Speakers (USB High Definition Audio Device)".into();
            s.outputs[1].name = "Speakers".into();
            s.outputs[1].kind = OutputKind::Speakers;
            for (sp, name) in s.speakers.iter_mut().zip([
                "Bedroom HomePod Stereo Pair by the Window",
                "Living Room + Dining Room + Kitchen",
                "客厅里的索诺斯音箱和餐厅的音箱",
                "Living Room + Dining Room + Upstairs Landing",
                "Office Speakers at the End of the Hall",
            ]) {
                sp.name = name.into();
            }
        }
        _ => panic!("unknown panel sample {name}"),
    }
    // The moments that raise a pop-up by the clock: a speaker becoming
    // available again and headphones being connected raise none.
    if matches!(name, "pc-airplay-failed" | "pc-kitchen-stopped-responding" | "pc-headphones-disconnected" | "pc-kitchen-didnt-respond" | "pc-kitchen-blocked-here" | "pc-long-name-didnt-respond" | "pc-music-assistant-moved") {
        s.situation.popups.popup = s.situation.note.clone().map(|n| shown(Popup::Note(n)));
    }
    s.situation.input_active = s.situation.place_speaker().is_some() && matches!(s.situation.doing, Doing::Playing | Doing::Trying | Doing::Connecting);
    if name == "question" {
        s.situation.popups.confirmation = s.situation.confirm_in_panel.clone();
    }
    s
}

fn apps(name: &str) -> Scene {
    let mut s = match name {
        "apps-first-pick" => named("pc-welcome-pick"),
        "apps-first-hear" => named("pc-welcome-chime"),
        "apps-first-done" => named("kitchen-welcome-done"),
        "apps-first-pick-no-chime" | "apps-first-switch-no-chime" | "apps-first-done-no-chime" => {
            let mut s = pc();
            let desk = id("desk");
            s.speakers[0] = seen(desk.clone(), "Desk");
            s.speakers[0].kind = SpeakerKind::Sendspin;
            s.situation.speakers[0].id = desk.clone();
            s.situation.speakers[0].can_chime = false;
            s.situation.first_run = Some(match name {
                "apps-first-pick-no-chime" => FirstRunStep::One,
                "apps-first-switch-no-chime" => FirstRunStep::Two { speaker: desk, level: None, limit: 100 },
                _ => {
                    on_speaker(&mut s, desk.clone());
                    FirstRunStep::Three { speaker: desk }
                }
            });
            s
        }
        "apps-panel-playing" => home(),
        "apps-move-soon" => named("kitchen-not-responding-trying"),
        "apps-when-starting" => named("kitchen-away"),
        "apps-moved" => named("pc-kitchen-stopped-responding"),
        "apps-connecting" => named("pc-connecting-to-kitchen"),
        _ => panic!("unknown apps sample {name}"),
    };
    s.situation.only_some_apps = true;
    s.apps_on_ours = Some(vec!["Music".into()]);
    if s.situation.place_speaker().is_some() {
        s.situation.standing.push(Standing::OnlySomeApps {
            none_playing: s.situation.doing == Doing::NothingPlaying,
            apps: if name == "apps-panel-playing" { vec!["Music".into()] } else { vec![] },
        });
    }
    s
}

// Preview scenes need literal names and non-capturing draw functions.
macro_rules! with_sample_names {
    (apps_first_run, $f:ident) => {
        $f!("apps-first-pick", "apps-first-hear", "apps-first-done",
            "apps-first-pick-no-chime", "apps-first-switch-no-chime", "apps-first-done-no-chime")
    };
    (apps_panel, $f:ident) => {
        $f!("apps-panel-playing", "apps-move-soon", "apps-when-starting", "apps-moved", "apps-connecting")
    };
    ($f:ident) => {
        $f!(
            "kitchen-playing",
            "kitchen-nothing-playing",
            "kitchen-not-responding-trying",
            "pc-kitchen-stopped-responding",
            "pc-kitchen-available-again",
            "pc-plain",
            "pc-unsupported-airplay",
            "pc-sound-on-headphones",
            "kitchen-muted-except-chrome",
            "kitchen-no-pc-output",
            "pc-no-output-after-retry",
            "kitchen-retrying-no-output",
            "pc-connecting-no-output",
            "companion-request-popup",
            "pc-welcome-pick",
            "pc-welcome-no-speaker-chosen",
            "pc-welcome-no-speaker-before-switch",
            "updated-from-earlier",
            "pc-welcome-busy",
            "pc-welcome-looking",
            "pc-welcome-none-found",
            "pc-welcome-chime",
            "kitchen-welcome-done",
            "pc-den-needs-code",
            "pc-office-needs-password",
            "pc-connecting-to-kitchen",
            "pc-kitchen-didnt-respond",
            "pc-kitchen-blocked-here",
            "kitchen-connecting",
            "pc-headphones-connected",
            "pc-headphones-disconnected",
            "pc-kitchen-playing-something-else",
            "pc-long-name-didnt-respond",
            "office-playing",
            "living-room-playing",
            "kitchen-pairs",
            "kitchen-changing-way",
            "kitchen-removing",
            "kitchen-least-delay",
            "kitchen-fixed-way",
            "homepod-steady-only",
            "airplay-recovery",
            "airplay-silence",
            "airplay-offer",
            "airplay-floor",
            "airplay-carried",
            "airplay-failed",
            "airplay-three-ways",
            "airplay-upnp",
            "airplay-homepod",
            "pc-airplay-failed",
            "kitchen-change-stops-sound",
            "kitchen-away",
            "kitchen-away-blocked-here",
            "kitchen-except-an-app",
            "kitchen-cant-read-sound",
            "kitchen-only-chosen-apps",
            "kitchen-muted",
            "kitchen-full-volume",
            "kitchen-volume-zero",
            "kitchen-volume-limit",
            "question",
            "repair-needed",
            "repair-unavailable",
            "repair-running",
            "repair-not-approved",
            "repair-files-changed",
            "repair-no-record",
            "output-turned-off",
            "output-turned-off-refused",
            "restart-needed",
            "repair-worked",
            "pc-outputs-open",
            "pc-no-output",
            "pc-output-wont-play",
            "twelve-speakers",
            "first-speakers",
            "many-speakers",
            "many-speakers-far",
            "many-speakers-notice",
            "six-speakers",
            "six-speakers-on-office",
            "twelve-speakers-on-office",
            "thirty-speakers",
            "thirty-speakers-notice",
            "thirty-speakers-on-room-15",
            "thirty-speakers-on-room-15-notice",
            "thirty-speakers-connecting-kitchen",
            "thirty-speakers-on-kitchen",
            "thirty-speakers-connecting-room-7",
            "thirty-speakers-on-room-7",
            "listening-playing", "listening-playing-unknown", "listening-blocked", "listening-others-blocked", "listening-refused", "listening-allowed", "listening-any", "listening-unknown", "listening-part-unnamed", "listening-unknown-v4",
            "notice-quiet-popup", "notice-update",
            "notice-update-here",
            "notice-updated",
            "notice-donation",
            "notice-settings-save",
            "notice-settings-load", "notice-settings-kept-file", "notice-settings-refused", "notice-settings-disk-full",
            "notice-not-looking",
            "notice-not-looking-listed",
            "notice-with-problem",
            "looking",
            "none-found",
            "music-assistant-playing",
            "music-assistant-not-connected",
            "pc-music-assistant-not-connected",
            "pc-music-assistant-moved",
            "twins",
            "long-names"
        )
    };
}
pub(crate) use with_sample_names;

/// Every sample, in gallery order.
pub fn all() -> Vec<Sample> {
    macro_rules! collect {
        ($($name:literal),* $(,)?) => { vec![$( Sample { name: $name, scene: named($name) } ),*] }
    }
    let mut samples = with_sample_names!(collect);
    samples.extend(with_sample_names!(apps_first_run, collect));
    samples.extend(with_sample_names!(apps_panel, collect));
    samples
}
