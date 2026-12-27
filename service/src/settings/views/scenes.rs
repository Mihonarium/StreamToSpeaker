//! Pictures of the panel's views on the scripted app: every view in the
//! states that matter, framed as the panel frames them.

use std::sync::Arc;

use egui::{Id, Margin, Ui};

use crate::model::port::Port;
use crate::model::fake::ScriptedEngine;
use crate::model::Snapshot;
use crate::model::text::LocalTime;
use crate::shell::page::{show_view, ViewState};
use crate::shell::ViewContent;
use crate::ui::preview::{Scene, Stage};
use crate::ui::theme::Theme;

use super::*;
use crate::settings::port::*;
use crate::settings::scripted::{Names, ScriptedSettings, State};

const MARGIN: f32 = 20.0;
const WIDTH: f32 = crate::surface::panel::WIDTH;

/// Every scene of the views.
pub fn scenes() -> Vec<Scene> {
    let s = |name, h: f32, draw| Scene { name, size: [WIDTH + 2.0 * MARGIN, h], draw };
    vec![
        s("delay-check-before", 0.0, |ui, _| draw_delay_check(ui, "before")),
        s("delay-check-approach", 0.0, |ui, _| draw_delay_check(ui, "approach")),
        s("delay-check-result", 0.0, |ui, _| draw_delay_check(ui, "result")),
        s("delay-check-high-tick", 0.0, |ui, _| draw_delay_check(ui, "high-tick")),
        s("delay-check-no-ticks", 0.0, |ui, _| draw_delay_check(ui, "no-ticks")),
        s("view-speaker-airplay-fixed", 0.0, |ui, _| speaker_view(ui, "airplay-fixed", "kitchen-fixed-way", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-recovery", 0.0, |ui, _| speaker_view(ui, "airplay-recovery", "airplay-recovery", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-silence", 0.0, |ui, _| speaker_view(ui, "airplay-silence", "airplay-silence", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-offer", 0.0, |ui, _| speaker_view(ui, "airplay-offer", "airplay-offer", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-floor", 0.0, |ui, _| speaker_view(ui, "airplay-floor", "airplay-floor", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-carried", 0.0, |ui, _| speaker_view(ui, "airplay-carried", "airplay-carried", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-failed", 0.0, |ui, _| speaker_view(ui, "airplay-failed", "airplay-failed", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-three-ways", 0.0, |ui, _| speaker_view(ui, "airplay-three-ways", "airplay-three-ways", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-upnp", 0.0, |ui, _| speaker_view(ui, "airplay-upnp", "airplay-upnp", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-homepod", 0.0, |ui, _| speaker_view(ui, "airplay-homepod", "airplay-homepod", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-speaker-airplay-exact-floor", 0.0, |ui, _| speaker_view(ui, "airplay-exact-floor", "airplay-floor", Names::Usual, "kitchen", |_| (), |v| v)),
        s("view-help-airplay-realtime", 0.0, |ui, _| cant_hear(ui, "airplay-unconfirmed", "airplay-recovery", |s| {
            s.playback.on_short = true;
            s.playback.taking = Some(Taking::CantTell);
        })),
        Scene { name: "dialog-reset-speaker", size: [420.0, 260.0], draw: |ui, _| confirm(ui, false) },
        Scene { name: "dialog-remove-speaker", size: [420.0, 260.0], draw: |ui, _| confirm(ui, true) },
        s("view-speaker-name-changed", 0.0, |ui, _| {
            let mut v = SpeakerOptions::new(port(Names::Usual, |_| ()), "kitchen");
            v.renamed_at = Some(ui.input(|i| i.time));
            frame(ui, "rename", &mut v, &snap("notice-settings-disk-full"));
        }),
        s("view-speaker-sonos-playing", 0.0, speaker_kitchen),
        s("view-speaker-office", 1220.0, speaker_office),
        s("view-speaker-office-sonos", 1220.0, speaker_office_short),
        s("view-speaker-needs-code", 1080.0, speaker_needs_code),
        s("view-speaker-credentials", 0.0, |ui, _| speaker_view(ui, "saved-credentials", "kitchen-playing", Names::Usual, "kitchen", |s| {
            let p = s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap();
            p.saved_password = true;
            p.saved_pairing = true;
        }, |view| view)),
        s("view-speaker-password-removal-unsaved", 0.0, |ui, _| speaker_view(ui, "password-removal-unsaved", "kitchen-playing", Names::Usual, "kitchen", |s| {
            s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap().password_removal_unsaved = true;
        }, |view| view)),
        s("view-speaker-needs-password", 1220.0, speaker_needs_password),
        s("view-speaker-not-found", 1120.0, speaker_garage),
        s("view-speaker-homepod-pair", 1220.0, speaker_bedroom),
        s("view-speaker-pair-searching", 0.0, |ui, _| {
            let mut scene = crate::model::samples::named("kitchen-pairs");
            scene.search.searching = true;
            let snap = crate::model::view::view(scene, None, false, 1);
            let mut page = SpeakerOptions::new(port(Names::Usual, |_| ()), "bedroom");
            frame(ui, "pair-searching", &mut page, &snap);
        }),
        s("view-speaker-pair-waiting", 1100.0, speaker_bedroom_waiting),
        s("view-speaker-sonos-group", 1260.0, speaker_living),
        s("view-speaker-fixed-delay", 1180.0, speaker_den),
        s("view-speaker-sendspin", 1100.0, speaker_desk),
        s("view-speaker-all-bands", 0.0, speaker_bands),
        s("view-speaker-details", 1500.0, speaker_details),
        s("view-speaker-zero-limit", 0.0, |ui, _| speaker_view(ui, "volume-limit", "kitchen-playing", Names::Usual, "kitchen",
            |s| s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap().volume_limit = Some(0), |v| v.at_volume_limit())),
        Scene { name: "dialog-remove-selected-speaker", size: [420.0, 260.0], draw: |ui, _| {
            use crate::shell::WindowContent;
            let mut dialog = super::speaker::ConfirmSettings { port: port(Names::Usual, |_| ()), id: crate::model::SpeakerId::new("kitchen"), name: "Kitchen".into(), remove: true, focus_cancel: true };
            dialog.show(ui.ctx(), &snap("kitchen-playing"), &mut |_| ());
        } },
        s("view-speaker-amount", 0.0, speaker_exact_delay),
        s("view-speaker-busy-chime", 1510.0, speaker_busy),
        s("view-speaker-shared-name", 0.0, |ui, _| {
            let mut v = SpeakerOptions::new(port(Names::Usual, |_| ()), "kitchen");
            frame(ui, "speaker-shared-name", &mut v, &snap("twins"));
        }),
        s("view-speaker-long-name", 0.0, speaker_long),
        s("view-speaker-chinese-name", 0.0, speaker_chinese),
        s("view-settings-all-off", 0.0, settings_start),
        s("view-settings-advanced", 0.0, |ui, _| advanced(ui, AdvancedScene::Defaults)),
        s("view-settings-advanced-changed", 0.0, |ui, _| advanced(ui, AdvancedScene::Changed)),
        s("view-settings-advanced-reset", 0.0, |ui, _| advanced(ui, AdvancedScene::Reset)),
        s("view-settings-advanced-earlier", 0.0, |ui, _| advanced(ui, AdvancedScene::Earlier)),
        s("view-settings-all-on", 0.0, settings_open),
        s("view-settings-phone-link-moved", 0.0, |ui, _| settings_view(ui, "settings-phone-link-moved", |s| {
            let phone = s.privacy.phone.as_mut().unwrap();
            phone.moved = Some(crate::model::text::t!(crate::model::Lang::English, SetLinkMoved, old = 5900, new = 5901));
        })),
        s("view-settings-other-permissions", 0.0, |ui, _| settings_view(ui, "other-permissions", |s| {
            s.privacy.refused = None;
            s.privacy.api.as_mut().unwrap().off_unsaved = true;
            s.privacy.speaker_addresses.push("192.168.1.51".parse().unwrap());
            for (speaker, name, address) in [("kitchen", "Sub", "192.168.1.51"), ("kitchen", "Radio", "192.168.1.80"), ("den", "Radio", "192.168.1.80")] {
                s.privacy.permissions.push(ListeningPermission { speaker: speaker.into(), speaker_name: if speaker == "den" { "Den" } else { "Kitchen" }.into(),
                    device: Allowed { name: Some(name.into()), address: address.into() }, scope: ListeningScope::Remembered, unsaved: false });
            }
        })),
        s("view-settings-listening", 0.0, |ui, _| settings_view(ui, "settings-listening", |s| {
            s.general.shortcuts.as_mut().unwrap().on = false;
            s.privacy.phone.as_mut().unwrap().on = false;
            s.privacy.mode = crate::user_config::ListeningMode::TellMe;
            s.privacy.refused = None;
            s.privacy.blocked.push(Allowed { name: Some("Office".into()), address: "192.168.1.81".into() });
            s.privacy.permissions.push(ListeningPermission { speaker: String::new(), speaker_name: String::new(),
                device: Allowed { name: Some("Desk radio".into()), address: "192.168.1.80".into() }, scope: ListeningScope::UntilClose, unsaved: false });
        })),
        s("view-speaker-listening", 0.0, |ui, _| speaker_view(ui, "speaker-listening", "kitchen-playing", Names::Usual, "kitchen", |s| {
            s.privacy.mode = crate::user_config::ListeningMode::TellMe;
            s.privacy.refused = None;
            s.privacy.notices = crate::model::samples::named("listening-playing").notices.listening.into_iter().collect();
        }, |v| v)),
        s("view-speaker-refused", 0.0, speaker_kitchen),
        s("view-speaker-allowed", 1600.0, speaker_allowed),
        s("view-settings-update-offered", 1150.0, settings_update),
        s("view-settings-update-ready", 1080.0, |ui, _| settings_view(ui, "settings-update-ready", |s| {
            starting(s);
            s.about.updates.installs_here = true;
            s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
        })),
        s("view-settings-shortcut-taken", 1080.0, settings_taken),
        s("apps-settings", 0.0, apps_settings),
        s("apps-settings-rejected-keys", 0.0, apps_rejected_keys),
        s("apps-settings-shift", 0.0, apps_shift),
        s("apps-speaker-delay-key", 0.0, apps_speaker_delay_key),
        s("apps-settings-screen-reader", 0.0, apps_screen_reader),
        s("view-welcome-unsupported", 0.0, |ui, _| {
            use crate::model::situation::FirstRunStep;
            let mut page = super::first_run::FirstRunPage::new(FirstRunStep::One);
            frame(ui, "welcome-unsupported", &mut page, &snap("pc-unsupported-airplay"));
        }),
        s("view-missing-unsupported", 0.0, |ui, _| {
            let mut v = MissingView::new(port(Names::Usual, |_| ())).for_target(Some(crate::model::samples::kitchen()));
            frame(ui, "missing-unsupported", &mut v, &snap("pc-unsupported-airplay"));
        }),
        s("view-speaker-unsupported", 0.0, |ui, _| speaker_view(ui, "unsupported", "pc-unsupported-airplay", Names::Usual, "kitchen", |s| {
            let mut receiver = s.pages.iter().find(|p| p.row.id == "den").unwrap().clone();
            s.privacy.refused = None;
            receiver.row.id = "kitchen".into();
            receiver.row.presence = Presence::CantPlay;
            *s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap() = receiver;
        }, |v| v)),
        s("view-help-unsupported", 0.0, |ui, _| {
            let mut v = CantHearView::for_speaker(port(Names::Usual, |_| ()), Some(crate::model::samples::kitchen()));
            frame(ui, "help-unsupported", &mut v, &snap("pc-unsupported-airplay"));
        }),
        s("view-help-realtime-not-reached", 0.0, |ui, _| cant_hear(ui, "realtime-not-reached", "airplay-recovery", |s| {
            s.playback.taking = Some(Taking::CantTell);
            s.playback.on_short = true;
            s.playback.not_reached = true;
            s.playback.public_network = Some("HomeNet".into());
        })),
        s("view-music-assistant-failed", 0.0, |ui, _| ma(ui, "ma-failed", ma_failed)),
        s("view-settings-music-assistant-failed", 0.0, |ui, _| settings_view(ui, "settings-ma-failed", ma_failed)),
        s("view-missing", 0.0, missing_start),
        s("view-missing-disconnected", 0.0, missing_disconnected),
        s("view-missing-searching", 0.0, missing_searching),
        s("view-missing-found", 0.0, missing_found),
        s("view-missing-two-ways", 0.0, missing_two_ways),
        s("view-missing-nothing", 0.0, missing_nothing),
        s("view-missing-by-hand", 0.0, missing_by_hand),
        s("view-missing-hidden", 0.0, missing_hidden),
        s("view-missing-pair-waiting", 0.0, |ui, _| missing_list(ui, "kitchen-pairs")),
        s("view-missing-only-pair", 0.0, |ui, _| missing_list(ui, "pc-welcome-pair-only")),
        s("view-missing-empty-list", 0.0, |ui, _| missing_list(ui, "pc-welcome-none-found")),
        s("view-missing-search-failed", 0.0, check),
        s("view-missing-public", 0.0, check_public),
        s("view-welcome-help-connecting", 0.0, |ui, _| welcome_retry(ui, "pc-welcome-connecting")),
        s("view-welcome-help-confirm-switch", 0.0, |ui, _| welcome_retry(ui, "pc-welcome-confirm-switch")),
        s("view-welcome-chime-limit", 0.0, |ui, _| welcome_retry(ui, "pc-welcome-volume-limit")),
        s("view-welcome-didnt-hear", 0.0, |ui, _| welcome_check(ui, ChimeCheck::Unknown)),
        s("view-cant-hear-welcome-retry-busy", 0.0, |ui, _| welcome_retry(ui, "pc-welcome-retry-busy")),
        s("view-cant-hear-welcome-retry-failed", 0.0, |ui, _| welcome_retry(ui, "pc-welcome-retry-failed")),
        s("view-cant-hear-welcome-waiting", 0.0, |ui, _| welcome_check(ui, ChimeCheck::Waiting)),
        s("view-cant-hear-welcome-requested", 0.0, |ui, _| welcome_check(ui, ChimeCheck::Requested)),
        s("view-cant-hear-welcome-reached", 0.0, |ui, _| welcome_check(ui, ChimeCheck::Reached)),
        s("view-cant-hear-welcome-not-fetched-public", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotFetched(Some(("HomeNet".into(), false))))),
        s("view-cant-hear-welcome-not-fetched-near", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotFetched(Some(("HomeNet".into(), true))))),
        s("view-cant-hear-welcome-not-fetched-firewall", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotFetched(None))),
        s("view-cant-hear-welcome-not-reached-public", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotReached(Some(("HomeNet".into(), false))))),
        s("view-cant-hear-welcome-not-reached-near", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotReached(Some(("HomeNet".into(), true))))),
        s("view-cant-hear-welcome-not-reached-firewall", 0.0, |ui, _| welcome_check(ui, ChimeCheck::NotReached(None))),
        s("view-cant-hear-pc-elsewhere", 0.0, |ui, _| cant_hear(ui, "pc-elsewhere", "pc-sound-on-headphones", |s| s.playback.speaker = None)),
        s("view-cant-hear-companion", 0.0, |ui, _| cant_hear(ui, "companion", "kitchen-playing", |s| {
            s.playback.taking = Some(Taking::OtherReader("Desk radio".into()));
            s.playback.volume = None;
        })),
        s("view-cant-hear-zero-limit", 0.0, |ui, _| {
            let mut scene = crate::model::samples::named("kitchen-playing");
            scene.volume.place = Some(crate::model::facts::Level { value: 0, muted: false, limit: Some(0) });
            let mut v = CantHearView::new(port(Names::Usual, |s| s.playback.volume = Some(Err(Volume::Zero))));
            frame(ui, "zero-limit", &mut v, &crate::model::view::view(scene, None, false, 1));
        }),
        s("view-cant-hear-pc-idle", 0.0, |ui, _| pc_check(ui, "idle")),
        s("view-cant-hear-pc-muted", 0.0, |ui, _| pc_check(ui, "muted")),
        s("view-cant-hear-pc-zero", 0.0, |ui, _| pc_check(ui, "zero")),
        s("view-cant-hear-pc-blocked", 0.0, |ui, _| pc_check(ui, "blocked")),
        s("view-cant-hear-pc-no-output", 0.0, |ui, _| pc_check(ui, "no-output")),
        s("view-cant-hear-selected-apps", 0.0, |ui, _| cant_hear(ui, "selected-apps", "apps-panel-playing", |s| { s.playback.playing = Some(Err(None)); s.playback.windows = None; s.playback.connected = None; s.playback.taking = None; s.playback.volume = None; })),
        s("view-missing-target-manual", 0.0, |ui, _| target_missing(ui, "garage", "kitchen-playing")),
        s("view-missing-target-not-found", 0.0, |ui, _| target_missing(ui, "garage", "pc-plain")),
        s("view-missing-target-not-responding", 0.0, |ui, _| target_missing(ui, "kitchen", "pc-kitchen-didnt-respond")),
        s("view-missing-target-blocked-here", 0.0, |ui, _| target_missing(ui, "kitchen", "pc-kitchen-blocked-here")),
        s("view-missing-target-pair", 0.0, |ui, _| target_missing(ui, "bedroom", "kitchen-pairs")),
        s("view-missing-target-found", 0.0, |ui, _| target_missing(ui, "office", "pc-plain")),
        s("view-missing-by-hand-invalid", 0.0, |ui, _| missing_view(ui, "manual-invalid", |s| {
            let error = crate::manual_speakers::validate(crate::manual_speakers::ManualKind::AirPlay, "", "garage.local", "70000", &[]).unwrap_err();
            s.probe = Probe::Invalid(error);
        }, |v| {
            let mut v = v.by_hand().with_address("garage.local");
            v.port_typed = "70000".into();
            v
        })),
        s("view-missing-by-hand-added", 0.0, |ui, _| missing_view(ui, "manual-added", |s| {
            let entry = crate::manual_speakers::validate(crate::manual_speakers::ManualKind::AirPlay, "", "garage.local", "", &[]).unwrap();
            s.probe = Probe::Added(entry.id());
        }, |v| {
            let mut v = v.by_hand().with_address("garage.local");
            v.added = Some("garage.local".into());
            v
        })),
        s("view-missing-by-hand-upnp", 0.0, |ui, _| missing_view(ui, "by-hand-upnp", no_hidden, |v| v.by_hand_upnp())),
        s("view-cant-hear-all-good", 860.0, cant_hear_good),
        s("view-cant-hear-cant-tell", 900.0, cant_hear_cant_tell),
        s("view-cant-hear-muted", 760.0, cant_hear_muted),
        s("view-cant-hear-nothing-playing", 520.0, cant_hear_nothing),
        s("view-cant-hear-not-connected", 640.0, cant_hear_not_connected),
        s("view-cant-hear-connecting", 640.0, cant_hear_connecting),
        s("view-cant-hear-trying", 640.0, cant_hear_trying),
        s("view-cant-hear-not-asking", 760.0, cant_hear_not_asking),
        s("view-cant-hear-public-network", 860.0, cant_hear_public),
        s("view-cant-hear-not-reached-public-network", 900.0, cant_hear_not_reached_public),
        s("view-cant-hear-public-network-near", 880.0, |ui, _| cant_hear_public_near(ui, "cant-hear-public-network-near", false)),
        s("view-cant-hear-not-reached-public-network-near", 900.0, |ui, _| cant_hear_public_near(ui, "cant-hear-not-reached-public-network-near", true)),
        s("view-cant-hear-not-reached", 760.0, cant_hear_not_reached),
        s("view-cant-hear-windows-didnt-switch", 520.0, cant_hear_didnt_switch),
        s("view-cant-hear-app-elsewhere", 640.0, cant_hear_app),
        s("view-cant-hear-app-elsewhere-playing", 900.0, cant_hear_app_while_playing),
        s("view-cant-hear-input-lost", 560.0, cant_hear_input_lost),
        s("view-cant-hear-music-assistant", 700.0, cant_hear_music_assistant),
        s("view-cant-hear-music-assistant-not-connected", 640.0, cant_hear_music_assistant_away),
        s("view-cant-hear-refused", 860.0, cant_hear_refused),
        s("view-cant-hear-allowed", 860.0, cant_hear_allowed),
        s("view-cant-hear-refused-while-playing", 900.0, cant_hear_refused_while_playing),
        s("view-cant-hear-allowed-while-playing", 900.0, cant_hear_allowed_while_playing),
        s("view-cant-hear-refused-several", 1100.0, cant_hear_refused_several),
        s("view-cant-hear-paused", 760.0, cant_hear_paused),
        s("view-cant-hear-volume-zero", 760.0, cant_hear_zero),
        s("view-cant-hear-driver-again-running", 900.0, cant_hear_driver_running),
        s("view-cant-hear-files-changed", 960.0, |ui, _| cant_hear_driver_result(ui, "cant-hear-files-changed", crate::platform::ReinstallFailure::FilesChanged)),
        s("view-cant-hear-no-record", 960.0, |ui, _| cant_hear_driver_result(ui, "cant-hear-no-record", crate::platform::ReinstallFailure::NoRecord)),
        s("view-cant-hear-driver-again-failed", 960.0, cant_hear_driver_failed),
        s("view-cant-hear-failed-speaker", 560.0, |ui, _| {
            let mut v = CantHearView::for_speaker(port(Names::Usual, |_| ()), Some(crate::model::samples::kitchen()));
            frame(ui, "cant-hear-failed-speaker", &mut v, &snap("pc-kitchen-stopped-responding"));
        }),
        s("view-cant-hear-output-wont-play", 420.0, |ui, _| {
            cant_hear(ui, "cant-hear-output-wont-play", "pc-output-wont-play", |s| s.playback.speaker = None);
        }),
        s("view-missing-garage", 1040.0, |ui, _| {
            let mut v = MissingView::new(port(Names::Usual, |_| ())).for_target(Some(crate::model::SpeakerId::new("garage")));
            frame(ui, "missing-garage", &mut v, &snap("kitchen-playing"));
        }),
        s("view-cant-hear-on-this-pc", 0.0, cant_hear_pc),
        s("view-music-assistant-off", 520.0, ma_off),
        s("view-music-assistant-setting-up", 1120.0, ma_setting_up),
        s("view-music-assistant-pick", 0.0, |ui, _| ma(ui, "ma-pick", |s| {
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
            s.ma.paired_connection = true;
        })),
        s("view-music-assistant-picked-waiting", 0.0, |ui, _| ma(ui, "ma-picked", |s| {
            s.ma.picked = true;
            s.ma.code = None;
            s.ma.paired_with = vec![("home".into(), "Music Assistant (Home)".into())];
            s.ma.paired_connection = true;
        })),
        s("view-music-assistant-renamed", 0.0, |ui, _| ma(ui, "ma-renamed", |s| {
            s.ma.previous_name = Some(s.ma.appears_as.clone());
            s.ma.appears_as = "Living Room PC".into();
        })),
        s("view-music-assistant-paused", 0.0, |ui, _| ma(ui, "ma-paused", |s| {
            s.ma.code = None;
            s.ma.paused = true;
        })),
        s("view-music-assistant-token", 0.0, |ui, _| {
            let mut v = MusicAssistantView::new(port(Names::Usual, |_| ()));
            v.st.token_shown = true;
            frame(ui, "ma-token", &mut v, &snap("kitchen-playing"));
        }),
        s("view-music-assistant-unpair", 0.0, |ui, _| {
            let mut v = MusicAssistantView::new(port(Names::Usual, |s| {
                s.ma.code = None;
                s.ma.paired_with = vec![("home".into(), "Music Assistant".into()), ("studio".into(), "Music Assistant".into())];
                s.ma.paired_connection = true;
                s.ma.connected_at = Some(("home".into(), "192.168.1.30".parse().unwrap()));
            }));
            v.unpairing = Some("studio".into());
            frame(ui, "ma-unpair", &mut v, &snap("kitchen-playing"));
        }),
        s("view-music-assistant-done", 1100.0, ma_done),
        s("view-music-assistant-not-connected", 1100.0, ma_not_connected),
        s("view-music-assistant-public-network", 1100.0, ma_public_network),
        s("view-music-assistant-elsewhere", 1300.0, ma_elsewhere),
        s("view-music-assistant-elsewhere-port-in-use", 1400.0, ma_elsewhere_port_in_use),
        s("view-about", 0.0, about),
        s("view-about-up-to-date", 760.0, about_latest),
        s("view-about-update-offered", 900.0, about_update_offered),
        s("view-about-update-downloading", 820.0, about_update_downloading),
        s("view-about-update-checking", 820.0, |ui, _| about_update(ui, "about-update-checking", |s| {
            s.about.updates.state = UpdateState::CheckingSignature { version: "0.2.1".into() };
        })),
        s("view-about-update-starting", 820.0, |ui, _| about_update(ui, "about-update-starting", |s| {
            s.about.updates.state = UpdateState::Starting { version: "0.2.1".into() };
        })),
        s("view-about-update-skipped", 0.0, |ui, _| about_update(ui, "about-skipped", |s| s.about.updates.state = UpdateState::Skipped { version: "0.2.1".into() })),
        s("view-settings-update-skipped", 0.0, |ui, _| settings_view(ui, "settings-skipped", |s| s.about.updates.state = UpdateState::Skipped { version: "0.2.1".into() })),
        s("view-about-update-ready", 900.0, about_update_ready),
        s("view-about-update-ready-on-this-pc", 880.0, about_update_ready_pc),
        s("view-about-update-setup-open", 860.0, about_update_setup_open),
        s("view-about-update-setup-cancelled", 940.0, about_update_cancelled),
        s("view-about-update-broke-off", 860.0, about_update_broke_off),
        s("view-about-update-not-signed", 820.0, about_update_not_signed),
    ]
}

/// Draw `view` in the panel's frame, over `snap`.
fn frame(ui: &mut Ui, key: &str, view: &mut dyn ViewContent, snap: &Snapshot) {
    let t = Theme::of(ui.ctx());
    let id = Id::new(("settings-view-scene", key));
    let mut vs: ViewState = ui.ctx().data(|d| d.get_temp(id)).unwrap_or_default();
    ui.add_space(MARGIN);
    ui.horizontal(|ui| {
        ui.add_space(MARGIN);
        egui::Frame::none().fill(t.c.surface).stroke(t.card_stroke()).rounding(8.0).shadow(t.shadow()).inner_margin(Margin::ZERO).show(ui, |ui| {
            ui.set_width(WIDTH);
            let _ = show_view(ui, view, snap, &mut vs, 0);
        });
    });
    ui.add_space(MARGIN);
    ui.ctx().data_mut(|d| d.insert_temp(id, vs));
}

fn port(names: Names, f: impl FnOnce(&mut State)) -> Arc<dyn SettingsPort> {
    let p = ScriptedSettings::with_names(names);
    p.set(f);
    Arc::new(p)
}

fn snap(s: &str) -> Arc<Snapshot> {
    ScriptedEngine::new(s).snapshot()
}

fn speaker_view(
    ui: &mut Ui,
    key: &str,
    scenario: &str,
    names: Names,
    id: &str,
    f: impl FnOnce(&mut State),
    tune: impl FnOnce(SpeakerOptions) -> SpeakerOptions,
) {
    let mut scene = crate::model::samples::named(scenario);
    let sid = crate::model::SpeakerId::new(id);
    let p = port(names, |s| {
        f(s);
        if key.starts_with("airplay-") && key != "airplay-three-ways" {
            let page = s.pages.iter_mut().find(|p| p.row.id == id).unwrap();
            if key == "airplay-upnp" {
                page.row.kind = SpeakerKind::Other { maker: None };
                page.details.connection = Some(crate::model::text::t!(scene.lang, SetUpnpKind));
            } else {
                page.row.kind = SpeakerKind::HomePod;
                page.details.connection = Some(crate::model::text::t!(scene.lang, KindAirPlay));
            }
            if key == "airplay-homepod" {
                page.row.name = scene.speaker_name(&sid);
                page.show_as = Some(page.row.name.clone());
            }
            page.details.model = None;
        }
    });
    let page = p.speaker(id).unwrap();
    use crate::model::{samples::{seen, way}, situation::{Confirm, WayChoice}};
    if scene.speaker(&sid).is_none() { scene.speakers.push(seen(sid.clone(), &page.row.name)); }
    let speaker = scene.speakers.iter_mut().find(|s| s.id == sid).unwrap();
    speaker.name = page.row.name.clone();
    if id == "office" {
        speaker.ways = vec![way(WayChoice::Native, 150), way(WayChoice::AirPlaySteady, 2000)];
        speaker.way = if key == "office-sonos" { WayChoice::Native } else { WayChoice::AirPlaySteady };
    }
    match id {
        "desk" => {
            speaker.kind = crate::model::facts::SpeakerKind::Sendspin;
            speaker.ways = vec![way(WayChoice::Native, 500)];
        }
        "garage" => speaker.ways.clear(),
        "bedroom" | "den" => {
            use crate::model::facts::{Applies, SpeakerKind};
            speaker.kind = if id == "bedroom" { SpeakerKind::HomePodPair } else { SpeakerKind::AppleTv };
            let mut steady = way(WayChoice::AirPlaySteady, 2000);
            steady.applies = Applies::Fixed;
            let mut short = way(WayChoice::AirPlayShort, 200);
            short.applies = Applies::Reconnect;
            speaker.way = if id == "bedroom" { short.way } else { steady.way };
            speaker.ways = vec![short, steady];
        }
        _ => {}
    }
    if key == "airplay-fixed" { speaker.ways.retain(|w| w.way == WayChoice::AirPlaySteady); }
    let mut v = tune(SpeakerOptions::new(p, id));
    if key == "exact-delay" {
        let way = speaker.ways.iter_mut().find(|w| w.way == speaker.way).unwrap();
        way.delay.own_ms = 200;
        way.delay.change_ms = -50;
        way.delay.from = crate::model::facts::DelayFrom::Measured(260);
        v.open_exact_delay(way);
    }
    if key == "airplay-exact-floor" {
        let way = speaker.ways.iter().find(|w| w.way == speaker.way).unwrap();
        v.open_exact_delay(way);
        v.exact_delay.as_mut().unwrap().1.show_nearest(way.shown_bounds().0);
    }
    if key == "busy" {
        scene.situation.confirm_in_panel = Some(crate::model::samples::shown(Confirm::ChimeBusy { speaker: sid, who: None }));
    }
    let snapshot = crate::model::view::view(scene, None, false, 1);
    frame(ui, key, &mut v, &snapshot);
}

/// The same speaker page used in screenshots, text coverage and geometry tests.
pub fn delay_check_example(state: &str) -> (SpeakerOptions, Snapshot) {
    use super::delay_check::Phase;
    use crate::model::facts::DelayFrom;
    let silent = state == "no-ticks";
    let mut scene = crate::model::samples::named(if silent { "airplay-recovery" } else { "airplay-three-ways" });
    let kitchen = scene.speakers.iter_mut().find(|s| s.id.as_str() == "kitchen").unwrap();
    if !silent { kitchen.way = crate::model::situation::WayChoice::Native; }
    let way = kitchen.way;
    scene.situation.speakers.iter_mut().find(|s| s.id == kitchen.id).unwrap().way = way;
    let settings = port(Names::Usual, |s| {
        let page = s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap();
        if silent { page.row.kind = SpeakerKind::HomePod; }
    });
    let mut view = SpeakerOptions::new(settings.clone(), "kitchen");
    view.check.phase = match state {
        "before" => Phase::Before,
        "approach" | "high-tick" => {
            use std::time::{Duration, Instant};
            use crate::delay::check::{TICK_INTERVAL, PICTURE_LAG};
            let run = settings.start_delay_check(scene.connection, way, 260).unwrap();
            let now = Instant::now();
            let mut audio = run.audio.lock().unwrap();
            // A packet containing the first tick, then a still from the approach
            // to the third crossing or the exact frame of the fourth (high) one.
            let mut packet = vec![0; crate::WIRE_SAMPLE_RATE as usize * crate::WIRE_CHANNELS as usize];
            audio.replace(&mut packet, now, now);
            let crossing = audio.first_tick().unwrap() + Duration::from_millis(260) - PICTURE_LAG;
            view.check.preview_now = Some(if state == "approach" {
                crossing + TICK_INTERVAL * 2 - Duration::from_millis(160)
            } else {
                crossing + TICK_INTERVAL * 3
            });
            drop(audio);
            Phase::Listening(run)
        }
        "result" => {
            let current = kitchen.ways.iter_mut().find(|w| w.way == way).unwrap();
            current.delay.from = DelayFrom::Measured(260);
            Phase::Result(crate::delay::check::Measurement {
                ms: 260,
                setting: crate::delay::check::Setting {
                    route: crate::delay::check::Route::Upnp(crate::stream_profile::StreamProfile::Wav),
                    own_ms: current.delay.own_ms, floor_ms: current.delay.floor_ms, change_ms: current.delay.change_ms,
                },
            })
        }
        "no-ticks" => {
            kitchen.realtime.heard = Some(crate::airplay::record::Heard::Silent);
            kitchen.realtime.back_to_buffered = false;
            Phase::Silent
        }
        _ => panic!("unknown check scene {state}"),
    };
    (view, crate::model::view::view(scene, None, false, 1))
}

fn draw_delay_check(ui: &mut Ui, state: &str) {
    let (mut page, snap) = delay_check_example(state);
    frame(ui, state, &mut page, &snap);
}

fn confirm(ui: &mut Ui, remove: bool) {
    let mut dialog = super::speaker::ConfirmSettings {
        port: port(Names::Usual, |_| ()), id: crate::model::samples::kitchen(),
        name: "Kitchen".into(), remove, focus_cancel: true,
    };
    dialog.show_in(ui, &snap("kitchen-playing"), &mut |_| {});
}

fn speaker_kitchen(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "kitchen", "kitchen-playing", Names::Usual, "kitchen", |_| (), |v| v);
}

fn speaker_living(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "living", "kitchen-playing", Names::Usual, "living", |_| (), |v| v);
}

fn speaker_office(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "office", "kitchen-playing", Names::Usual, "office", |s| s.general.shortcuts.as_mut().unwrap().on = false, |v| v);
}

fn speaker_office_short(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "office-sonos", "kitchen-playing", Names::Usual, "office", |s| s.general.shortcuts.as_mut().unwrap().on = false, |v| v);
}

fn speaker_needs_code(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "den-code", "pc-den-needs-code", Names::Usual, "den", |_| (), |v| v);
}

fn speaker_needs_password(ui: &mut Ui, _: &mut Stage) {
    let engine = ScriptedEngine::new("pc-office-needs-password");
    let mut v = SpeakerOptions::new(port(Names::Usual, |_| ()), "office");
    frame(ui, "office-password", &mut v, &engine.snapshot());
}

fn speaker_garage(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "garage", "kitchen-playing", Names::Usual, "garage", |_| (), |v| v);
}

fn speaker_bedroom(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "bedroom", "kitchen-playing", Names::Usual, "bedroom", |_| (), |v| v);
}

fn speaker_bedroom_waiting(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "bedroom-waiting", "kitchen-pairs", Names::Usual, "bedroom", |_| (), |v| v);
}

fn speaker_den(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "den", "kitchen-playing", Names::Usual, "den", |_| (), |v| v);
}

fn speaker_desk(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "desk", "kitchen-playing", Names::Usual, "desk", |_| (), |v| v);
}

fn speaker_bands(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "bands", "kitchen-playing", Names::Usual, "kitchen", |_| (), |v| v.with_open("bands"));
}

fn speaker_details(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "details", "kitchen-playing", Names::Usual, "office", |_| (), |v| v.with_open("details"));
}

fn speaker_exact_delay(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "exact-delay", "kitchen-playing", Names::Usual, "kitchen", |_| (), |v| v);
}

fn speaker_busy(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "busy", "pc-kitchen-playing-something-else", Names::Usual, "kitchen", |_| (), |v| v);
}

fn speaker_long(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "long", "kitchen-playing", Names::Long, "kitchen", |_| (), |v| v);
}

fn speaker_chinese(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "chinese", "kitchen-playing", Names::Chinese, "kitchen", |_| (), |v| v);
}

fn starting(s: &mut State) {
    if let Some(k) = &mut s.general.shortcuts {
        k.on = false;
    }
    if let Some(p) = &mut s.privacy.phone {
        p.on = false;
        p.link = None;
    }
    s.privacy.refused = Some(Vec::new());
    s.ma.offer = Some(false);
    s.general.start_at_sign_in = Some(Ok(false));
    s.general.notes_by_clock = false;
    s.general.language = None;
}

fn settings_view(ui: &mut Ui, key: &str, f: impl FnOnce(&mut State)) {
    let mut v = SettingsView::new(port(Names::Usual, f));
    frame(ui, key, &mut v, &snap("kitchen-playing"));
}

fn settings_start(ui: &mut Ui, _: &mut Stage) {
    settings_view(ui, "settings", |s| {
        starting(s);
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
    });
}

fn settings_open(ui: &mut Ui, _: &mut Stage) {
    settings_view(ui, "settings-open", |s| {
        s.privacy.refused = Some(Vec::new());
        s.general.what_plays = Some(WhatPlays::OnlySentApps);
        s.general.switch_back_after_quiet = true;
        s.general.play_calls = Some(true);
        s.general.language = None;
        s.privacy.mode = crate::user_config::ListeningMode::AlwaysAllow;
        if let Some(a) = &mut s.privacy.api {
            a.on = true;
        }
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
    });
}

fn settings_update(ui: &mut Ui, _: &mut Stage) {
    settings_view(ui, "settings-update", |s| {
        starting(s);
        s.about.updates.installs_here = true;
        s.about.updates.speaker = Some("Kitchen".into());
    });
}

fn settings_taken(ui: &mut Ui, _: &mut Stage) {
    settings_view(ui, "settings-taken", |s| {
        starting(s);
        if let Some(k) = &mut s.general.shortcuts {
            k.on = true;
            k.status = [crate::platform::KeyStatus::Registered, crate::platform::KeyStatus::Taken, crate::platform::KeyStatus::Registered];
        }
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
    });
}

fn apps_settings(ui: &mut Ui, _: &mut Stage) {
    let mut view = SettingsView::new(port(Names::Usual, |s| {
        starting(s);
        s.general.what_plays = Some(WhatPlays::OnlySentApps);
        s.general.play_calls = Some(true);
        let keys = s.general.shortcuts.as_mut().unwrap();
        keys.on = true;
        keys.status = [crate::platform::KeyStatus::Registered, crate::platform::KeyStatus::Taken, crate::platform::KeyStatus::Registered];
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
    }));
    frame(ui, "apps-settings", &mut view, &snap("apps-panel-playing"));
}

fn apps_rejected_keys(ui: &mut Ui, _: &mut Stage) {
    let mut view = SettingsView::new(port(Names::Usual, |s| {
        starting(s);
        s.general.what_plays = Some(WhatPlays::OnlySentApps);
        s.general.shortcuts.as_mut().unwrap().on = true;
    }));
    view.start_recording(0);
    view.record_press(egui::Key::Minus, egui::Modifiers::NONE);
    frame(ui, "apps-settings-rejected-keys", &mut view, &snap("apps-panel-playing"));
}

fn apps_shift(ui: &mut Ui, _: &mut Stage) {
    let mut view = SettingsView::new(port(Names::Usual, |s| {
        starting(s);
        s.general.what_plays = Some(WhatPlays::OnlySentApps);
        s.general.shortcuts.as_mut().unwrap().on = true;
    }));
    view.start_recording(0);
    view.record_press(egui::Key::F9, egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
    frame(ui, "apps-settings-shift", &mut view, &snap("apps-panel-playing"));
}

fn apps_speaker_delay_key(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "apps-speaker-delay-key", "apps-panel-playing", Names::Usual, "kitchen", |s| {
        s.general.shortcuts.as_mut().unwrap().status[1] = crate::platform::KeyStatus::Taken;
    }, |v| v);
}

fn apps_screen_reader(ui: &mut Ui, _: &mut Stage) {
    use crate::model::situation::{Confirm, WayChoice};
    let mut view = SettingsView::new(port(Names::Usual, starting));
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.situation.confirm_in_panel = Some(crate::model::samples::shown(Confirm::ScreenReader {
        speaker: crate::model::SpeakerId::new("kitchen"), way: WayChoice::Native,
    }));
    scene.situation.confirm_under_routing = Some(crate::model::situation::RoutingQuestion::TakePlayback);
    frame(ui, "apps-settings-screen-reader", &mut view, &crate::model::view::view(scene, None, false, 1));
}

fn missing_view(ui: &mut Ui, key: &str, f: impl FnOnce(&mut State), tune: impl FnOnce(MissingView) -> MissingView) {
    let scripted = Arc::new(ScriptedSettings::with_names(Names::Usual));
    let p: Arc<dyn SettingsPort> = scripted.clone();
    let mut v = tune(MissingView::new(p));
    // The view starts a new search for an address when it opens: the
    // state to show is set after.
    scripted.set(f);
    frame(ui, key, &mut v, &snap("kitchen-playing"));
}

fn missing_list(ui: &mut Ui, sample: &str) {
    let scripted = Arc::new(ScriptedSettings::with_names(Names::Usual));
    let p: Arc<dyn SettingsPort> = scripted.clone();
    let mut v = MissingView::new(p);
    scripted.set(no_hidden);
    frame(ui, sample, &mut v, &snap(sample));
}

fn no_hidden(s: &mut State) {
    s.speakers.hidden.clear();
}

fn missing_start(ui: &mut Ui, _: &mut Stage) {
    missing_view(ui, "missing", no_hidden, |v| v);
}

fn missing_searching(ui: &mut Ui, _: &mut Stage) {
    missing_view(
        ui,
        "missing-searching",
        |s| {
            no_hidden(s);
            s.probe = Probe::Checking { address: "192.168.20.40".into() };
        },
        |v| v.with_address("192.168.20.40"),
    );
}

fn garage(kind: SpeakerKind, way: Way, delay_ms: u32) -> Found {
    Found { name: "Garage".into(), kind, delay_ms, way }
}

fn missing_found(ui: &mut Ui, _: &mut Stage) {
    missing_view(
        ui,
        "missing-found",
        |s| {
            no_hidden(s);
            s.probe = Probe::Found { address: "192.168.20.40".into(), ways: vec![garage(SpeakerKind::AirPlay, Way::AirPlay, 2000)] };
        },
        |v| v.with_address("192.168.20.40"),
    );
}

fn missing_disconnected(ui: &mut Ui, _: &mut Stage) {
    missing_view(ui, "missing-disconnected", |s| {
        let n = s.speakers.networks.as_mut().unwrap();
        n.chosen = Some("missing".into());
        n.looking = Looking::AdapterOff { adapter: "USB Ethernet".into() };
    }, |v| v);
}

fn missing_two_ways(ui: &mut Ui, _: &mut Stage) {
    missing_view(
        ui,
        "missing-two-ways",
        |s| {
            no_hidden(s);
            s.probe = Probe::Found {
                address: "192.168.20.40".into(),
                ways: vec![garage(SpeakerKind::Sonos, Way::Upnp, 200), garage(SpeakerKind::AirPlay, Way::AirPlay, 2000)],
            };
        },
        |v| v.with_address("192.168.20.40"),
    );
}

fn missing_nothing(ui: &mut Ui, _: &mut Stage) {
    missing_view(
        ui,
        "missing-nothing",
        |s| {
            no_hidden(s);
            s.probe = Probe::Nothing { address: "192.168.1.20".into() };
        },
        |v| v.with_address("192.168.1.20"),
    );
}

fn missing_by_hand(ui: &mut Ui, _: &mut Stage) {
    missing_view(ui, "missing-by-hand", no_hidden, |v| v.with_address("192.168.20.40").by_hand());
}

fn missing_hidden(ui: &mut Ui, _: &mut Stage) {
    missing_view(
        ui,
        "missing-hidden",
        |s| {
            let mut tv = s.speakers.hidden[0].clone();
            tv.id = "guest".into();
            tv.name = "Guest Room TV".into();
            tv.kind = SpeakerKind::AppleTv;
            tv.presence = Presence::CantPlay;
            s.speakers.speakers.push(tv);
            s.speakers.sendspin = Some(true);
        },
        |v| v,
    );
}

fn check(ui: &mut Ui, _: &mut Stage) {
    let mut v = MissingView::new(port(Names::Usual, |s| {
        s.discovery.lines.push(FindLine::AirPlaySearchFailed);
    }));
    frame(ui, "check", &mut v, &snap("kitchen-playing"));
}

/// The search check on a network Windows treats as public, as it does a
/// newly joined one.
fn check_public(ui: &mut Ui, _: &mut Stage) {
    let mut v = MissingView::new(port(Names::Usual, |s| {
        s.discovery.lines.retain(|line| !matches!(line, FindLine::Vpn { .. }));
        for line in &mut s.discovery.lines {
            if let FindLine::Profile { private, .. } = line {
                *private = false;
            }
        }
    }));
    frame(ui, "check-public", &mut v, &snap("kitchen-playing"));
}

fn cant_hear(ui: &mut Ui, key: &str, scenario: &str, f: impl FnOnce(&mut State)) {
    let mut v = CantHearView::new(port(Names::Usual, f));
    frame(ui, key, &mut v, &snap(scenario));
}

fn cant_hear_good(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-good", "kitchen-playing", |_| ());
}

/// The sound driver being installed again, from the end of the check.
fn cant_hear_driver_running(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-driver-again-running", "kitchen-playing", |s| s.driver_again = DriverAgain::Running);
}

/// Installing it again didn't work, with why, and a way to try again.
fn cant_hear_driver_failed(ui: &mut Ui, _: &mut Stage) {
    let log = r"D:\Apps\Stream To Speaker\logs\reinstall-driver-0123456789abcdef0123456789abcdef.log";
    cant_hear_driver_result(ui, "cant-hear-driver-again-failed", crate::platform::ReinstallFailure::Other(Some(log.into())));
}

fn cant_hear_driver_result(ui: &mut Ui, key: &str, why: crate::platform::ReinstallFailure) {
    cant_hear(ui, key, "kitchen-playing", |s| {
        s.driver_again = DriverAgain::Ended(crate::platform::Reinstall::Failed(why.clone()));
    });
}

fn cant_hear_cant_tell(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-cant-tell", "kitchen-playing", |s| {
        s.playback.speaker = Some("Bedroom".into());
        s.playback.on_short = true;
        s.playback.taking = Some(Taking::CantTell);
        s.playback.volume = Some(Ok(Volume::Level(18)));
        s.playback.untested = true;
    });
}

fn cant_hear_muted(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-muted", "kitchen-playing", |s| s.playback.volume = Some(Err(Volume::Muted)));
}

fn cant_hear_nothing(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-nothing", "kitchen-playing", |s| {
        s.playback.playing = Some(Err(None));
        s.playback.windows = None;
        s.playback.connected = None;
        s.playback.taking = None;
        s.playback.volume = None;
    });
}

fn cant_hear_not_connected(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-not-connected", "kitchen-playing", not_connected);
}

fn cant_hear_connecting(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-connecting", "kitchen-connecting", not_connected);
}

fn cant_hear_trying(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-trying", "kitchen-not-responding-trying", not_connected);
}

/// The check as the app reports it while no speaker is connected.
fn not_connected(s: &mut State) {
    s.playback.connected = Some(Err(()));
    s.playback.taking = None;
    s.playback.volume = None;
}

fn cant_hear_not_asking(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-not-asking", "kitchen-playing", |s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: true });
        s.playback.volume = None;
    });
}

/// An AirPlay speaker that hasn't reached this PC, on a network Windows
/// treats as public.
fn cant_hear_not_reached_public(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-not-reached-public-network", "kitchen-playing", |s| {
        s.playback.taking = Some(Taking::CantTell);
        s.playback.not_reached = true;
        s.playback.public_network = Some("HomeNet".into());
    });
}

/// A speaker that follows this PC's clock and hasn't reached this PC.
fn cant_hear_not_reached(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-not-reached", "kitchen-playing", |s| {
        s.playback.taking = Some(Taking::CantTell);
        s.playback.not_reached = true;
    });
}

/// The same two on a network Windows treats as public, with the speaker on
/// this PC's own part of it.
fn cant_hear_public_near(ui: &mut Ui, key: &str, airplay: bool) {
    cant_hear(ui, key, "kitchen-playing", |s| {
        if airplay {
            s.playback.taking = Some(Taking::CantTell);
            s.playback.not_reached = true;
        } else {
            s.playback.taking = Some(Taking::NotAsking { two_ways: false });
            s.playback.volume = None;
        }
        s.playback.public_network = Some("HomeNet".into());
        s.playback.public_network_near = true;
    });
}

fn cant_hear_public(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-public-network", "kitchen-playing", |s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.public_network = Some("HomeNet".into());
        s.playback.volume = None;
    });
}

fn cant_hear_app(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-app", "kitchen-playing", |s| {
        s.playback.playing = Some(Ok(Some("Chrome".into())));
        s.playback.windows = Some(Err(WindowsSends::AppsElsewhere(vec![("Chrome".into(), "Speakers".into())])));
        s.playback.connected = None;
        s.playback.taking = None;
        s.playback.volume = None;
    });
}

fn cant_hear_app_while_playing(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-app-playing", "kitchen-except-an-app", |s| {
        s.playback.windows = Some(Ok(WindowsSends::AppsElsewhere(vec![
            ("Chrome".into(), "Headphones".into()),
            ("Music".into(), "Headphones".into()),
        ])));
    });
}

fn cant_hear_input_lost(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-input-lost", "kitchen-playing", |s| {
        s.playback.windows = Some(Err(WindowsSends::InputLost));
        s.playback.connected = None;
        s.playback.taking = None;
        s.playback.volume = None;
    });
}

fn cant_hear_music_assistant_away(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-music-assistant-away", "music-assistant-not-connected", |s| {
        s.playback.speaker = Some("Music Assistant".into());
        s.playback.server_away = true;
        not_connected(s);
    });
}

fn cant_hear_music_assistant(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-music-assistant", "music-assistant-playing", |s| {
        s.playback.speaker = Some("Music Assistant".into());
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.volume = None;
    });
}

/// Kitchen Sub, which asked for the sound at 20:40 and was refused.
fn kitchen_sub(allowed: bool) -> TurnedAway {
    TurnedAway { device: Some("Kitchen Sub".into()), address: "192.168.1.51".into(), at: Seen::Today(LocalTime::new(20, 40)), allowed }
}

/// Kitchen accepted the connection and nothing fetches the sound; Kitchen
/// Sub asked for it and was refused (`allowed`: and was allowed since).
fn not_asking_refused(s: &mut State, allowed: bool) {
    s.playback.taking = Some(Taking::NotAsking { two_ways: false });
    s.playback.turned_away = vec![kitchen_sub(allowed)];
    s.playback.volume = None;
    if allowed {
        s.pages[0].allowed.push(Allowed { name: Some("Kitchen Sub".into()), address: "192.168.1.51".into() });
    }
}

/// Before the click: who asked, when, why it was refused, what allowing
/// does, and the button.
fn cant_hear_refused(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-refused", "kitchen-playing", |s| not_asking_refused(s, false));
}

/// After the click, in the same place: allowed, what to do if it stays
/// silent, and the way to take it back.
fn cant_hear_allowed(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-allowed", "kitchen-playing", |s| not_asking_refused(s, true));
}

/// Kitchen takes the sound, and its sub, which asked for it too, was
/// refused: it stays silent.
fn cant_hear_refused_while_playing(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-refused-playing", "kitchen-playing", |s| s.playback.turned_away = vec![kitchen_sub(false)]);
}

/// The same after the click: with no button of the step's own, the line
/// offers to try Kitchen again.
fn cant_hear_allowed_while_playing(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-allowed-playing", "kitchen-playing", |s| {
        s.playback.turned_away = vec![kitchen_sub(true)];
        s.pages[0].allowed.push(Allowed { name: Some("Kitchen Sub".into()), address: "192.168.1.51".into() });
    });
}

/// Several devices turned away today during one connection, each with its
/// line and button, newest first: one the search doesn't know, and Kitchen
/// Sub, allowed since.
fn cant_hear_refused_several(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-refused-several", "kitchen-playing", |s| {
        not_asking_refused(s, true);
        s.playback.turned_away.insert(0, TurnedAway {
            device: None,
            address: "192.168.1.77".into(),
            at: Seen::Today(LocalTime::new(21, 12)),
            allowed: false,
        });
    });
}

/// Kitchen's page with Kitchen Sub allowed, and a device that was refused
/// yesterday.
fn speaker_allowed(ui: &mut Ui, _: &mut Stage) {
    speaker_view(ui, "allowed", "kitchen-playing", Names::Usual, "kitchen", |s| {
        s.pages[0].allowed.push(Allowed { name: Some("Kitchen Sub".into()), address: "192.168.1.51".into() });
        s.privacy.refused.as_mut().unwrap().push(Refused {
            part_of: false, temporary: false,
            name: None,
            address: "192.168.1.53".into(),
            at: Seen::Yesterday(LocalTime::new(22, 10)),
            group_of: Some(("kitchen".into(), "Kitchen".into())),
        });
    }, |v| v);
}

fn cant_hear_paused(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-paused", "kitchen-playing", |s| {
        s.playback.taking = Some(Taking::Paused);
        s.playback.volume = None;
    });
}

fn cant_hear_zero(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-zero", "kitchen-playing", |s| s.playback.volume = Some(Err(Volume::Zero)));
}

fn cant_hear_didnt_switch(ui: &mut Ui, _: &mut Stage) {
    let mut scene = snap("pc-plain").scene.clone();
    let speaker = crate::model::state::SpeakerId::new("kitchen");
    scene.situation.standing.push(crate::model::situation::Standing::WindowsDidntSwitch { speaker });
    let mut v = CantHearView::new(port(Names::Usual, |s| s.playback.speaker = None));
    frame(ui, "cant-hear-didnt-switch", &mut v, &crate::model::view::view(scene, None, false, 1));
}

fn welcome_retry(ui: &mut Ui, sample: &str) {
    let mut view = CantHearView::for_speaker(port(Names::Usual, |_| ()), Some(crate::model::samples::kitchen()));
    frame(ui, sample, &mut view, &snap(sample));
}

fn welcome_check(ui: &mut Ui, check: ChimeCheck) {
    let id = if matches!(check, ChimeCheck::Reached | ChimeCheck::NotReached(_)) { "office" } else { "kitchen" };
    let id = crate::model::SpeakerId::new(id);
    let mut scene = crate::model::samples::named("pc-welcome-chime");
    if let Some(crate::model::situation::FirstRunStep::Two { speaker, .. }) = &mut scene.situation.first_run { *speaker = id.clone(); }
    let p = port(Names::Usual, |s| s.chime = check);
    let mut v = CantHearView::for_speaker(p, Some(id));
    frame(ui, "welcome-check", &mut v, &crate::model::view::view(scene, None, false, 1));
}

fn target_missing(ui: &mut Ui, id: &str, sample: &str) {
    let p = port(Names::Usual, |s| {
        if let Some(garage) = s.pages.iter_mut().find(|p| p.row.id == "garage") {
            garage.row.added_by_address = sample != "pc-plain";
            garage.details.address = Some("garage.local".into());
        }
    });
    let mut v = MissingView::new(p).for_target(Some(crate::model::SpeakerId::new(id)));
    frame(ui, "missing-target", &mut v, &snap(sample));
}

fn pc_check(ui: &mut Ui, state: &str) {
    use crate::model::situation::Doing;
    let mut scene = crate::model::samples::named("pc-plain");
    match state {
        "idle" => { scene.situation.doing = Doing::NothingPlaying; scene.situation.input_active = false; }
        "muted" => scene.volume.pc.as_mut().unwrap().muted = true,
        "zero" => scene.volume.pc.as_mut().unwrap().value = 0,
        "blocked" => scene.situation.doing = Doing::OutputWontPlay,
        _ => scene.situation.doing = Doing::NothingToPlayOn,
    }
    let mut v = CantHearView::new(port(Names::Usual, |s| s.playback.speaker = None));
    frame(ui, "pc-check", &mut v, &crate::model::view::view(scene, None, false, 1));
}

fn cant_hear_pc(ui: &mut Ui, _: &mut Stage) {
    cant_hear(ui, "cant-hear-pc", "pc-plain", |s| s.playback.speaker = None);
}

fn ma(ui: &mut Ui, key: &str, f: impl FnOnce(&mut State)) {
    let mut v = MusicAssistantView::new(port(Names::Usual, f));
    frame(ui, key, &mut v, &snap("kitchen-playing"));
}

fn ma_failed(s: &mut State) {
    s.ma.offer = Some(true);
    s.ma.failed = Some("No network connection".into());
    s.ma.code = None;
    s.ma.found_by = None;
    s.ma.paired_connection = false;
    s.ma.paired_with.clear();
}

fn ma_off(ui: &mut Ui, _: &mut Stage) {
    ma(ui, "ma-off", |s| s.ma.offer = Some(false));
}

fn ma_setting_up(ui: &mut Ui, _: &mut Stage) {
    ma(ui, "ma-setting-up", |_| ());
}

fn ma_done(ui: &mut Ui, _: &mut Stage) {
    ma(ui, "ma-done", |s| {
        s.ma.code = None;
        s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
        s.ma.paired_connection = s.ma.found_by.is_some();
        s.ma.played = Some(None);
    });
}

/// Not found yet, on a network Windows treats as public.
fn ma_public_network(ui: &mut Ui, _: &mut Stage) {
    ma(ui, "ma-public-network", |s| {
        s.ma.found_by = None;
        s.ma.code = None;
        s.ma.public_network = Some("HomeNet".into());
    });
}

/// Paired earlier; Music Assistant is off, or this PC is on another network.
fn ma_not_connected(ui: &mut Ui, _: &mut Stage) {
    ma(ui, "ma-not-connected", |s| {
        s.ma.found_by = None;
        s.ma.code = None;
        s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
        s.ma.paired_connection = s.ma.found_by.is_some();
    });
}

/// Not found yet, with what a Music Assistant on another network needs
/// open.
fn ma_elsewhere(ui: &mut Ui, _: &mut Stage) {
    let mut v = MusicAssistantView::new(port(Names::Usual, |s| {
        s.ma.found_by = None;
        s.ma.code = None;
    }))
    .with_elsewhere_open();
    frame(ui, "ma-elsewhere", &mut v, &snap("kitchen-playing"));
}

/// The same once paired, with the usual port taken by another program and
/// two network adapters.
fn ma_elsewhere_port_in_use(ui: &mut Ui, _: &mut Stage) {
    let mut v = MusicAssistantView::new(port(Names::Usual, |s| {
        s.ma.found_by = None;
        s.ma.code = None;
        s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
        s.ma.paired_connection = s.ma.found_by.is_some();
        s.ma_elsewhere = Some(Elsewhere {
            addresses: vec!["192.168.1.23".into(), "10.0.0.5".into()],
            port: 50123,
            wanted: 8928,
            refused: Some(crate::sendspin::source::PortRefusal::InUse),
        });
    }))
    .with_elsewhere_open();
    frame(ui, "ma-elsewhere-port-in-use", &mut v, &snap("kitchen-playing"));
}

fn about(ui: &mut Ui, _: &mut Stage) {
    let mut v = super::AboutView::new(port(Names::Usual, |_| ()));
    frame(ui, "about", &mut v, &snap("kitchen-playing"));
}

fn about_latest(ui: &mut Ui, _: &mut Stage) {
    let mut v = super::AboutView::new(port(Names::Usual, |s| {
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
    }));
    frame(ui, "about-latest", &mut v, &snap("kitchen-playing"));
}

/// About on an app that updates in place, in the state `f` sets.
fn about_update(ui: &mut Ui, key: &str, f: impl FnOnce(&mut State)) {
    let mut v = super::AboutView::new(port(Names::Usual, |s| {
        s.about.updates.installs_here = true;
        f(s);
    }));
    frame(ui, key, &mut v, &snap("kitchen-playing"));
}

fn about_update_offered(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-offered", |_| ());
}

fn about_update_downloading(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-downloading", |s| s.about.updates.state = UpdateState::Downloading { version: Some("0.2.1".into()), received: 1_200_000, size: Some(5_400_000) });
}

fn about_update_ready(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-ready", |s| {
        s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() }
    });
}

fn about_update_ready_pc(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-ready-pc", |s| s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() });
}

fn about_update_setup_open(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-setup-open", |s| s.about.updates.state = UpdateState::SetupOpen { version: "0.2.1".into() });
}

fn about_update_cancelled(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-cancelled", |s| {
        s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
        s.about.updates.stopped = Some(UpdateStopped::SetupCancelled);
    });
}

fn about_update_broke_off(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-broke-off", |s| s.about.updates.stopped = Some(UpdateStopped::BrokeOff));
}

fn about_update_not_signed(ui: &mut Ui, _: &mut Stage) {
    about_update(ui, "about-update-not-signed", |s| s.about.updates.state = UpdateState::NotSigned { version: "0.2.1".into() });
}

enum AdvancedScene { Defaults, Changed, Reset, Earlier }

fn advanced(ui: &mut Ui, scene: AdvancedScene) {
    let p = port(Names::Usual, |s| {
        starting(s);
        s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(LocalTime::new(9, 12)) };
        if matches!(scene, AdvancedScene::Changed | AdvancedScene::Reset) {
            s.advanced.at_once = Some(true);
            s.advanced.realtime = Some(true);
            s.advanced.catch_up_frames = Some(8);
        }
        if matches!(scene, AdvancedScene::Earlier) {
            s.carried_over = Some(CarriedOver {
                airplay_ms: Some(500), homepod_ms: Some(150), homepod_buffered: true, speakers: vec!["Office".into(), "Garage".into()]
            });
        }
    });
    let mut v = SettingsView::new(p.clone());
    v.advanced.open = true;
    if matches!(scene, AdvancedScene::Reset) { v.advanced.reset(p.as_ref(), p.advanced()); }
    frame(ui, "settings-advanced", &mut v, &snap("kitchen-playing"));
}
