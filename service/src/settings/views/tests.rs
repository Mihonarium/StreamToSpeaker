//! Tests of the panel's views on the scripted app: each control makes
//! exactly the change it names, at once; the views lay out at the panel's
//! width at 100 % and 200 %, with words a third longer and long or Chinese
//! names; Tab goes through them in reading order; every sentence of the
//! table's Settings block is said somewhere.

use std::sync::Arc;

use egui::{Color32, Event, Pos2, Rect, Shape, Vec2};

use super::*;
use crate::model::command::{Command, DelayStep, Open, VolumeOwner};
use crate::model::port::Port;
use crate::model::fake::ScriptedEngine;
use crate::model::Snapshot;
use crate::model::state::{Place, SpeakerId};

use crate::shell::page::{show_view, ViewState};
use crate::settings::port::*;
use crate::settings::scripted::{Names, ScriptedSettings, State};
use crate::settings::words::STRETCH;
use crate::ui::preview;
use crate::ui::theme::Mode;

/// What a view asked of the panel, in a form tests compare.
#[derive(Debug, PartialEq)]
enum Asked {
    Command(Command),
    View(String),
    Dialog,
    Open(Open),
    OpenPanel,
    Back,
}

#[derive(Clone, Debug)]
struct Text {
    text: String,
    rect: Rect,
    words_per_row: Vec<usize>,
    galley: Arc<egui::Galley>,
    pos: Pos2,
}

fn collect(shape: &Shape, clip: Rect, out: &mut Vec<Text>) {
    match shape {
        Shape::Vec(v) => v.iter().for_each(|s| collect(s, clip, out)),
        Shape::Text(t) if !t.galley.text().trim().is_empty() && t.override_text_color != Some(Color32::TRANSPARENT) => {
            let words_per_row = t.galley.rows.iter().map(|r| r.glyphs.iter().map(|g| g.chr).collect::<String>().split_whitespace().count()).collect();
            let rect = Rect::from_min_size(t.pos, t.galley.size()).intersect(clip);
            out.push(Text { text: t.galley.text().to_string(), rect, words_per_row, galley: t.galley.clone(), pos: t.pos });
        }
        _ => {}
    }
}

struct H {
    ctx: egui::Context,
    port: Arc<ScriptedSettings>,
    view: Box<dyn crate::shell::ViewContent>,
    snap: Arc<Snapshot>,
    vs: ViewState,
    asked: Vec<Asked>,
    texts: Vec<Text>,
    tree: Option<egui::accesskit::TreeUpdate>,
    width: f32,
    scale: f32,
    frame: u32,
}

impl H {
    fn new(port: Arc<ScriptedSettings>, view: Box<dyn crate::shell::ViewContent>, snap: Arc<Snapshot>) -> Self {
        Self::sized(port, view, snap, crate::surface::panel::WIDTH, 1.0)
    }

    fn sized(port: Arc<ScriptedSettings>, view: Box<dyn crate::shell::ViewContent>, snap: Arc<Snapshot>, width: f32, scale: f32) -> Self {
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let mut h = H { ctx, port, view, snap, vs: ViewState::default(), asked: Vec::new(), texts: Vec::new(), tree: None, width, scale, frame: 0 };
        h.settle();
        h
    }

    fn run(&mut self, events: Vec<Event>) {
        self.frame += 1;
        let mut input = preview::input(Vec2::new(self.width, 5000.0), self.scale, self.frame as f64 * 0.05);
        input.events = events;
        let (snap, vs, view) = (self.snap.clone(), &mut self.vs, &mut self.view);
        let mut asked = Vec::new();
        let out = self.ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                let o = show_view(ui, view.as_mut(), &snap, vs, 0);
                for a in o.asks {
                    asked.push(match a {
                        crate::shell::Ask::Command(c) => Asked::Command(c),
                        crate::shell::Ask::View(v) => Asked::View(v.bar(&snap).title),
                        crate::shell::Ask::Dialog(_) => Asked::Dialog,
                        crate::shell::Ask::Open(o) => Asked::Open(o),
                        crate::shell::Ask::OpenPanel => Asked::OpenPanel,
                        crate::shell::Ask::Back => Asked::Back,
                    });
                }
                if o.back {
                    asked.push(Asked::Back);
                }
            });
        });
        self.tree = out.platform_output.accesskit_update;
        self.asked.extend(asked);
        self.texts.clear();
        for cs in &out.shapes {
            collect(&cs.shape, cs.clip_rect, &mut self.texts);
        }
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            self.run(vec![]);
        }
    }

    fn find(&self, text: &str) -> Option<Rect> {
        self.texts.iter().find(|t| t.text == text).map(|t| t.rect)
    }

    fn has(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    fn shows(&self, part: &str) -> bool {
        self.texts.iter().any(|t| t.text.contains(part))
    }

    fn click_at(&mut self, at: Pos2) {
        let button = |pressed| Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        self.run(vec![Event::PointerMoved(at)]);
        self.run(vec![button(true)]);
        self.run(vec![button(false)]);
        self.settle();
    }

    fn click(&mut self, text: &str) {
        let r = self.find(text).unwrap_or_else(|| panic!("no {text:?}; drawn: {:?}", self.texts.iter().map(|t| &t.text).collect::<Vec<_>>()));
        self.click_at(r.center());
    }

    /// Click the switch at the right end of the line that says `label`
    /// (in the middle of its words and the grey line under them).
    fn flip(&mut self, label: &str) {
        let r = self.find(label).unwrap_or_else(|| panic!("no {label:?}"));
        let under = self.texts.iter().find(|t| (t.rect.left() - r.left()).abs() < 1.0 && (t.rect.top() - r.bottom()).abs() < 4.0).map(|t| t.rect);
        let y = under.map_or(r.center().y, |u| (r.top() + u.bottom()) / 2.0);
        self.click_at(egui::pos2(self.width - 16.0 - 20.0, y));
    }

    /// Click the link `link` after the words of a sentence (the last thing
    /// in it, or followed by another link after a dot).
    fn click_link(&mut self, link: &str) {
        self.click_link_in("", link);
    }

    fn click_link_in(&mut self, prefix: &str, link: &str) {
        let glued = link.replace(' ', "\u{a0}");
        let at_end = |t: &Text| {
            let i = t.text.rfind(&glued)?;
            let rest = &t.text[i + glued.len()..];
            (i > 0 && (rest.is_empty() || rest.starts_with(" ·"))).then(|| t.text[..i].chars().count())
        };
        let (t, at) = self.texts.iter().filter(|t| t.text.starts_with(prefix)).find_map(|t| at_end(t).map(|at| (t.clone(), at))).unwrap_or_else(|| panic!("no link {link:?}"));
        let middle = at + link.chars().count() / 2;
        let r = t.galley.pos_from_cursor(&t.galley.from_ccursor(egui::text::CCursor::new(middle)));
        self.click_at(t.pos + r.center().to_vec2());
    }

    fn type_text(&mut self, text: &str) {
        self.run(vec![Event::Text(text.into())]);
        self.settle();
    }

    fn key(&mut self, key: egui::Key) {
        self.run(vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]);
        self.settle();
    }

    fn acts(&self) -> Vec<Act> {
        self.port.take_acts()
    }

    fn asks(&mut self) -> Vec<Asked> {
        std::mem::take(&mut self.asked)
    }
}

fn scripted(f: impl FnOnce(&mut State)) -> Arc<ScriptedSettings> {
    let p = ScriptedSettings::new();
    p.set(f);
    Arc::new(p)
}

fn snap(s: &str) -> Arc<Snapshot> {
    ScriptedEngine::new(s).snapshot()
}

fn speaker(id: &str) -> H {
    speaker_in(id, "kitchen-playing", |_| ())
}

fn speaker_in(id: &str, scenario: &str, f: impl FnOnce(&mut State)) -> H {
    let port = scripted(f);
    let view = SpeakerOptions::new(port.clone(), id);
    H::new(port, Box::new(view), snap(scenario))
}

fn sid(id: &str) -> SpeakerId {
    SpeakerId::new(id)
}

// -------------------------------------------------------------------------
// A speaker's view
// -------------------------------------------------------------------------

#[test]
fn delay_check_starts_at_the_way_figure_and_steps_with_keys_buttons_and_slider() {
    use crate::model::facts::DelayFrom;
    let port = scripted(|_| ());
    let page = SpeakerOptions::new(port.clone(), "kitchen");
    let mut scene = crate::model::samples::named("kitchen-playing");
    let sp = scene.speakers.iter_mut().find(|s| s.id == sid("kitchen")).unwrap();
    sp.ways.iter_mut().find(|w| w.way == sp.way).unwrap().delay.from = DelayFrom::Measured(264);
    let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
    let mut h = H::new(port, Box::new(page), snap);
    h.click("Check the delay");
    h.click("Start ticks");
    assert!(h.has("0.26 s"));
    h.key(egui::Key::ArrowRight);
    assert!(h.has("0.27 s"));
    h.run(vec![Event::Key { key: egui::Key::ArrowLeft, pressed: true, repeat: false,
        physical_key: None, modifiers: egui::Modifiers::SHIFT }]);
    assert!(h.has("0.17 s"));
    h.click("0.01 s");
    assert!(h.has("0.16 s"));
    let longer = h.texts.iter().rfind(|t| t.text == "0.1 s").unwrap().rect.center();
    h.click_at(longer);
    assert!(h.has("0.26 s"));
    h.ctx.enable_accesskit();
    h.settle();
    let (_, slider) = h.tree.as_ref().unwrap().nodes.iter().find(|(_, n)|
        n.role() == egui::accesskit::Role::Slider && n.name() == Some("Delay")).unwrap();
    let track = bounds(slider);
    h.click_at(egui::pos2(track.right() - 2.0, track.center().y));
    assert!(h.has("3.00 s"));
    h.key(egui::Key::ArrowRight);
    assert!(h.has("3.00 s"));
    h.click("Done");
    assert!(h.has("Kitchen plays about 3.00 s after this PC."));
}

#[test]
fn delay_check_releases_the_audio_when_the_speaker_changes_or_the_check_expires() {
    use crate::model::situation::WayChoice;
    use std::time::Instant;
    for expired in [false, true] {
        let port = scripted(|_| ());
        let mut page = SpeakerOptions::new(port.clone(), "kitchen");
        let run = port.start_delay_check(1, WayChoice::Native, 200).unwrap();
        let audio = Arc::downgrade(&run.audio);
        page.check.phase = super::delay_check::Phase::Listening(run);
        if expired { page.check.preview_now = Some(Instant::now() + crate::delay::check::IDLE_LIMIT); }
        let mut h = H::new(port, Box::new(page), snap("kitchen-playing"));
        if !expired {
            assert!(h.has("Done"));
            h.snap = snap("pc-plain");
            h.settle();
        }
        assert!(!h.has("I hear no ticks"));
        assert!(audio.upgrade().is_none());
        assert!(h.asked.is_empty());
    }
}

#[test]
fn delay_check_stops_on_exit_and_no_ticks_offers_the_right_action() {
    for (scenario, realtime) in [("kitchen-playing", false), ("airplay-recovery", true)] {
        let mut h = speaker_in("kitchen", scenario, |_| ());
        h.click("Check the delay");
        h.click("Start ticks");
        assert!(h.has("I hear no ticks"));
        h.click("Close");
        assert!(!h.has("I hear no ticks"));
        h.click("Check the delay");
        h.click("Start ticks");
        h.view.hidden();
        h.settle();
        assert!(!h.has("I hear no ticks"));
        h.click("Check the delay");
        h.click("Start ticks");
        h.click("I hear no ticks");
        if realtime {
            assert!(h.asked.is_empty());
            assert!(h.has("Switch Kitchen back to AirPlay · Buffered?"));
            h.click("Back to AirPlay · Buffered");
            assert_eq!(h.asked, [Asked::Command(Command::ChooseWay { speaker: sid("kitchen"), way: crate::model::situation::WayChoice::AirPlaySteady })]);
        } else {
            assert_eq!(h.asked, [Asked::Open(Open::CantHear(Some(sid("kitchen"))))]);
        }
    }
    assert!(!speaker_in("office", "kitchen-playing", |_| ()).has("Check the delay"));
}

fn draw_confirmation(remove: bool, confirm: bool) -> Vec<Command> {
    use crate::shell::WindowContent;
    let port = scripted(|_| ());
    let snap = snap("kitchen-playing");
    let mut dialog = super::speaker::ConfirmSettings { id: sid("kitchen"), name: "Kitchen".into(), remove, focus_cancel: true, port: port.clone() };
    let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
    let mut commands = Vec::new();
    let mut pos = Pos2::ZERO;
    for frame in 0..5 {
        let mut input = preview::input(dialog.sizes().0, 1.0, frame as f64 * 0.05);
        if frame >= 2 {
            input.events.push(Event::PointerMoved(pos));
            if frame > 2 { input.events.push(Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: frame == 3, modifiers: Default::default() }); }
        }
        let out = ctx.run(input, |ctx| {
            dialog.show(ctx, &snap, &mut |a| if let crate::shell::Ask::Command(c) = a { commands.push(c); });
        });
        if frame == 1 {
            let focused = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).expect("Cancel has initial focus");
            let mut text = Vec::new(); for s in out.shapes { collect(&s.shape, s.clip_rect, &mut text); }
            assert!(focused.rect.contains(text.iter().find(|t| t.text == "Cancel").unwrap().rect.center()));
            if remove {
                assert!(text.iter().any(|t| t.text == "The sound moves to this PC."));
            } else {
                assert!(text.iter().any(|t| t.text.starts_with("Erases Kitchen’s pairing")));
                assert!(!text.iter().any(|t| t.text.contains("take it off the list")));
            }
            let label = if !confirm { "Cancel" } else if remove { "Remove" } else { "Reset" };
            pos = text.iter().find(|t| t.text == label).unwrap().rect.center();
        }
    }
    assert_eq!(port.acts(), if confirm { vec![Act::ClearSpeakerCredentials("kitchen".into())] } else { Vec::new() });
    commands
}

#[test]
fn reset_and_remove_only_act_after_confirmation() {
    assert!(draw_confirmation(false, false).is_empty());
    assert!(draw_confirmation(true, false).is_empty());
    assert_eq!(draw_confirmation(false, true), vec![Command::ResetSpeaker(sid("kitchen"))]);
    assert_eq!(draw_confirmation(true, true), vec![Command::RemoveSpeaker(sid("kitchen"))]);
}

#[test]
fn unavailable_settings_and_their_shortcut_link_are_hidden() {
    let port = scripted(|s| { s.general.shortcuts = None; s.general.play_calls = None; s.general.what_plays = None; s.general.language = None; });
    let h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("kitchen-playing"));
    for label in ["Keyboard shortcuts for the delay", "Use the speaker as the default communication device", "Send only selected apps to the speaker", "Language"] {
        assert!(!h.shows(label));
    }
    let h = H::new(port.clone(), Box::new(SpeakerOptions::new(port, "kitchen")), snap("kitchen-playing"));
    assert!(!h.shows("Keyboard shortcuts") && !h.shows("From the keyboard"));
}

#[test]
fn speaker_pages_keep_the_controls_in_reading_order() {
    for (id, scenario, first, closing) in [
        ("kitchen", "kitchen-playing", "Play a test chime", "Reset these settings…"),
        ("office", "kitchen-playing", "Switch to Office", "Reset these settings…"),
        ("kitchen", "pc-kitchen-playing-something-else", "Switch to Kitchen", "Reset these settings…"),
        ("garage", "kitchen-playing", "Search again", "Remove Garage…"),
        ("den", "pc-den-needs-code", "Enter the code…", "Reset these settings…"),
    ] {
        let mut h = speaker_in(id, scenario, |_| ());
        let mut y = -1.0;
        for label in [first, "Name in this app", "Delay", "Tone", "Volume limit", closing, "Technical details"] {
            let r = h.find(label).unwrap_or_else(|| panic!("{id}: {label}"));
            assert!(r.top() > y, "{id}: {label}"); y = r.top();
        }
        if id == "garage" {
            assert!(h.has("Reset these settings…") && !h.has("Play a test chime"));
            assert!(!h.shows("at a time.") && !h.shows("group them in the Sonos app"));
            h.click("Search again"); assert_eq!(h.acts(), vec![Act::SearchAgain]);
        } else if id == "office" {
            assert!(h.find("To play in more rooms, group them in the Sonos app. The group shows here as one row.").unwrap().bottom()
                <= h.find("Name in this app").unwrap().top());
            h.click(first);
            let row = h.snap.panel.list.rows.iter().find(|r| r.place == Place::Speaker(sid(id))).unwrap();
            assert_eq!(h.asked, vec![Asked::Command(row.command.clone().unwrap())]);
        }
        h.click(closing); assert!(h.asks().contains(&Asked::Dialog));
    }
}

#[test]
fn a_group_switch_keeps_its_destination_when_the_chime_wraps() {
    let h = speaker("living");
    let switch = h.find("Switch to Living Room + Dining Room").unwrap();
    let chime = h.find("Play a test chime").unwrap();
    assert!(switch.bottom() <= chime.top());
}

#[test]
fn a_busy_chime_asks_in_the_page_before_playing() {
    let mut h = speaker_in("kitchen", "pc-kitchen-playing-something-else", |_| ());
    h.click("Play a test chime");
    assert_eq!(h.asks(), vec![Asked::Command(Command::PlayChime { speaker: sid("kitchen"), confirmed: false })]);
    let mut scene = h.snap.scene.clone();
    scene.situation.confirm_in_panel = Some(crate::model::samples::shown(crate::model::situation::Confirm::ChimeBusy { speaker: sid("kitchen"), who: None }));
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("Kitchen is playing something else. A test chime stops it, and it may not start again by itself."));
    let yes = h.texts.iter().rfind(|t| t.text == "Play a test chime").unwrap().rect;
    h.click_at(yes.center());
    assert_eq!(h.asks(), vec![Asked::Command(Command::Confirm { seq: 7, yes: true })]);
}

#[test]
fn the_page_uses_the_panel_delay_commands_and_the_selected_ways_limits() {
    let mut h = speaker("kitchen");
    let crate::model::panel::About::Delay(d) = h.snap.panel.about.clone() else { panic!() };
    for (i,row) in d.rows.iter().enumerate() {
        for button in [&row.small, &row.large] {
            let r = h.texts.iter().filter(|t| t.text == button.label).nth(i).unwrap().rect;
            h.click_at(r.center()); assert_eq!(h.asks(), vec![Asked::Command(button.command.clone())]);
        }
    }
    let mut h = speaker_in("kitchen", "pc-plain", |_| ());
    h.click("AirPlay · Buffered");
    assert_eq!(h.asks(), vec![Asked::Command(Command::ChooseWay { speaker: sid("kitchen"), way: crate::model::situation::WayChoice::AirPlaySteady })]);
}

#[test]
fn exact_delay_sets_the_displayed_total_and_the_reply_reports_the_limit() {
    use crate::engine::place_driver::PlaceDriver;
    use crate::model::{Effect, Surface};
    let app = crate::app::App::for_tests();
    let mut driver = PlaceDriver::new(app.clone(), crate::platform::fake::FakePlatform::new().platform(),
        Default::default(), std::time::Instant::now());
    app.set_delay_to("kitchen", 150).unwrap();
    let mut h = speaker("kitchen");
    let refresh = |h: &mut H| {
        let status = app.delay_status_of("kitchen");
        let mut scene = h.snap.scene.clone();
        let kitchen = scene.speakers.iter_mut().find(|s| s.id == sid("kitchen")).unwrap();
        let way = kitchen.ways.iter_mut().find(|w| w.way == kitchen.way).unwrap();
        way.delay.own_ms = status.own_delay_ms;
        way.delay.change_ms = status.change_ms;
        let limits = status.limits.unwrap();
        way.range = crate::model::facts::DelayRange { max_removed_ms: limits.remove_ms, max_added_ms: limits.add_ms };
        h.snap = Arc::new(crate::model::view::view(scene, None, false, h.snap.version + 1));
        h.settle();
    };
    refresh(&mut h);
    for (target, expected_step, enter) in [("175", -25, false), ("99999", 1000, true)] {
        h.click("Type an exact delay…");
        let before = app.delay_status_of("kitchen");
        assert!(h.has(&before.delay_ms.to_string()));
        assert!(!h.view.holds_unused_text());
        h.type_text(target);
        assert!(h.has(target) && h.view.holds_unused_text(), "typing replaces the selected total");
        if enter {
            assert!(h.has("The nearest delay Kitchen can use is 1200 ms."));
            h.key(egui::Key::Enter);
            assert!(h.asks().is_empty() && h.has("1200"));
        }
        h.click("Set");
        let command = Command::ChangeDelay { speaker: sid("kitchen"), step: DelayStep::SetTotal(expected_step) };
        assert_eq!(h.asks(), vec![Asked::Command(command.clone())]);
        assert!(h.has("Type an exact delay…"));
        let Effect::Delay(reply) = driver.command(Surface::Panel, &command).unwrap() else { panic!("missing delay reply") };
        let upper = before.limits.unwrap().add_ms as i32;
        assert_eq!((reply.after_ms, reply.stopped_at_limit), (expected_step.min(upper), expected_step > upper));
        refresh(&mut h);
    }
    assert!(h.has("Kitchen can’t play with more delay than this."));
    h.click("Type an exact delay…");
    h.click("Use the default: 200 ms");
    let reset = Command::UseDefaultDelay(sid("kitchen"));
    assert_eq!(h.asks(), vec![Asked::Command(reset.clone())]);
    driver.command(Surface::Panel, &reset).unwrap();
    refresh(&mut h);
    assert!(h.has("Type an exact delay…") && !h.shows("Use the default"));
    h.click("Type an exact delay…");
    assert!(h.has("200") && !h.shows("Use the default"));
    app.request_shutdown();
}

#[test]
fn carried_delay_is_explained_on_its_speaker_page() {
    let mut h = speaker_in("kitchen", "airplay-carried", |_| ());
    assert!(h.has("Kitchen’s delay comes from a setting carried over from an earlier version."));
    h.click("Use the default delay");
    assert_eq!(h.asks(), vec![Asked::Command(Command::ResetCarriedDelay(sid("kitchen")))]);
}

#[test]
fn exact_delay_can_be_dismissed_and_is_hidden_for_a_fixed_way() {
    let mut h = speaker("kitchen");
    for escape in [true, false] {
        h.click("Type an exact delay…");
        h.type_text("125");
        if escape {
            h.key(egui::Key::Escape);
        } else {
            // Tab from the field to Set, then to the close button.
            h.key(egui::Key::Tab);
            h.key(egui::Key::Tab);
            h.key(egui::Key::Enter);
        }
        assert!(!h.has("Discard what you typed?"));
        assert!(h.asks().is_empty() && h.has("Type an exact delay…"));
    }
    let h = speaker_in("kitchen", "kitchen-fixed-way", |_| ());
    assert!(!h.has("Type an exact delay…") && !h.has("Set"));
}

#[test]
fn tone_name_and_speaker_commands() {
    let mut h = speaker("kitchen");
    h.click("Reset tone");
    assert_eq!(h.acts(), vec![Act::Tone("kitchen".into(), ToneAct::Flat)]);
    h.click("More tone controls…"); assert!(h.has("31 Hz"));
    h.click("Allow Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.51".into(), speaker: "kitchen".into(), until_close: false }]);
    h.click("Stop allowing Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::StopAllowing { address: "192.168.1.51".into(), speaker: "kitchen".into() }]);
    h.flip("Show song titles on Kitchen");
    assert_eq!(h.acts(), vec![Act::SongTitles("kitchen".into(), false)]);
    let label = h.find("Name in this app").unwrap();
    h.click_at(egui::pos2(label.left()+40.0,label.bottom()+20.0));
    h.type_text(" shelf"); h.key(egui::Key::Enter);
    assert!(matches!(h.acts().as_slice(), [Act::ShowAs(id, _)] if id == "kitchen"));
    assert!(h.has("Name changed"));
    h.click("Technical details"); assert!(h.shows("Connection:") && h.has("Copy"));
    h.click("Hide from the list"); assert_eq!(h.acts(), vec![Act::HideSpeaker("kitchen".into())]);
    let mut h = speaker_in("den", "pc-den-needs-code", |_| ());
    h.click("Enter the code…"); assert_eq!(h.asks(), vec![Asked::Open(Open::Pair(sid("den")))]);
}

#[test]
fn escape_cancels_a_speaker_rename() {
    let mut h = speaker("office");
    let old_name = h.port.speaker("office").unwrap().show_as;
    let label = h.find("Name in this app").unwrap();
    h.click_at(egui::pos2(label.left() + 40.0, label.bottom() + 20.0));
    h.key(egui::Key::End);
    h.type_text(" Audit");
    assert!(h.shows(" Audit"));
    h.key(egui::Key::Escape);
    let acts = h.acts();
    assert!(acts.is_empty(), "Escape while renaming Office: {acts:?}");
    assert_eq!(h.port.speaker("office").unwrap().show_as, old_name);
    assert!(!h.shows(" Audit"));
}

#[test]
fn escape_discards_both_page_names_before_going_back() {
    let port = scripted(|_| ());
    let ma = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    for (mut h, label) in [(speaker("office"), "Name in this app"), (ma, "Name in Music Assistant")] {
        let label = h.find(label).unwrap();
        h.click_at(egui::pos2(label.left() + 30.0, label.bottom() + 20.0));
        h.key(egui::Key::End);
        h.type_text(" draft");
        assert!(h.shows(" draft"));
        h.key(egui::Key::Escape);
        assert_eq!(h.asks(), [Asked::Back]);
        assert!(h.acts().is_empty());
        assert!(!h.shows(" draft"));
    }
}

#[test]
fn a_speakers_page_lists_its_refused_and_allowed_devices_in_the_checks_words() {
    let mut h = speaker("kitchen");
    // Refused beside Kitchen: said as Can't hear it? says it, with what
    // allowing does and the button.
    assert!(h.has(REFUSED_SUB) && h.shows("Once allowed, it can play the stream whenever Kitchen plays."));
    // A refusal beside no speaker belongs on the main Settings page.
    assert!(!h.shows("192.168.1.77"));
    let place = h.find(REFUSED_SUB).unwrap().top();
    h.click("Allow Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.51".into(), speaker: "kitchen".into(), until_close: false }]);
    // Allowed: listed so, in the same place, with the way to take it back.
    assert!(h.has(ALLOWED_SUB) && !h.has(REFUSED_SUB));
    assert!((h.find(ALLOWED_SUB).unwrap().top() - place).abs() < 1.0);
    assert!(!h.shows("within seconds"), "what to do next is said where it was allowed");
    h.click("Stop allowing Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::StopAllowing { address: "192.168.1.51".into(), speaker: "kitchen".into() }]);
    assert!(h.has(REFUSED_SUB) && !h.has(ALLOWED_SUB));
    // One refused on an earlier day says its day; another speaker's
    // refusal is on that speaker's page only.
    let set = |s: &mut State| {
        let refused = s.privacy.refused.as_mut().unwrap();
        let kitchen = || Some(("kitchen".to_string(), "Kitchen".to_string()));
        refused.push(Refused { part_of: false, temporary: false, name: None, address: "192.168.1.53".into(), at: Seen::Yesterday(crate::model::text::LocalTime::new(22, 10)), group_of: kitchen() });
        refused.push(Refused { part_of: false, temporary: false, name: None, address: "192.168.1.54".into(), at: Seen::On(Date { day: 3, month: 10 }), group_of: kitchen() });
        refused.push(Refused { part_of: false, temporary: false, name: None, address: "192.168.1.60".into(), at: at(21, 30), group_of: Some(("office".into(), "Office".into())) });
    };
    let listed = speaker_in("kitchen", "kitchen-playing", |s| {
        s.privacy.refused.as_mut().unwrap()[0].name = Some("Kitchen".into());
    });
    assert!(listed.has("A device at 192.168.1.51 tried to play the stream at 20:40 and wasn’t allowed."));
    assert!(listed.shows("Kitchen lists this device as part of its group."));
    let h = speaker_in("kitchen", "kitchen-playing", set);
    assert!(h.has("A device at 192.168.1.53 tried to play the stream yesterday at 22:10 and wasn’t allowed."));
    assert!(h.has("A device at 192.168.1.54 tried to play the stream on 3 October and wasn’t allowed."));
    assert!(h.has("Allow 192.168.1.53") && h.has("Allow 192.168.1.54") && !h.shows("192.168.1.60"));
    let h = speaker_in("office", "kitchen-playing", set);
    assert!(h.has("A device at 192.168.1.60 tried to play the stream at 21:30 and wasn’t allowed."));
    assert!(h.shows("whenever Office plays") && !h.shows("192.168.1.51") && !h.shows("192.168.1.53"));
    // Nothing asked: nothing said.
    let h = speaker_in("kitchen", "kitchen-playing", |s| s.privacy.refused = Some(Vec::new()));
    assert!(!h.shows("wasn’t allowed") && !h.shows("is allowed"));
}

#[test]
fn allowing_a_room_names_the_device_and_the_room_that_leads_its_group() {
    let set = |s: &mut State| {
        s.privacy.refused = Some(vec![Refused {
            part_of: false, temporary: false,
            name: Some("Dining Room".into()), address: "192.168.1.53".into(), at: at(20, 40),
            group_of: Some(("living".into(), "Living Room".into())),
        }]);
        s.playback.speaker = Some("Living Room + Dining Room".into());
        s.playback.group_leader = Some("Living Room".into());
        s.playback.turned_away = vec![turned_away(Some("Dining Room"), "192.168.1.53", at(20, 40))];
    };
    let port = scripted(set);
    let check = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("living-room-playing"));
    for mut h in [speaker_in("living", "living-room-playing", set), check] {
        assert!(h.shows("Allow it only if you recognize it as part of Living Room,") && h.shows("whenever Living Room plays."));
        h.click("Allow Dining Room");
        assert_eq!(h.acts(), [Act::Allow { address: "192.168.1.53".into(), speaker: "living".into(), until_close: false }]);
        assert!(h.has("Dining Room (192.168.1.53) is allowed to play the stream whenever Living Room plays."));
    }
}

#[test]
fn recording_each_shortcut_keeps_the_other_and_explains_rejected_keys() {
    use crate::platform::DelayKeys;
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("kitchen-playing"));
    let press = |key, modifiers| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
    assert!(h.has("Hold Shift with a shortcut to change the delay by 100 ms."));
    h.click_link_in("25 ms more delay", "Change…");
    assert_eq!(h.acts(), [Act::RecordShortcuts(true)]);
    h.run(vec![press(egui::Key::F9, egui::Modifiers::NONE)]);
    assert!(h.has("F9 needs Ctrl or Alt. Press other keys for 25 ms more delay… (Esc to cancel)"));
    h.key(egui::Key::Escape);
    assert_eq!(h.acts(), [Act::RecordShortcuts(false)]);
    assert!(h.asks().is_empty());
    assert_eq!(port.general().shortcuts.unwrap().add, DelayKeys::default().0[1]);

    h.click_link_in("25 ms less delay", "Change…");
    h.run(vec![press(egui::Key::ArrowDown, egui::Modifiers::CTRL)]);
    let mut expected = DelayKeys::default();
    expected.0[0] = vec!["Ctrl".into(), "Down".into()];
    assert_eq!(h.acts(), [Act::RecordShortcuts(true), Act::ShortcutKeys(expected.clone()), Act::RecordShortcuts(false)]);
    h.run(vec![Event::Key { key: egui::Key::ArrowDown, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::CTRL }]);
    h.settle();
    h.click_link_in("25 ms more delay", "Change…");
    h.run(vec![press(egui::Key::ArrowDown, egui::Modifiers::CTRL)]);
    assert!(h.has("Ctrl+Down is already the shortcut for 25 ms less delay. Press other keys for 25 ms more delay… (Esc to cancel)"));
    h.run(vec![press(egui::Key::ArrowUp, egui::Modifiers::CTRL)]);
    expected.0[1] = vec!["Ctrl".into(), "Up".into()];
    assert_eq!(h.acts(), [Act::RecordShortcuts(true), Act::ShortcutKeys(expected), Act::RecordShortcuts(false)]);
}

#[test]
fn a_saved_shortcut_has_its_registration_mark_at_once() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.click_link_in("25 ms less delay", "Change…");
    let left = h.find("Press the new keys for 25 ms less delay… (Esc to cancel)").unwrap().left();
    h.run(vec![Event::Key { key: egui::Key::ArrowDown, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL }]);
    h.settle();
    let line = h.texts.iter().find(|t| t.text.starts_with("25 ms less delay: Ctrl+Down")).unwrap();
    assert!(line.rect.left() > left);
}

#[test]
fn a_held_alt_left_stays_in_the_shortcut_recorder() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.click_link_in("25 ms less delay", "Change…");
    let key = |repeat| Event::Key {
        key: egui::Key::ArrowLeft, physical_key: None, pressed: true, repeat, modifiers: egui::Modifiers::ALT,
    };
    h.run(vec![key(false), key(true)]);
    h.run(vec![key(true)]);
    assert!(h.asks().is_empty());
    let mut expected = crate::platform::DelayKeys::default();
    expected.0[0] = vec!["Alt".into(), "Left".into()];
    assert_eq!(h.acts(), [Act::RecordShortcuts(true), Act::ShortcutKeys(expected), Act::RecordShortcuts(false)]);
}

#[test]
fn choosing_apps_hides_the_call_switch_and_keeps_its_value() {
    let port = scripted(|s| s.general.play_calls = Some(true));
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    let calls = "Use the speaker as the default communication device";
    let apps = "Send only selected apps to the speaker";
    assert!(h.has(calls));
    assert!(h.shows("Even with this off, a browser or call app using the usual output device plays on the speaker when you select it."));
    assert!(h.has(calls) && h.shows("With this on, only selected apps play on the speaker."));
    assert!(!h.shows("so Windows lists it"));
    h.flip(apps);
    assert!(!h.has(calls));
    assert!(h.has("With this on, only selected apps play on the speaker. Everything else plays on this PC. The speaker stays quiet until a selected app plays.") && h.has("Start the app you want to select and play something so Windows lists it. Set its output device in Windows to the one with “Stream To Speaker” in its name. Windows remembers your choice. Some apps need to restart before the change takes effect. To undo this, choose Default."));
    h.click("Select apps in Windows…");
    assert_eq!(h.asks(), [Asked::Open(Open::VolumeMixer)]);
    assert!(h.has("Windows shows no apps using the Stream To Speaker output device right now."));
    h.flip(apps);
    assert!(h.has(calls));
    assert_eq!(h.port.general().play_calls, Some(true));
    assert!(h.shows("Windows keeps each app’s output device."));
    h.click("Select apps in Windows…");
    assert_eq!(h.asks(), [Asked::Open(Open::VolumeMixer)]);
}

#[test]
fn popup_help_names_the_exceptions_when_popups_are_off() {
    let port = scripted(|s| s.general.notes_by_clock = false);
    let h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Pop-ups about a speaker that can’t play or an action you took can still appear. When Windows asks for quiet, the panel keeps the latest pop-up for you."));
}

#[test]
fn quitting_explains_the_silence_only_for_chosen_apps() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    let note = "Selected apps are silent whenever Stream To Speaker isn’t running.";
    assert!(!h.has(note));
    h.flip("Send only selected apps to the speaker");
    assert!(h.find(note).unwrap().bottom() <= h.find("Select apps in Windows…").unwrap().top());
    h.flip("Start when I sign in to Windows");
    assert!(h.has("Selected apps are silent whenever Stream To Speaker isn’t running. If it doesn’t start when you sign in to Windows, open it to hear them again."));
    h.click("Quit, leaving selected apps silent");
    assert_eq!(h.asks(), [Asked::Command(Command::Quit)]);
    h.flip("Send only selected apps to the speaker");
    assert!(!h.has(note));
}

#[test]
fn the_restricted_listening_choice_accounts_for_readers_on_this_pc() {
    use crate::user_config::ListeningMode::AlwaysBlock;
    let port = scripted(|s| s.privacy.mode = AlwaysBlock);
    let h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    let words: Vec<_> = h.texts.iter().skip_while(|t| t.text != "Always block it").skip(1)
        .take_while(|t| !t.text.contains("Music Assistant") && !t.text.contains("Control from your phone"))
        .map(|t| t.text.to_lowercase()).collect();
    assert!(words.iter().any(|s| s.contains("this pc") || s.contains("locally")),
        "restricted listener description omits this PC: {words:?}");
}

/// Settings tells someone to choose the app's output device in Windows only
/// while Windows has that device. While it is missing or turned off, the
/// same place says how to put it back, with the button that does. (The
/// pages that say it beside a speaker that plays, the welcome's last step
/// and *Can't hear it?*, don't show it then: with the device missing the
/// sound is on this PC.)
#[test]
fn the_step_that_names_the_windows_device_shows_only_while_it_is_there() {
    let pick = "Set its output device in Windows to the one with “Stream To Speaker” in its name.";
    let settings = |sample: &str| {
        let port = scripted(|s| s.general.what_plays = Some(WhatPlays::OnlySentApps));
        H::new(port.clone(), Box::new(SettingsView::new(port)), snap(sample))
    };
    let select = "Select apps in Windows…";
    let ordinary = settings("kitchen-playing");
    assert!(ordinary.shows(pick) && ordinary.has(select));
    for (sample, title, way_back, button, asked) in [
        ("repair-needed", "The Stream To Speaker output device is missing", "Repair puts it back; it needs administrator approval.",
            "Repair", Asked::Command(Command::RepairOutput)),
        ("repair-unavailable", "The Stream To Speaker output device is missing", "Reinstall the app to put it back.",
            "Open the download page", Asked::Open(Open::DownloadPage)),
        ("output-turned-off", "The Stream To Speaker output device is turned off in Windows", "Repair turns it back on.",
            "Repair", Asked::Command(Command::TurnOnOutput)),
    ] {
        let mut h = settings(sample);
        assert!(!h.shows(pick) && !h.has(select) && !h.shows("Turn it back on in Windows"), "{sample}");
        assert!(h.shows(title) && h.shows(way_back), "{sample}");
        // The line about an update, at the top of Settings, can have a button
        // of the same name: the one to press is under the note's title.
        let note = h.texts.iter().find(|t| t.text.contains(title)).unwrap().rect;
        let at = h.texts.iter().filter(|t| t.text == button).map(|t| t.rect).find(|r| r.top() >= note.bottom())
            .unwrap_or_else(|| panic!("{sample}: no {button:?} under the note")).center();
        h.click_at(at);
        assert_eq!(h.asks(), [asked], "{sample}");
    }
}

#[test]
fn listening_choices_are_visible_in_order_on_both_pages() {
    use crate::user_config::ListeningMode::*;
    let speaker = speaker_in("kitchen", "kitchen-playing", |_| ());
    let port = scripted(|_| ());
    let settings = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    for mut h in [speaker, settings] {
        let labels = ["When a device you didn’t pick plays the stream", "Let it play and tell me", "Always let it play", "Always block it"];
        for pair in labels.windows(2) { assert!(h.find(pair[0]).unwrap().top() < h.find(pair[1]).unwrap().top()); }
        assert!(h.shows("The stream is whatever is playing through Stream To Speaker."));
        h.click("Always block it");
        assert_eq!(h.acts(), [Act::ListeningMode(AlwaysBlock)], "choosing the displayed value explicitly");
        for (label, mode) in labels[1..].iter().zip([TellMe, AlwaysAllow, AlwaysBlock]) {
            h.click(label);
            assert_eq!(h.acts(), [Act::ListeningMode(mode)]);
        }
    }
    assert!(!speaker_in("office", "kitchen-playing", |_| ()).has("Let it play and tell me"));
    let mut h = speaker_in("kitchen", "kitchen-playing", |s| s.privacy.only_playing_unsaved = true);
    assert!(h.shows("Only the speaker you pick can play the stream now, but this change couldn’t be saved"));
    h.click("Save again");
    assert_eq!(h.acts(), [Act::SaveAgain]);
    assert!(!h.has("Save again"));
}

#[test]
fn a_press_on_a_refused_row_keeps_its_address_when_another_name_arrives() {
    let port = scripted(|s| s.privacy.refused.as_mut().unwrap()[0].name = Some("Kitchen".into()));
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("kitchen-playing"));
    let pos = h.find("Allow 192.168.1.51").unwrap().center();
    let button = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
    h.run(vec![Event::PointerMoved(pos), button(true)]);
    port.set(|s| {
        let rows = s.privacy.refused.as_mut().unwrap();
        let mut next = rows[0].clone();
        next.address = "192.168.1.90".into();
        rows.push(next);
    });
    h.run(vec![button(false)]);
    h.settle();
    assert_eq!(h.acts(), [Act::Allow { speaker: "kitchen".into(), address: "192.168.1.51".into(), until_close: false }]);
    assert!(h.has("Allow 192.168.1.90"));
}

#[test]
fn a_refused_device_of_an_earlier_day_says_which_day() {
    use crate::model::text::LocalTime;
    let row = |at: Seen| {
        let port = scripted(move |s| s.privacy.refused.as_mut().unwrap()[1].at = at);
        H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"))
    };
    // Today's goes by its time alone.
    let today = row(Seen::Today(LocalTime::new(21, 12)));
    let asked = |when: &str| format!("A device at 192.168.1.77 tried to play the stream {when} and wasn’t allowed.");
    assert!(today.shows(&asked("at 21:12")));
    assert!(row(Seen::Yesterday(LocalTime::new(22, 10))).shows(&asked("yesterday at 22:10")));
    assert!(row(Seen::On(Date { day: 3, month: 10 })).shows(&asked("on 3 October")));
}

#[test]
fn the_phone_link_is_revealed_for_one_visit_or_when_it_moves() {
    let port = scripted(|_| {});
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("pc-plain"));
    let link = port.privacy().phone.unwrap().link.unwrap();
    assert!(h.has("Copy link") && h.has("Make a new link") && !h.has(&link));
    h.click("Show the code and link");
    assert!(h.has(&link));
    h.click("Copy link");
    assert!(h.has("Copied"));
    h.view.hidden();
    h.settle();
    assert!(!h.has(&link));
    h.click("Make a new link");
    assert_eq!(h.acts(), [Act::NewLink]);
    assert!(h.has("Copy link") && h.has(&port.privacy().phone.unwrap().link.unwrap()));
    h.view.hidden();
    h.settle();
    assert!(!h.has(&port.privacy().phone.unwrap().link.unwrap()));
    h.flip("Control from your phone");
    assert!(!h.has("Copy link"));
    h.flip("Control from your phone");
    assert!(h.has(&port.privacy().phone.unwrap().link.unwrap()));

    let port = scripted(|s| s.privacy.phone.as_mut().unwrap().moved = Some("Moved".into()));
    let moved = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("pc-plain"));
    assert!(moved.has("Moved") && moved.has(&port.privacy().phone.unwrap().link.unwrap()));
}

#[test]
fn the_scripts_switch_discloses_that_scripts_can_read_speaker_addresses() {
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("pc-plain"));
    assert!(h.texts.iter().any(|t| {
        let line = t.text.to_lowercase();
        line.contains("script") && line.contains("speaker") && line.contains("address")
    }), "the scripts permission omits access to speaker addresses");
}

#[test]
fn allowed_device_rows_name_the_remaining_permission_in_each_listening_mode() {
    use crate::user_config::ListeningMode::*;
    for (mode, own, other, line) in [
        (AlwaysAllow, false, false, "“Always let it play” still lets"),
        (TellMe, false, false, "“Let it play and tell me” still lets"),
        (AlwaysBlock, true, false, "as the speaker you picked or a room grouped with it"),
        (AlwaysBlock, false, true, "still lets this device play the stream when Den plays"),
    ] {
        let port = scripted(|s| {
            s.privacy.mode = mode;
            let d = Allowed { address: "192.168.1.51".into(), name: Some("Sub".into()) };
            let permission = |id: &str, name: &str| ListeningPermission {
                speaker: id.into(), speaker_name: name.into(), device: d.clone(), scope: ListeningScope::Remembered, unsaved: false,
            };
            s.privacy.permissions = vec![permission("kitchen", "Kitchen")];
            if other { s.privacy.permissions.push(permission("den", "Den")); }
            if own { s.privacy.speaker_addresses.push(d.address.parse().unwrap()); }
        });
        let page = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
        assert!(page.shows(line), "{mode:?}: {line}");
    }
}

#[test]
fn stop_allowing_cuts_the_device_off_or_explains_its_remaining_access() {
    use crate::{app::App, settings::real::AppSettings, user_config::ListeningMode};
    let app = App::for_tests();
    let sub: std::net::IpAddr = "192.0.2.80".parse().unwrap();
    let _speaker = app.stream_gate.grant_beside("kitchen", [], []);
    app.set_listening_mode(ListeningMode::AlwaysBlock);
    app.allow_for("kitchen", sub, Some("Kitchen Sub".into()));
    app.set_listening_mode(ListeningMode::AlwaysAllow);
    let settings = Arc::new(AppSettings::new(app.clone()));
    let mut h = H::new(scripted(|_| ()), Box::new(SettingsView::new(settings)), snap("kitchen-playing"));
    let explains = |h: &H| h.texts.iter().any(|t| {
        t.text.contains("still") && (t.text.contains("play the stream") || t.text.contains("hear"))
    });
    // A qualified label or a different action can also avoid promising a cutoff.
    if let Some(label) = ["Stop allowing Kitchen Sub", "Stop allowing"].into_iter().find(|label| h.has(label)) {
        let before = explains(&h);
        h.click(label);
        assert!(before || explains(&h) || !app.stream_gate.snapshot().allows(sub),
            "Stop allowing leaves the device allowed without explaining why");
    }
}

#[test]
fn the_script_permission_describes_readable_data_and_controls_with_the_switch_on_or_off() {
    for on in [false, true] {
        let port = scripted(|s| s.privacy.api.as_mut().unwrap().on = on);
        let h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("pc-plain"));
        assert!(h.shows("switch speakers and change the volume and delay"));
        assert!(h.shows("read speaker names, addresses and device IDs, and see which speakers you added by address"));
    }
}

#[test]
fn replacing_the_scripts_key_explains_the_effect_before_and_afterwards() {
    let port = scripted(|_| {});
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("pc-plain"));
    assert!(h.shows("Scripts on this network can use a key"));
    h.flip("Let scripts and home automation control this app");
    assert!(h.shows("Scripts on this network can use a key") && h.shows("stops the old one working in every script"));
    h.click("Copy key");
    assert!(h.has("Copied"));
    let old = port.privacy().api.unwrap().key;
    h.click("Make a new key");
    assert_ne!(port.privacy().api.unwrap().key, old);
    assert!(h.has("Copy key"));
    assert!(h.has("Copy the new key into your scripts. The old key no longer works."));
    h.view.hidden();
    h.settle();
    assert!(!h.shows("Copy the new key"));
    port.set(|s| s.key_save_fails = true);
    let current = port.privacy().api.unwrap().key;
    h.click("Make a new key");
    assert_eq!(port.privacy().api.unwrap().key, current);
    assert!(h.has("The key couldn’t be replaced. Your scripts can still use the current key."));
}

/// Access closed that couldn't be saved, and scripts turned on with a key
/// that can't be read: each says what follows and has its one way out.
#[test]
fn unsaved_closings_and_an_unreadable_scripts_key_say_so_with_their_way_out() {
    let page = |set: fn(&mut State)| {
        let port = scripted(set);
        H::new(port.clone(), Box::new(SettingsView::new(port)), snap("pc-plain"))
    };
    let mut h = page(|s| s.privacy.only_playing_unsaved = true);
    assert!(h.shows("Only the speaker you pick can play the stream now, but this change couldn’t be saved"));
    h.click("Save again");
    assert_eq!(h.acts(), vec![Act::SaveAgain]);
    assert!(!h.shows("but this change couldn’t be saved"));
    let mut h = page(|s| s.privacy.api.as_mut().unwrap().off_unsaved = true);
    assert!(h.shows("Scripts can’t control this app now."));
    h.click("Save again");
    assert_eq!(h.acts(), vec![Act::SaveAgain]);
    let mut h = page(|s| {
        let p = s.privacy.phone.as_mut().unwrap();
        (p.on, p.link, p.off_unsaved) = (false, None, true);
    });
    assert!(h.shows("Control from your phone is off now, but this change couldn’t be saved: after a restart, the phone link would work again."));
    h.click("Save again");
    assert_eq!(h.acts(), vec![Act::SaveAgain]);
    let mut h = page(|s| {
        let p = s.privacy.phone.as_mut().unwrap();
        (p.moved, p.moved_unsaved) = (Some("This link is new: the app listens on another port now.".into()), true);
    });
    h.click("Save again");
    assert_eq!(h.acts(), vec![Act::SaveAgain]);
    let mut h = page(|s| {
        let a = s.privacy.api.as_mut().unwrap();
        (a.on, a.key) = (true, None);
    });
    assert!(h.shows("Scripts can’t control this app now: the key saved for them can’t be read. Make a new key, then put it in your scripts."));
    assert!(!h.has("Copy key"));
    h.click("Make a new key");
    assert_eq!(h.acts(), vec![Act::NewKey]);
    assert!(h.has("Copy key") && h.has("Copy the new key into your scripts. The old key no longer works."));
    assert!(!h.shows("Scripts can’t control this app now"));
}

#[test]
fn each_settings_switch_changes_its_own_field() {
    let port = scripted(|s| { s.general.shortcuts.as_mut().unwrap().on = false; s.ma.offer = Some(false); });
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    for label in ["Guides", "…and go back to the speaker I was using", "Bring the sound back to this PC when a speaker stops responding",
        "Tell me when sound leaves the place I chose", "Start Stream To Speaker when I sign in", "Offer this PC to Music Assistant"] {
        assert!(!h.has(label));
    }
    for (label, act) in [
        ("Keyboard shortcuts for the delay", Act::Shortcuts(true)),
        ("Control from your phone", Act::Phone(false)),
        ("Use the speaker as the default communication device", Act::PlayCalls(true)),
        ("Send only selected apps to the speaker", Act::WhatPlays(WhatPlays::OnlySentApps)),
        ("Start when I sign in to Windows", Act::StartAtSignIn(false)),
        ("Switch back to this PC after 30 minutes with nothing playing", Act::SwitchBackAfterQuiet(true)),
        ("Show pop-ups about where the sound is playing", Act::NotesByClock(false)),
        ("Let Music Assistant play this PC’s sound", Act::OfferToMa(true)),
        ("Let scripts and home automation control this app", Act::Api(true)),
    ] {
        let mut expected = h.port.state();
        match &act {
            Act::Shortcuts(v) => expected.general.shortcuts.as_mut().unwrap().on = *v,
            Act::Phone(v) => { let p = expected.privacy.phone.as_mut().unwrap(); p.on = *v; p.link = None; }
            Act::PlayCalls(v) => expected.general.play_calls = Some(*v),
            Act::WhatPlays(v) => expected.general.what_plays = Some(*v),
            Act::StartAtSignIn(v) => expected.general.start_at_sign_in = Some(Ok(*v)),
            Act::SwitchBackAfterQuiet(v) => expected.general.switch_back_after_quiet = *v,
            Act::NotesByClock(v) => expected.general.notes_by_clock = *v,
            Act::OfferToMa(v) => expected.ma.offer = Some(*v),
            Act::Api(v) => expected.privacy.api.as_mut().unwrap().on = *v,
            _ => unreachable!(),
        }
        h.flip(label); assert_eq!(h.acts(), vec![act], "{label}");
        let actual = h.port.state();
        assert_eq!((actual.general, actual.privacy, actual.ma), (expected.general, expected.privacy, expected.ma));
    }
    assert_eq!(h.asks(), vec![Asked::Open(Open::MusicAssistantSettings)]);
    // This app opens the page that has the update: the line doesn't call
    // it ready to install, and the button says where it leads.
    assert!(h.has("Version 0.2.1 is available.") && !h.shows("ready to install"));
    h.click("Open the download page"); assert_eq!(h.acts(), vec![Act::WhatsNew]);
    h.click("Report a problem"); assert_eq!(h.asks(), vec![Asked::Dialog]);
    h.click("About"); assert_eq!(h.asks(), vec![Asked::View("About".into())]);
    h.click("Quit, leaving selected apps silent");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Quit)]);
}

#[test]
fn clicking_the_start_at_sign_in_label_toggles_the_setting() {
    let port = scripted(|s| s.general.start_at_sign_in = Some(Ok(true)));
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.click("Start when I sign in to Windows");
    let acts = h.acts();
    assert_eq!(acts, [Act::StartAtSignIn(false)], "Clicking the sign-in label sent {acts:?}");
}

#[test]
fn each_switch_row_has_one_target_covering_its_label_and_switch() {
    use egui::accesskit::Role;
    let p = scripted(|_| ());
    let page = |v: Box<dyn crate::shell::ViewContent>| H::new(p.clone(), v, snap("kitchen-playing"));
    let main = page(Box::new(advanced_view(p.clone(), false)));
    let missing = page(Box::new(MissingView::new(p.clone())));
    let about = page(Box::new(super::AboutView::new(p.clone())));
    let ma = page(Box::new(MusicAssistantView::new(p.clone())));
    let welcome = welcome_page(snap("kitchen-welcome-done"));
    for mut h in [main, missing, about, ma, welcome, speaker("kitchen")] {
        h.ctx.enable_accesskit();
        h.settle();
        let tree = h.tree.as_ref().unwrap();
        let mut checked = 0;
        for text in &h.texts {
            let nodes: Vec<_> = tree.nodes.iter().filter(|(_, n)| n.role() == Role::CheckBox
                && n.name() == Some(text.text.as_str())).collect();
            if nodes.is_empty() { continue; }
            assert_eq!(nodes.len(), 1, "{}", text.text);
            let target = bounds(&nodes[0].1);
            assert!(target.contains(text.rect.center()), "label {} outside {target:?}", text.text);
            assert!(target.contains(egui::pos2(h.width - 36.0, target.center().y)), "switch {}", text.text);
            checked += 1;
        }
        assert!(checked > 0, "no labeled switch on {}", h.view.bar(&h.snap).title);
    }
}

#[test]
fn speaker_missing_adds_by_address_in_place() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone())), snap("kitchen-playing"));
    assert_eq!(h.acts(), vec![Act::ResetProbe], "a new search when it opens");
    let field = h.find("Speaker’s address").unwrap();
    h.click_at(field.center());
    h.type_text("192.168.20.40");
    h.click("Add");
    assert_eq!(h.acts(), vec![Act::Find { address: "192.168.20.40".into(), name: String::new() }]);
    assert!(h.shows("Checking 192.168.20.40…"));
    // Found one way: added at once.
    port.set(|s| {
        s.probe = Probe::Found {
            address: "192.168.20.40".into(),
            ways: vec![Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay }],
        }
    });
    h.settle();
    assert_eq!(h.acts(), vec![Act::AddFound { way: Way::AirPlay, name: "Garage".into() }]);
    assert!(h.shows("Added Garage."));
    // Two ways: which one, then *Add*.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("192.168.20.40")), snap("kitchen-playing"));
    h.acts();
    port.set(|s| {
        s.probe = Probe::Found {
            address: "192.168.20.40".into(),
            ways: vec![
                Found { name: "Garage".into(), kind: SpeakerKind::Sonos, delay_ms: 200, way: Way::Upnp },
                Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay },
            ],
        }
    });
    h.settle();
    assert!(h.acts().is_empty(), "nothing added before the person picks");
    h.click("AirPlay");
    h.click("Add Garage");
    assert_eq!(h.acts(), vec![Act::AddFound { way: Way::AirPlay, name: "Garage".into() }]);
    assert!(!h.view.holds_unused_text(), "added: nothing is left to lose");
    // Nothing answered: the address typed keeps the view open.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("192.168.1.20")), snap("kitchen-playing"));
    h.click("Add");
    port.set(|s| s.probe = Probe::Nothing { address: "192.168.1.20".into() });
    h.settle();
    assert!(h.shows("The app couldn’t identify a speaker at 192.168.1.20."));
    assert!(h.view.holds_unused_text(), "an address typed and not added keeps the view");
}

#[test]
fn speaker_missing_says_what_a_pair_waiting_for_a_homepod_is_and_what_to_do() {
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(MissingView::new(port.clone())), snap("kitchen-pairs"));
    assert!(h.has("Only 1 of Bedroom’s 2 HomePods is found."));
    assert!(h.shows("Bedroom is a HomePod stereo pair: two HomePods that play as one.") && h.shows("the other HomePod is plugged in"));
    assert!(h.shows("ungroup the pair in the Home app"));
    // Supported speakers include HomePods. The instructions for a missing
    // member appear only while a pair is waiting.
    let h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("AirPlay speakers such as HomePods and Apple TVs."));
    assert!(!h.shows("HomePods is found.") && !h.shows("the other HomePod is plugged in") && !h.shows("ungroup the pair"));
    // The pair's own page leads there instead of offering a switch that
    // can't work yet.
    let mut h = speaker_in("bedroom", "kitchen-pairs", |_| ());
    assert!(h.has("Search again") && !h.has("Switch to Bedroom") && !h.has("Switch"));
    h.click("Why?");
    assert_eq!(h.asks(), vec![Asked::Open(Open::SpeakerMissing(Some(sid("bedroom"))))]);
}

#[test]
fn the_discovery_check_explains_why_search_is_off() {
    let port = scripted(|_| ());
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.search.phase = crate::model::facts::SearchPhase::Off;
    let h = H::new(port.clone(), Box::new(MissingView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Not searching for speakers: speaker search was turned off when the app was started."));
    assert!(!h.shows("Searching on") && !h.has("Search again") && h.has("Add a speaker by its address"));
}

#[test]
fn the_discovery_check_cautions_about_a_public_network() {
    // A private network is said as found, and nothing is said of Windows
    // Firewall, which the app doesn't read.
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Windows treats “HomeNet” as a private network.") && !h.shows("Firewall"));
    // A public one is a caution, with the way to Windows' page for it.
    let port = scripted(|s| s.discovery.lines = vec![FindLine::Profile { network: "HomeNet".into(), private: false }]);
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Windows treats “HomeNet” as a public network."));
    assert!(h.shows("Windows Firewall lets in only devices on this PC’s subnet: speakers on another subnet can’t reach this PC.") && h.shows("choose Private network."));
    h.click("Open network settings");
    assert_eq!(h.asks(), vec![Asked::Open(Open::NetworkSettings)]);
    assert_eq!(h.acts(), [Act::ResetProbe]);
}

#[test]
fn a_search_reports_its_progress_and_lists_the_visible_rooms() {
    let port = scripted(|_| ());
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.search.searching = true;
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
    h.acts();
    assert!(h.has("Searching for speakers…"));
    let listed = h.snap.panel.list.rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>().join(", ");
    assert!(h.has(&format!("In the list now: {listed}.")));
    h.click("Search again");
    assert!(h.acts().is_empty());
    scene.search.searching = false;
    scene.speakers.clear();
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("No network speakers in the list yet.") && !h.has("Searching for speakers…"));
    h.click("Search again");
    assert_eq!(h.acts(), [Act::SearchAgain]);
    h.port.set(|s| s.speakers.networks.as_mut().unwrap().looking = Looking::On(Vec::new()));
    h.settle();
    assert!(h.has("Not searching: this PC isn’t connected to a network."));
    assert!(!h.has("Search again") && !h.has("Search all networks"));
}

#[test]
fn a_search_lists_rooms_when_only_airplay_discovery_is_on() {
    let port = scripted(|s| s.speakers.networks = None);
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.speakers.retain(|s| s.id == sid("bedroom"));
    scene.search.searching = true;
    let h = H::new(port.clone(), Box::new(MissingView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Searching for speakers…") && h.has("In the list now: Bedroom."));
    assert!(!h.has("Search again"));
}

#[test]
fn speaker_missing_opens_at_the_network_choice_in_a_short_window() {
    let port = scripted(|_| ());
    let snapshot = snap("kitchen-pairs");
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone())), snapshot.clone());
    h.vs.cap = Some(190.0);
    h.settle();
    let visible = |h: &H| h.find("All networks").is_some_and(|r| r.height() > 10.0 && r.bottom() <= 190.0);
    assert!(!visible(&h));
    h.view = SettingsViews::new(port).view(&Open::SearchNetworks, &snapshot).unwrap();
    for _ in 0..12 { h.run(vec![]); }
    assert!(visible(&h));
}

#[test]
fn escape_dismisses_the_network_choices_and_returns_to_the_field() {
    let mut outcomes = Vec::new();
    for opened_with in ["Enter", "click"] {
        let port = scripted(|_| ());
        let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
        h.vs.cap = Some(900.0);
        h.ctx.enable_accesskit();
        h.settle();
        let combo = h.tree.as_ref().unwrap().nodes.iter()
            .find(|(_, n)| n.role() == egui::accesskit::Role::ComboBox && n.name().unwrap_or("").starts_with("Search for speakers on"))
            .unwrap().0;
        if opened_with == "Enter" {
            for _ in 0..40 {
                if h.tree.as_ref().unwrap().focus == combo { break; }
                h.key(egui::Key::Tab);
            }
            assert_eq!(h.tree.as_ref().unwrap().focus, combo);
            h.key(egui::Key::Enter);
        } else {
            h.click("All networks");
        }
        assert!(h.ctx.memory(|m| m.any_popup_open()));
        h.key(egui::Key::ArrowDown);
        h.acts(); // Opening Speaker missing resets its address probe.
        h.key(egui::Key::Escape);
        assert!(!h.ctx.memory(|m| m.any_popup_open()));
        assert!(h.acts().is_empty());
        let tree = h.tree.as_ref().unwrap();
        let focus = if tree.focus == combo { "network field" } else if h.ctx.memory(|m| m.focused().is_none()) { "none" }
            else { "another control" };
        outcomes.push((opened_with, h.asks(), focus));
    }
    assert!(outcomes.iter().all(|(_, asks, focus)| asks.is_empty() && *focus == "network field"),
        "After Escape (opened with, page requests, keyboard focus): {outcomes:?}");
}

#[test]
fn every_dropdown_on_a_page_returns_focus_after_escape() {
    use egui::accesskit::Role;
    let p = scripted(|_| ());
    let settings = H::new(p.clone(), Box::new(advanced_view(p.clone(), false)), snap("kitchen-playing"));
    let missing = H::new(p.clone(), Box::new(MissingView::new(p.clone()).by_hand()), snap("kitchen-playing"));
    let mut tone = speaker("kitchen");
    tone.click("More tone controls…");
    for mut h in [settings, missing, tone] {
        h.ctx.enable_accesskit();
        h.settle();
        let fields: Vec<_> = h.tree.as_ref().unwrap().nodes.iter().filter(|(_, n)| n.role() == Role::ComboBox)
            .map(|(id, n)| (*id, bounds(n).center(), n.name().unwrap_or_default().to_owned())).collect();
        assert!(!fields.is_empty());
        h.acts();
        for (id, pos, name) in fields {
            h.click_at(pos);
            assert!(h.ctx.memory(|m| m.any_popup_open()), "{name}");
            h.key(egui::Key::Escape);
            assert!(!h.ctx.memory(|m| m.any_popup_open()), "{name}");
            assert!(h.acts().is_empty() && h.asks().is_empty(), "{name}");
            assert_eq!(h.tree.as_ref().unwrap().focus, id, "{name}");
        }
    }
}

#[test]
fn speaker_missing_checks_the_network_and_hidden_rooms_before_other_ways() {
    let port = scripted(|s| {
        let mut tv = s.speakers.hidden[0].clone();
        tv.id = "guest".into();
        tv.name = "Guest Room TV".into();
        tv.presence = Presence::CantPlay;
        s.speakers.speakers.push(tv);
    });
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
    h.acts();
    assert!(h.has("Searching on Wi-Fi “HomeNet” and Ethernet 2"), "no count of speakers");
    assert!(h.find("Hidden speakers").unwrap().bottom() < h.find("Have a different kind of speaker?").unwrap().top());
    h.click("Search again");
    h.click("Show");
    h.flip("Use Sendspin speakers");
    assert_eq!(h.acts(), vec![Act::SearchAgain, Act::ShowSpeaker("neighbour".into()), Act::SendspinSpeakers(true)]);
    assert!(h.has("Guest Room TV") && h.shows("This app can’t use the AirPlay connection this speaker offers."));
    h.click("All networks");
    h.click("Ethernet 2");
    assert_eq!(h.acts(), vec![Act::LookOn(Some("eth2".into()))]);
    assert!(h.find("Set up Music Assistant").unwrap().bottom() < h.find("Add a speaker by its address").unwrap().top());
    h.click("Set up Music Assistant");
    assert_eq!(h.asks(), [Asked::Open(Open::MusicAssistantSettings)]);
    h.port.set(|s| s.speakers.sendspin = None);
    h.settle();
    assert!(!h.has("Set up Music Assistant"));
    assert!(!h.has("Check the speaker search"));
}

#[test]
fn silence_explains_how_to_start_each_available_source() {
    for (sample, line) in [
        ("apps-panel-playing", "Play something in one of your selected apps, or play a test chime on Kitchen."),
        ("kitchen-playing", "Play something on this PC, or play a test chime on Kitchen."),
        ("music-assistant-not-connected", "Play something on this PC."),
    ] {
        let port = scripted(|s| s.playback.playing = Some(Err(None)));
        let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap(sample));
        if sample == "apps-panel-playing" {
            assert!(h.shows("Some apps need to restart before the change takes effect."));
            h.click("Select apps in Windows…");
            assert_eq!(h.asks(), [Asked::Open(Open::VolumeMixer)]);
        }
        assert!(h.has(line), "{sample}");
        assert!(h.has("This check continues when something plays.") && !h.shows("first broken step"));
    }
    let mut scene = snap("music-assistant-not-connected").scene.clone();
    scene.situation.only_some_apps = true;
    let port = scripted(|s| s.playback.playing = Some(Err(None)));
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Play something in one of your selected apps."));
    let port = h.port.clone();
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("apps-panel-playing"));
    assert!(h.has("Windows shows Music using the Stream To Speaker output device now."));
    let mut scene = h.snap.scene.clone();
    scene.situation.standing.retain(|s| !matches!(s, crate::model::situation::Standing::OnlySomeApps { .. }));
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(!h.shows("using the Stream To Speaker output device now"));
}

#[test]
fn cant_hear_says_what_the_panel_says_while_the_app_connects_by_itself() {
    let not_connected = || {
        scripted(|s| {
            s.playback.connected = Some(Err(()));
            s.playback.taking = None;
            s.playback.volume = None;
        })
    };
    // Connecting because sound started: no fault, and nothing to press.
    let port = not_connected();
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-connecting"));
    assert!(h.has("Connecting to Kitchen…") && !h.has("Not connected.") && !h.has("Connect") && !h.has("Play on Kitchen"));
    // A step the app is still working on isn't a broken one.
    assert!(h.shows("This check updates by itself as things change.") && !h.shows("first broken step"));
    // Trying again after the speaker stopped responding: the panel's line
    // under it.
    let port = not_connected();
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-not-responding-trying"));
    assert!(h.has("Connecting to Kitchen…") && h.shows("Not responding. Trying again…"));
    assert!(!h.has("Not connected.") && !h.has("Connect") && !h.has("Play on Kitchen"));
    // Music Assistant picked a moment ago, its server not connected yet:
    // the app is still waiting for it, so the step says that, and not yet
    // that Music Assistant isn't connected.
    let port = scripted(|s| {
        s.playback.speaker = Some("Music Assistant".into());
        s.playback.connected = Some(Err(()));
        s.playback.server_away = true;
        s.playback.taking = None;
        s.playback.volume = None;
    });
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-connecting"));
    assert!(h.has("Connecting to Music Assistant…"));
    assert!(!h.has("Music Assistant isn’t connected.") && !h.has("How to connect it") && !h.has("Connect") && !h.has("Play on Music Assistant"));
    // Nothing under way: the step is broken, and the button that connects
    // is its fix. It names the speaker.
    let port = not_connected();
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port.clone())), snap("kitchen-playing"));
    assert!(h.has("Not connected.") && !h.has("Connect"));
    h.click("Play on Kitchen");
    assert_eq!(port.acts(), vec![Act::Reconnect]);
}

const DRIVER_LOG: &str = r"D:\My apps\Stream To Speaker\logs\reinstall-driver-0123456789abcdef0123456789abcdef.log";

/// Installing the sound driver again, in each of its states, as *Can't hear
/// it?* says it.
pub(in crate::settings) fn driver_again_states() -> Vec<DriverAgain> {
    use crate::platform::{Reinstall, ReinstallFailure::*};
    let mut states = vec![DriverAgain::Ready, DriverAgain::Asking, DriverAgain::Running,
        DriverAgain::Ended(Reinstall::Done { restart: false }), DriverAgain::Ended(Reinstall::Done { restart: true }),
        DriverAgain::Ended(Reinstall::NotApproved)];
    states.extend([Files, FilesChanged, NoRecord, NotAccepted, TestSigning, Device, NotStarted, NoOutput, OutputOff, Busy, Other(None), Other(Some(DRIVER_LOG.into()))]
        .map(|why| DriverAgain::Ended(Reinstall::Failed(why))));
    states
}

#[test]
fn the_driver_is_not_offered_when_no_speaker_was_chosen() {
    let port = scripted(|s| s.playback.speaker = None);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("pc-plain"));
    assert!(!h.has("Reinstall the sound driver"));
}

#[test]
fn cant_hear_offers_to_install_the_sound_driver_again_and_says_what_happened() {
    use crate::platform::{Reinstall, ReinstallFailure};
    // Before the click: what it may help with, and what it costs.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port.clone())), snap("kitchen-playing"));
    assert!(h.has("If the sound still doesn’t reach the speaker, reinstalling the app’s sound driver may help. \
        Windows asks for administrator approval first; then, for a moment, the speaker goes quiet and your sound may play on this PC instead."));
    h.click("Reinstall the sound driver");
    assert_eq!(h.acts(), vec![Act::ReinstallDriver]);
    assert!(h.has("Windows is asking for administrator approval to reinstall the sound driver."));
    assert!(!h.has("Reinstall the sound driver"), "no second try while one runs");
    port.set(|s| s.driver_again = DriverAgain::Running);
    h.settle();
    assert!(h.has("Reinstalling the sound driver… For a moment the speaker goes quiet, and your sound may play on this PC instead."));
    let log_detail = format!("The details are in {DRIVER_LOG}. Restarting the PC and trying again may help.");
    for (end, said, detail) in [
        (Reinstall::Done { restart: false }, "The sound driver was reinstalled.", None),
        (Reinstall::Done { restart: true }, "The sound driver was reinstalled. Windows must restart before it runs.", None),
        (Reinstall::NotApproved, "Reinstalling the sound driver needs administrator approval, and it wasn’t given.", None),
        (Reinstall::from_exit_code(28, None), "Reinstalling the sound driver didn’t work.",
            Some("Some of the app’s files have changed since Setup installed them. For safety, the app didn’t run them as administrator. Run Setup again to put them back.")),
        (Reinstall::from_exit_code(29, None), "Reinstalling the sound driver didn’t work.",
            Some("This copy of the app was installed without Setup or with an older Setup. Run the current Setup to be able to reinstall the sound driver here.")),
        (Reinstall::Failed(ReinstallFailure::Files), "Reinstalling the sound driver didn’t work.",
            Some("Some of the app’s files are missing from its folder, so nothing was run. Install the app again.")),
        (Reinstall::Failed(ReinstallFailure::NoOutput), "Reinstalling the sound driver didn’t work.",
            Some("Windows doesn’t show the Stream To Speaker output device. Restarting the PC may help; if not, report the problem.")),
        (Reinstall::Failed(ReinstallFailure::Busy), "Reinstalling the sound driver didn’t work.",
            Some("The app is already repairing the Stream To Speaker output device. Try again when the repair has finished.")),
        (Reinstall::Failed(ReinstallFailure::Other(Some(DRIVER_LOG.into()))), "Reinstalling the sound driver didn’t work.", Some(log_detail.as_str())),
        (Reinstall::Failed(ReinstallFailure::Other(None)), "Reinstalling the sound driver didn’t work.",
            Some("Restarting the PC and trying again may help.")),
    ] {
        port.set(|s| s.driver_again = DriverAgain::Ended(end.clone()));
        h.settle();
        assert!(h.has(said), "{end:?}");
        if let Some(detail) = detail {
            assert!(h.has(detail), "{end:?}");
        }
        assert!(h.has("Reinstall the sound driver"), "{end:?}");
        // What running Setup puts right comes with the way to Setup.
        let needs_setup = matches!(end, Reinstall::Failed(ReinstallFailure::FilesChanged | ReinstallFailure::NoRecord));
        assert_eq!(h.has("Open the download page"), needs_setup, "{end:?}");
    }
    h.view.hidden();
    h.settle();
    assert!(h.has("Reinstall the sound driver"));
    assert!(!h.has("Reinstalling the sound driver didn’t work."));
    // Where this copy can't (a file it takes is missing beside it), nothing
    // is offered.
    let port = scripted(|s| s.driver_again = DriverAgain::Off);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(!h.shows("sound driver"));
}

#[test]
fn cant_hear_offers_the_one_fix_of_the_first_broken_step() {
    let port = scripted(|s| s.playback.volume = Some(Err(Volume::Muted)));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(!h.has("Reinstall the sound driver"));
    h.click("Unmute");
    assert_eq!(h.asks(), vec![Asked::Command(Command::SetMuted { owner: VolumeOwner::Speaker(crate::model::samples::kitchen()), muted: false })]);
    // The level sent to Music Assistant is the app's own to set.
    let port = scripted(|s| s.playback.volume = Some(Err(Volume::Zero)));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-playing"));
    h.click("Set to 20");
    assert_eq!(h.asks(), vec![Asked::Command(Command::SetVolume { owner: VolumeOwner::MusicAssistant, level: 20 })]);
    let port = scripted(|s| s.playback.volume = Some(Err(Volume::Muted)));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-playing"));
    h.click("Unmute");
    assert_eq!(h.asks(), vec![Asked::Command(Command::SetMuted { owner: VolumeOwner::MusicAssistant, muted: false })]);
    // With every step good, a test chime is offered where the place can
    // play one: Music Assistant can while it plays this PC's sound.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-playing"));
    assert!(h.shows("Everything this PC can check looks right.") && h.has("Report a problem"));
    h.click("Play a test chime");
    assert_eq!(h.asks(), vec![Asked::Command(Command::PlayTestSound(SpeakerId::music_assistant()))]);
    // Nothing plays: a chime is the way to make a sound, where the place
    // can play one. Music Assistant with no server connected can't.
    let nothing = |s: &mut State| {
        s.playback.playing = Some(Err(None));
        s.playback.windows = None;
        s.playback.connected = None;
        s.playback.taking = None;
        s.playback.volume = None;
    };
    let port = scripted(nothing);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Nothing on this PC is playing right now.") && h.has("Play a test chime"));
    let port = scripted(nothing);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-not-connected"));
    assert!(h.has("Nothing on this PC is playing right now.") && !h.has("Play a test chime"));
    // Music Assistant with no server connected, while sound is sent: said
    // in the panel's words, with its page in place of a Connect button.
    let port = scripted(|s| {
        s.playback.speaker = Some("Music Assistant".into());
        s.playback.connected = Some(Err(()));
        s.playback.server_away = true;
        s.playback.taking = None;
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-not-connected"));
    assert!(h.has("Music Assistant isn’t connected.") && h.has("This PC’s sound isn’t heard until it connects."));
    assert!(!h.has("Connect") && !h.has("Play on Music Assistant") && !h.shows("Connected to") && !h.has("Not connected."));
    assert!(h.shows("It checks no further than the first broken step."));
    h.click("How to connect it");
    assert_eq!(h.asks(), vec![Asked::Open(Open::MusicAssistantSettings)]);
    // The app can't read the sound Windows sends it: said, with the way
    // to hear the sound meanwhile, and the check ends there.
    let port = scripted(|s| {
        s.playback.windows = Some(Err(WindowsSends::InputLost));
        s.playback.connected = None;
        s.playback.taking = None;
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Reinstall the sound driver"));
    assert!(h.has("Stream To Speaker can’t get this PC’s sound.") && h.has("It keeps trying. Kitchen is silent meanwhile."));
    assert!(!h.shows("Connected to") && !h.shows("Everything this PC can check looks right."));
    h.click("Switch to this PC");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Switch { place: crate::model::state::Place::ThisPc, way: None })]);
    // An app that stayed on another output while the rest plays on the
    // speaker: a remark with the same ways out, and the check goes on.
    let port = scripted(|s| {
        s.playback.windows = Some(Ok(WindowsSends::AppsElsewhere(vec![("Chrome".into(), "Speakers".into())])));
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-except-an-app"));
    assert!(h.has("Chrome is playing on this PC’s Speakers."));
    assert!(h.has("Connected to Kitchen.") && h.has("Kitchen is getting the sound.") && h.shows("32, not muted"));
    assert!(h.shows("This check updates by itself as things change.") && !h.shows("first broken step"), "a remark isn't a broken step");
    assert!(!h.shows("Everything this PC can check looks right."), "something was found");
    h.click("Set Chrome’s output device in Windows…");
    assert_eq!(h.asks(), vec![Asked::Open(Open::VolumeMixer)]);
    // An app that stayed on one of this PC's own outputs: the line says
    // which one, and that it isn't the speaker.
    let port = scripted(|s| {
        s.playback.playing = Some(Ok(Some("Chrome".into())));
        s.playback.windows = Some(Err(WindowsSends::AppsElsewhere(vec![("Chrome".into(), "Speakers".into())])));
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Chrome is playing on this PC’s Speakers."));
    assert!(h.shows("Set Chrome’s output device in Windows to Default. If it still plays there, check its own sound settings. Some apps need a restart to switch outputs."));
    h.click("Set Chrome’s output device in Windows…");
    assert_eq!(h.asks(), vec![Asked::Open(Open::VolumeMixer)]);
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: true });
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    h.click("Try Kitchen again");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Reconnect(crate::model::samples::kitchen()))]);
    h.click("Switch to Kitchen by AirPlay · Buffered");
    assert_eq!(h.asks(), vec![Asked::Command(Command::ChooseWay { speaker: crate::model::samples::kitchen(), way: crate::model::situation::WayChoice::AirPlaySteady })]);
    assert!(!h.shows("volume"), "the check stops at the first broken step");
    // Music Assistant that hasn't started this PC's sound: the panel's
    // note and its way out, in place of trying a speaker again.
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("music-assistant-playing"));
    assert!(h.has("Music Assistant hasn’t started playing.") && !h.has("Try Music Assistant again"));
    h.click("How to start it");
    assert_eq!(h.asks(), vec![Asked::Open(Open::MusicAssistantHowTo)]);
    // A speaker paused with its own buttons while sound is sent: the
    // panel's note and its way out.
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::Paused);
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    h.click("Play on Kitchen");
    assert_eq!(h.asks(), [Asked::Command(Command::PlayOnSpeaker(sid("kitchen")))]);
    assert!(h.has("Kitchen is paused.") && h.shows("It was paused with its own buttons or app, so this PC’s sound isn’t heard there."));
    assert!(!h.shows("is getting the sound") && !h.shows("Everything this PC can check looks right."));
    assert!(h.shows("It checks no further than the first broken step.") && !h.shows("volume"));
    h.click("Switch to this PC");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Switch { place: crate::model::state::Place::ThisPc, way: None })]);
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::CantTell);
        s.playback.on_short = true;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Some speakers accept AirPlay · Real time and play nothing."));
    assert!(!h.shows("Everything this PC can check looks right."));
    h.click("Switch Kitchen to AirPlay · Buffered");
    assert_eq!(h.asks(), vec![Asked::Command(Command::ChooseWay { speaker: sid("kitchen"), way: crate::model::situation::WayChoice::AirPlaySteady })]);
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("Everything this PC can check looks right."));
    h.click("Play a test chime");
    assert_eq!(h.asks(), vec![Asked::Command(Command::PlayTestSound(crate::model::samples::kitchen()))]);
}

#[test]
fn a_silent_homepod_pair_offers_a_report_before_another_chime() {
    let port = scripted(|s| s.playback.untested = true);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("If Kitchen is silent, the app may be the cause.") && !h.shows("speaker itself"));
    let mut words = h.texts.iter();
    assert!(words.any(|t| t.text == "Report a problem") && words.any(|t| t.text == "Play a test chime"));
}

#[test]
fn cant_hear_says_when_windows_treats_the_speakers_network_as_public() {
    let not_asking = |network: Option<&str>| {
        let network = network.map(String::from);
        scripted(move |s| {
            s.playback.taking = Some(Taking::NotAsking { two_ways: false });
            s.playback.public_network = network;
            s.playback.volume = None;
        })
    };
    let port = not_asking(Some("HomeNet"));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    // The broken step stays the speaker's, with its way out.
    assert!(h.has("Kitchen is connected but isn’t getting the sound.") && h.has("Try Kitchen again"));
    // Under it, what the search check says of the network, and why it
    // matters here: the speaker has to reach this PC for the sound.
    assert!(h.has("Windows treats “HomeNet” as a public network."));
    assert!(h.shows("Kitchen fetches the sound from this PC. On a public network, Windows Firewall lets in only devices on this PC’s subnet, and Kitchen is on another subnet."));
    assert!(h.shows("open its properties in Windows’ network settings and choose Private network, then try Kitchen again."));
    h.click("Open network settings");
    assert_eq!(h.asks(), vec![Asked::Open(Open::NetworkSettings)]);
    assert_eq!(h.acts(), vec![]);
    // A speaker on this PC's own part of that network isn't kept out by
    // Windows Firewall: the line says what such networks often do.
    let port = not_asking(Some("HomeNet"));
    port.set(|s| s.playback.public_network_near = true);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Windows treats “HomeNet” as a public network."));
    assert!(h.shows("Public networks, such as a hotel’s, often keep their devices from reaching each other: then Kitchen can’t play this PC’s sound on this network."));
    assert!(!h.shows("Kitchen is on another subnet") && h.has("Open network settings"));
    // On a private network, or one Windows says nothing of, the step
    // has nothing to say about the network.
    let port = not_asking(None);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Try Kitchen again") && !h.shows("public network") && !h.has("Open network settings"));
}

#[test]
fn cant_hear_says_when_an_airplay_speaker_hasnt_reached_this_pc() {
    let cant_tell = |not_reached: bool, network: Option<&str>| {
        let network = network.map(String::from);
        scripted(move |s| {
            s.playback.taking = Some(Taking::CantTell);
            s.playback.not_reached = not_reached;
            s.playback.public_network = network;
        })
    };
    // On a network Windows treats as public: the step says what is wrong,
    // then what the search check says of the network with the way to
    // Windows' settings, and only then offers to try again. The page says
    // neither that it can't tell nor that all looks right.
    let port = cant_tell(true, Some("HomeNet"));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Kitchen hasn’t connected back to this PC.") && h.has("Try Kitchen again"));
    assert!(h.shows("An AirPlay speaker connects back to the PC it plays from"));
    assert!(h.has("Windows treats “HomeNet” as a public network."));
    assert!(h.shows("On a public network, Windows Firewall lets in only devices on this PC’s subnet, and Kitchen is on another subnet.") && h.shows("then try Kitchen again."));
    assert!(!h.has("This PC can’t tell whether Kitchen is playing.") && !h.shows("Everything this PC can check looks right."));
    assert!(!h.has("Open Windows Security"));
    h.click("Open network settings");
    assert_eq!(h.asks(), vec![Asked::Open(Open::NetworkSettings)]);
    assert_eq!(h.acts(), vec![]);
    // A speaker on this PC's own part of that network isn't kept out by
    // Windows Firewall: the line says what such networks often do.
    let port = cant_tell(true, Some("HomeNet"));
    port.set(|s| s.playback.public_network_near = true);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Kitchen hasn’t connected back to this PC.") && h.has("Windows treats “HomeNet” as a public network."));
    assert!(h.shows("Public networks, such as a hotel’s, often keep their devices from reaching each other: then Kitchen can’t connect back to this PC on this network."));
    assert!(!h.shows("Kitchen is on another subnet") && h.has("Open network settings") && !h.has("Open Windows Security"));
    // On any other network, of a speaker that stays silent until it has
    // connected back: a firewall on this PC is what may be why, with the
    // way to Windows' list of the apps its firewall lets through.
    let port = cant_tell(true, None);
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Kitchen hasn’t connected back to this PC.") && h.has("Try Kitchen again"));
    assert!(h.has("A firewall on this PC may be stopping Kitchen."));
    assert!(h.shows("choose Allow an app through firewall") && h.shows("Then try Kitchen again."));
    assert!(!h.shows("public network") && !h.has("Open network settings") && !h.shows("Everything this PC can check looks right."));
    h.click("Open Windows Security");
    assert_eq!(h.asks(), vec![Asked::Open(Open::WindowsSecurity)]);
    assert_eq!(h.acts(), vec![]);
    // A speaker that has connected back: the page says nothing of it.
    let port = cant_tell(false, None);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("This PC can’t tell whether Kitchen is playing."));
    assert!(!h.shows("connected back") && h.shows("Everything this PC can check looks right."));
}

/// A device that asked for the sound at `at` and was refused.
fn turned_away(device: Option<&str>, address: &str, at: Seen) -> TurnedAway {
    TurnedAway { device: device.map(String::from), address: address.into(), at, allowed: false }
}

fn at(h: u8, m: u8) -> Seen {
    Seen::Today(crate::model::text::LocalTime::new(h, m))
}

const REFUSED_SUB: &str = "Kitchen Sub (192.168.1.51) tried to play the stream at 20:40 and wasn’t allowed.";
const ALLOWED_SUB: &str = "Kitchen Sub (192.168.1.51) is allowed to play the stream whenever Kitchen plays.";

#[test]
fn cant_hear_allows_a_refused_device_for_the_speaker_and_says_so_in_place() {
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.turned_away = vec![turned_away(Some("Kitchen Sub"), "192.168.1.51", at(20, 40))];
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port.clone())), snap("kitchen-playing"));
    // The broken step stays the speaker's, with its way out.
    assert!(h.has("Kitchen is connected but isn’t getting the sound.") && h.has("Try Kitchen again"));
    assert!(h.shows("It checks no further than the first broken step.") && !h.shows("is getting the sound") && !h.shows("volume"));
    // Before the click: which device asked, with its address and when;
    // that the app refused it, and why; what allowing it does. The button
    // says what it does to which device.
    assert!(h.has(REFUSED_SUB));
    assert!(h.has("Kitchen lists this device as part of its group. Once allowed, it can play the stream whenever Kitchen plays."));
    // What may be why comes before the step's own way out, which it
    // points to.
    assert!(h.find(REFUSED_SUB).unwrap().top() < h.find("Try Kitchen again").unwrap().top());
    let line = h.find(REFUSED_SUB).unwrap();
    h.click("Allow Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.51".into(), speaker: "kitchen".into(), until_close: false }]);
    assert_eq!(h.asks(), vec![]);
    // At once, in the same place: that it is allowed and what that does,
    // what to do if it stays silent, and how to take it back.
    assert!(h.has(ALLOWED_SUB) && !h.has(REFUSED_SUB) && !h.has("Allow Kitchen Sub"));
    assert!((h.find(ALLOWED_SUB).unwrap().top() - line.top()).abs() < 1.0);
    assert!(h.has("Some devices try to play the stream again on their own within seconds. If it stays silent, try Kitchen again. \
        You can stop allowing it here or in Kitchen’s settings."));
    // The step's own button is the one that tries Kitchen again.
    assert_eq!(h.texts.iter().filter(|t| t.text == "Try Kitchen again").count(), 1);
    assert!(h.find(ALLOWED_SUB).unwrap().top() < h.find("Try Kitchen again").unwrap().top());
    // Kitchen's page lists it among the devices allowed for Kitchen.
    assert_eq!(port.speaker("kitchen").unwrap().allowed, vec![Allowed { name: Some("Kitchen Sub".into()), address: "192.168.1.51".into() }]);
    // Taken back right there, it is refused again, as before the click.
    h.click("Stop allowing Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::StopAllowing { address: "192.168.1.51".into(), speaker: "kitchen".into() }]);
    assert!(h.has(REFUSED_SUB) && h.has("Allow Kitchen Sub") && !h.has(ALLOWED_SUB));
    assert!(port.speaker("kitchen").unwrap().allowed.is_empty());

    // A device the search doesn't know goes by its address, on its button
    // too.
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.turned_away = vec![turned_away(None, "192.168.1.77", at(21, 12))];
        s.playback.volume = None;
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("A device at 192.168.1.77 tried to play the stream at 21:12 and wasn’t allowed."));
    h.click("Allow 192.168.1.77");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.77".into(), speaker: "kitchen".into(), until_close: false }]);
    assert!(h.has("The device at 192.168.1.77 is allowed to play the stream whenever Kitchen plays.") && h.has("Stop allowing 192.168.1.77"));

    // Without one, the step has nothing to say about privacy.
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.volume = None;
    });
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(!h.shows("wasn’t allowed") && !h.shows("allow"));
}

#[test]
fn cant_hear_says_a_refused_device_while_the_speaker_takes_the_sound() {
    // Kitchen plays, and a device that asked beside it was refused: it may
    // be part of Kitchen that stays silent. Said under the step, which
    // holds; the check goes on, and doesn't say all looks right.
    let port = scripted(|s| s.playback.turned_away = vec![turned_away(Some("Kitchen Sub"), "192.168.1.51", at(20, 40))]);
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Kitchen is getting the sound.") && h.has(REFUSED_SUB) && h.has("Kitchen’s volume."));
    assert!(h.find("Kitchen is getting the sound.").unwrap().top() < h.find(REFUSED_SUB).unwrap().top());
    assert!(h.find(REFUSED_SUB).unwrap().top() < h.find("Kitchen’s volume.").unwrap().top());
    assert!(!h.shows("Everything this PC can check looks right.") && !h.shows("first broken step"));
    h.click("Allow Kitchen Sub");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.51".into(), speaker: "kitchen".into(), until_close: false }]);
    // Allowed: the step has no button to try Kitchen again, so the line
    // has it, beside the way back, on one line.
    assert!(h.has(ALLOWED_SUB));
    let again = h.find("Try Kitchen again").unwrap();
    let back = h.texts.iter().find(|t| t.text.starts_with("Stop allowing")).unwrap().rect;
    assert!((again.top() - back.top()).abs() < 1.0 && again.right() < back.left());
    assert!(h.shows("Everything this PC can check looks right."));
    h.click("Try Kitchen again");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Reconnect(sid("kitchen")))]);
    // A speaker that can't say whether it plays (AirPlay) has no such
    // devices: no device fetches its sound.
    let port = scripted(|s| s.playback.taking = Some(Taking::CantTell));
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(!h.shows("wasn’t allowed"));
}

#[test]
fn cant_hear_gives_each_refused_device_its_own_line_and_button() {
    let port = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.volume = None;
        s.playback.turned_away = vec![
            turned_away(None, "192.168.1.78", at(21, 30)),
            turned_away(None, "192.168.1.77", at(21, 12)),
            turned_away(Some("Kitchen Sub"), "192.168.1.51", at(20, 40)),
        ];
    });
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    let newest = "A device at 192.168.1.78 tried to play the stream at 21:30 and wasn’t allowed.";
    let second = "A device at 192.168.1.77 tried to play the stream at 21:12 and wasn’t allowed.";
    assert!(h.has(newest) && h.has(second) && h.has(REFUSED_SUB));
    for label in ["Allow 192.168.1.78", "Allow 192.168.1.77", "Allow Kitchen Sub"] {
        assert!(h.has(label), "{label}");
    }
    // Newest first, each with its own button, and each stays in its place.
    let top = |h: &H, t: &str| h.find(t).unwrap().top();
    assert!(top(&h, newest) < top(&h, second) && top(&h, second) < top(&h, REFUSED_SUB));
    let place = top(&h, second);
    h.click("Allow 192.168.1.77");
    assert_eq!(h.acts(), vec![Act::Allow { address: "192.168.1.77".into(), speaker: "kitchen".into(), until_close: false }]);
    let allowed = "The device at 192.168.1.77 is allowed to play the stream whenever Kitchen plays.";
    assert!(h.has(newest) && h.has(allowed) && h.has(REFUSED_SUB) && !h.has(second));
    assert!((top(&h, allowed) - place).abs() < 1.0);
    assert!(top(&h, newest) < top(&h, allowed) && top(&h, allowed) < top(&h, REFUSED_SUB));
    assert!(h.has("Allow 192.168.1.78") && h.has("Allow Kitchen Sub"));
}

#[test]
fn cant_hear_says_why_the_sound_stayed_on_this_pc() {
    // Windows kept its own output when Kitchen was picked: the panel's
    // note with the ways out, where the page otherwise says to pick a
    // speaker.
    let kitchen = crate::model::samples::kitchen();
    let mut scene = snap("pc-plain").scene.clone();
    scene.situation.standing.push(crate::model::situation::Standing::WindowsDidntSwitch { speaker: kitchen.clone() });
    let port = scripted(|s| s.playback.speaker = None);
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Your sound is on this PC.") && h.has("Windows didn’t switch its sound output to Kitchen."));
    assert!(h.shows("Try again, or choose the Stream To Speaker output device in Windows’ sound settings.") && !h.shows("Pick a speaker in the panel"));
    assert!(h.has("If Windows still won’t switch, reinstalling the sound driver may help. Windows asks for administrator approval, and sound may play briefly on this PC."));
    h.click("Try Kitchen again");
    assert_eq!(h.asks(), vec![Asked::Command(Command::Switch { place: crate::model::state::Place::Speaker(kitchen), way: None })]);
    h.click("Open Windows’ sound settings");
    assert_eq!(h.asks(), vec![Asked::Open(Open::SoundSettings)]);
    let port = scripted(|s| s.playback.speaker = None);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("pc-plain"));
    assert!(h.has("Your sound is on this PC.") && h.shows("Pick a speaker in the panel") && !h.shows("Windows didn’t switch"));
}

#[test]
fn music_assistant_says_when_a_public_network_may_keep_it_out() {
    let line = "Windows treats “HomeNet” as a public network";
    // Not found yet: under the first step, with the way to Windows'
    // network settings.
    let port = scripted(|s| {
        s.ma.public_network = Some("HomeNet".into());
        s.ma.found_by = None;
    });
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    assert!(h.shows(line));
    h.click_link("Open network settings");
    assert_eq!(h.asks(), vec![Asked::Open(Open::NetworkSettings)]);
    // Set up earlier and not connected now.
    let port = scripted(|s| {
        s.ma.public_network = Some("HomeNet".into());
        s.ma.found_by = None;
        s.ma.code = None;
        s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
        s.ma.paired_connection = s.ma.found_by.is_some();
    });
    let h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    assert!(h.shows(line) && h.shows("isn’t connected to this PC right now"));
    // Connected: the page says nothing about the network.
    let port = scripted(|s| s.ma.public_network = Some("HomeNet".into()));
    let h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    assert!(!h.shows(line));
}

#[test]
fn music_assistant_on_another_network_is_told_what_it_needs_while_it_hasnt_found_this_pc() {
    let link = "Music Assistant on another network?";
    let advice = "“Manual IP addresses for discovery”";
    // Not found yet: the link, closed, under the first step; open, the
    // advice with this PC's address to copy.
    let port = scripted(|s| s.ma.found_by = None);
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port.clone())), snap("kitchen-playing"));
    assert!(h.has(link) && !h.shows(advice));
    h.click(link);
    assert!(h.shows(advice) && h.shows("This PC’s address: 192.168.1.23"), "{:?}", h.texts);
    assert!(h.has("Copy address"));
    h.click(link);
    assert!(!h.shows(advice));
    // Set up earlier and not connected now: the same.
    let port = scripted(|s| {
        s.ma.found_by = None;
        s.ma.code = None;
        s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
        s.ma.paired_connection = s.ma.found_by.is_some();
    });
    let h = H::new(port.clone(), Box::new(MusicAssistantView::new(port).with_elsewhere_open()), snap("kitchen-playing"));
    assert!(h.shows(advice));
    // Found: nothing about another network.
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(MusicAssistantView::new(port).with_elsewhere_open()), snap("kitchen-playing"));
    assert!(!h.shows(link) && !h.shows(advice));
}

#[test]
fn music_assistant_and_about_act_at_once() {
    let port = scripted(|s| s.ma.paused = true);
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    h.click_link("Allow pairing again");
    h.flip("Let Music Assistant play this PC’s sound");
    assert_eq!(h.acts(), vec![Act::AllowPairingAgain, Act::OfferToMa(false)]);
    let port = scripted(|s| s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())]);
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    h.click_link("Unpair");
    assert!(h.acts().is_empty() && h.shows("Unpair Music Assistant (Home)?"));
    h.click("Cancel");
    h.click_link("Unpair");
    h.click("Unpair");
    assert_eq!(h.acts(), vec![Act::Unpair("home-id".into())]);

    let port = scripted(|s| s.about.updates.state = UpdateState::UpToDate { at: Seen::Today(crate::model::text::LocalTime::new(9, 12)) });
    let mut h = H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"));
    h.click("Check now");
    h.click("Licences and source");
    h.click("Show the welcome steps again");
    assert_eq!(h.acts(), vec![Act::CheckNow, Act::LicenceAndSource]);
    assert_eq!(h.asks(), vec![Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::ShowAgain))]);

    // About says the same about an update as Settings does: the app opens
    // the page that has it. The line under the daily check says what the
    // check sends and that it installs nothing.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Version 0.2.1 is available.") && !h.shows("ready to install") && !h.has("Update now"));
    assert!(h.shows("Sends only the app’s version to GitHub. Nothing is downloaded or installed by itself."));
    h.click("Open the download page");
    assert_eq!(h.acts(), vec![Act::WhatsNew]);

}

#[test]
fn about_takes_an_update_from_the_download_to_setup() {
    let about = |f: fn(&mut State)| {
        let port = scripted(|s| {
            s.about.updates.installs_here = true;
            f(s);
        });
        H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"))
    };
    // The offered release explains when Setup starts before the click.
    let mut h = about(|_| ());
    assert!(h.has("Version 0.2.1 is available."));
    assert!(h.find("Sound on this PC may stop briefly while Setup installs the update.").unwrap().bottom()
        <= h.find("Update now downloads Setup and has Windows check its signature. If that takes less than a minute and this app is in front, Setup starts. Otherwise, choose Install when you’re ready. Setup closes Stream To Speaker during installation.").unwrap().top());
    h.click("Update now");
    h.click("What’s new");
    h.click("Skip this version");
    assert_eq!(h.acts(), vec![Act::UpdateNow(Some("0.2.1".into())), Act::WhatsNew, Act::SkipVersion("0.2.1".into())]);

    // Downloading: it can be cancelled, nothing else.
    let mut h = about(|s| s.about.updates.state = UpdateState::Downloading { version: None, received: 0, size: None });
    assert!(h.has("Downloading the update…"));
    assert!(!h.has("Check now") && !h.has("Update now"));
    h.click("Cancel");
    assert_eq!(h.acts(), vec![Act::CancelInstall]);

    // Ready, with a speaker the place: what happens to the sound stands
    // above Install.
    let mut h = about(|s| { s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() }; });
    let line = "Kitchen plays nothing from this PC while Setup installs the update.";
    assert!(h.has("Version 0.2.1 is ready to install.") && h.has(line));
    assert!(h.find(line).unwrap().bottom() <= h.find("Install").unwrap().top());
    h.click("Install");
    h.click("Discard download");
    assert_eq!(h.acts(), vec![Act::Install, Act::CancelInstall]);
    // Setup briefly interrupts sound on this PC.
    let h = about(|s| s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() });
    assert!(h.has("Sound on this PC may stop briefly while Setup installs the update."));

    // Setup open: its own window has the buttons.
    let h = about(|s| s.about.updates.state = UpdateState::SetupOpen { version: "0.2.1".into() });
    assert!(h.has("Setup for version 0.2.1 is running."));
    for b in ["Install", "Cancel", "Check now", "Update now"] {
        assert!(!h.has(b), "{b}");
    }

    // Approval declined: said first, and the Setup is still ready.
    let h = about(|s| {
        s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
        s.about.updates.stopped = Some(UpdateStopped::SetupCancelled);
    });
    assert!(h.has("Setup was cancelled, so nothing was installed."));
    assert!(h.has("Install"));

    // A download that stopped: why, and Update now tries again.
    let mut h = about(|s| s.about.updates.stopped = Some(UpdateStopped::BrokeOff));
    assert!(h.has("Version 0.2.1 is available.") && h.has("The download stopped before it was complete. Click Update now to download it again."));
    assert!(h.shows("Update now downloads Setup") && h.shows("Sound on this PC may stop briefly"));
    h.click("Update now");
    assert_eq!(h.acts(), vec![Act::UpdateNow(Some("0.2.1".into()))]);

    // Refused: the file isn't run; a new check is offered.
    let mut h = about(|s| s.about.updates.state = UpdateState::NotSigned { version: "0.2.1".into() });
    assert!(h.has("Windows doesn’t accept the signature on Setup for version 0.2.1, so it wasn’t run."));
    h.click("Check now");
    assert_eq!(h.acts(), vec![Act::CheckNow]);
}

#[test]
fn about_does_not_promise_a_relaunch_when_setup_may_need_the_start_menu() {
    let port = scripted(|s| {
        s.about.updates.installs_here = true;
        s.about.updates.state = UpdateState::SetupOpen { version: "0.2.1".into() };
    });
    let h = H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Setup for version 0.2.1 is running."));
    assert!(!h.shows("Setup then closes Stream To Speaker for a moment, installs the update and starts it again.")
        || h.shows("Start menu"), "About promises an automatic relaunch even when Setup requires a manual start");
}

#[test]
fn each_update_stop_offers_the_actions_its_sentence_names() {
    use UpdateStopped::*;
    let lang = crate::model::text::Lang::English;
    let port = scripted(|s| s.about.updates.installs_here = true);
    let mut u = port.about().updates;
    let retry = vec!["Update now", "Open the download page"];
    for (stop, expected) in [
        (CantReach { why: "offline".into() }, retry.clone()),
        (RateLimited, retry.clone()), (CantRead, retry.clone()), (CantDownload { version: "1".into() }, retry.clone()),
        (CantSave { why: "access denied".into() }, retry.clone()), (CouldntCheck { why: "read error".into() }, retry),
        (OtherHost { address: "http://example.org".into() }, vec!["Open the download page"]),
        (BrokeOff, vec!["Update now"]), (DiskFull { drive: "C:".into(), mb: 40 }, vec!["Update now"]),
        (Damaged, vec!["Update now"]), (NoSetup { version: "1".into() }, vec!["Open the download page"]),
        (Replaced { version: "1".into() }, vec!["Update now"]),
        (OtherPublisher { version: "1".into() }, vec!["Open the download page", "Skip this version"]),
        (WrongVersion { version: "1".into() }, vec!["Check now"]),
        (SetupFailed { code: Some(4) }, vec!["Install", "Discard download", "Open the download page"]),
        (SetupFailed { code: None }, vec!["Install", "Discard download"]),
        (SetupStoppedEarly { code: 7 }, vec!["Install", "Discard download"]),
        (SetupCancelled, vec!["Install", "Discard download"]), (SetupDidntStart { why: "access denied".into() }, vec!["Install", "Discard download"]),
    ] {
        u.stopped = Some(stop);
        let words = super::about::update_words(lang, &u);
        let downloads = expected.contains(&"Update now");
        let installs = expected.contains(&"Install");
        let lines: Vec<_> = words.lines().collect();
        assert_eq!(lines.len(), 1 + usize::from(downloads || installs) + usize::from(downloads));
        if downloads || installs { assert!(lines[1].contains("while Setup installs the update.")); }
        if downloads { assert!(lines[2].starts_with("Update now downloads Setup")); }
        assert_eq!(words.buttons.into_iter().map(|(label, _)| label).collect::<Vec<_>>(), expected, "{:?}", u.stopped);
    }
}

#[test]
fn a_ready_update_in_settings_offers_a_choice_before_installing() {
    let port = scripted(|s| {
        s.about.updates.installs_here = true;
        s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
    });
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    let first_group = h.find("General").unwrap().top();
    let choices: Vec<_> = h.texts.iter().filter(|t| t.rect.bottom() <= first_group)
        .map(|t| (t.text.clone(), t.rect.center())).collect();
    for (label, at) in choices {
        if label == "Install" { continue; }
        h.click_at(at);
        let acts = h.acts();
        if acts == [Act::CancelInstall] { return; }
        if acts.is_empty() && h.asks().contains(&Asked::View("About".into())) { return; }
    }
    panic!("the ready-update notice has no discard or review action before Install");
}

/// The rule: wherever the Settings page offers to install a downloaded
/// update, every other choice the update's note gives is offered there
/// too, and does what it does in About. A line that doesn't offer to
/// install keeps its one button.
#[test]
fn settings_offers_every_choice_beside_installing_a_downloaded_update() {
    use UpdateStopped::*;
    let lang = crate::model::text::Lang::English;
    let ready = || UpdateState::ReadyToInstall { version: "0.2.1".into() };
    let available = || UpdateState::Available { version: "0.2.1".into(), at: None };
    let mut installs = 0;
    for (state, stopped) in [
        (ready(), None),
        (ready(), Some(SetupCancelled)),
        (ready(), Some(SetupDidntStart { why: "access denied".into() })),
        (ready(), Some(SetupStoppedEarly { code: 7 })),
        (ready(), Some(SetupFailed { code: Some(4) })),
        (ready(), Some(SetupFailed { code: None })),
        (available(), None),
        (available(), Some(CantReach { why: "offline".into() })),
        (UpdateState::NotSigned { version: "0.2.1".into() }, None),
        (UpdateState::Downloading { version: Some("0.2.1".into()), received: 120_000, size: Some(500_000) }, None),
    ] {
        let make = || scripted(|s| {
            s.about.updates.installs_here = true;
            s.about.updates.state = state.clone();
            s.about.updates.stopped = stopped.clone();
        });
        let choices = super::about::update_words(lang, &make().about().updates).buttons;
        let offers_install = choices.first().is_some_and(|(_, act)| *act == Act::Install);
        installs += usize::from(offers_install);
        let shown = if offers_install { choices.len() } else { 1 };
        for (i, (label, act)) in choices.iter().enumerate() {
            let port = make();
            let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
            let first_group = h.find("General").unwrap().top();
            let button = h.texts.iter().find(|t| t.text == *label && t.rect.bottom() <= first_group).map(|t| t.rect);
            assert_eq!(button.is_some(), i < shown, "{state:?} {stopped:?}: {label}");
            if let Some(button) = button {
                h.click_at(button.center());
                assert_eq!(h.acts(), vec![act.clone()], "{state:?} {stopped:?}: {label}");
            }
        }
    }
    assert_eq!(installs, 6);
}

#[test]
fn settings_update_now_opens_about_where_the_download_shows() {
    let port = scripted(|s| s.about.updates.installs_here = true);
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    assert!(h.has("Version 0.2.1 is available."));
    h.click("Update now");
    assert_eq!(h.acts(), vec![Act::UpdateNow(Some("0.2.1".into()))]);
    assert_eq!(h.asks(), vec![Asked::View("About".into())]);
    let port = scripted(|s| {
        s.about.updates.installs_here = true;
        s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
    });
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.click("Install");
    assert_eq!(h.acts(), vec![Act::Install]);
    assert_eq!(h.asks(), vec![Asked::View("About".into())]);
    // An app that opens the download page stays where it is.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.click("Open the download page");
    assert_eq!(h.acts(), vec![Act::WhatsNew]);
    assert_eq!(h.asks(), vec![]);
}

// -------------------------------------------------------------------------
// Layout, keyboard, words
// -------------------------------------------------------------------------

fn advanced_view(port: Arc<dyn SettingsPort>, counters: bool) -> SettingsView {
    let mut view = SettingsView::new(port);
    view.advanced.open = true;
    view.advanced.counters_open = counters;
    view
}

#[test]
fn advanced_reset_restores_every_value_and_expires_on_edit_or_close() {
    let port = scripted(|s| {
        s.advanced = AdvancedSettings {
            at_once: Some(true), realtime: Some(true), mfi: Some(true), uncompressed_alac: None,
            catch_up_frames: Some(17), drift_ppm: Some(-137), silence_pace_ms: Some(21),
        };
        s.carried_over = Some(CarriedOver { airplay_ms: Some(500), homepod_ms: None, homepod_buffered: false, speakers: vec![] });
    });
    let before = port.advanced();
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("kitchen-playing"));
    h.click("Advanced settings · 6 changed");
    assert!(h.shows("6 of these differ from their defaults.") && h.shows("None has been found yet."));
    assert!(!h.has("Send AirPlay sound uncompressed"));
    for default in ["Gradually", "off", "4 frames", "0 ppm", "10 ms"] {
        assert!(h.shows(&format!("Changed. The default is {default}.")));
    }
    h.click_link("Reset them");
    assert_eq!(port.advanced(), before.defaults());
    assert!(port.carried_over().is_some() && h.shows("Reset."));
    h.click("Advanced settings");
    h.click("Advanced settings");
    h.click_link("Undo");
    assert_eq!(port.advanced(), before);
    h.click_link("Reset them");
    h.flip("Never use AirPlay 2’s buffered stream");
    assert!(h.has("Advanced settings · 1 changed") && !h.shows("Reset."));
    h.click_link("Reset them");
    h.view.hidden();
    h.settle();
    assert!(!h.has("Catch-up step"));
    h.click("Advanced settings");
    assert!(!h.shows("Reset.") && !h.shows("differ from their defaults."));
    h.click("Use the defaults");
    assert!(port.carried_over().is_none());
    h.click("Show live counters");
    assert!(h.has("Hide live counters"));
}

fn bounds(node: &egui::accesskit::Node) -> Rect {
    let b = node.bounds().unwrap();
    Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
}

fn assert_whole_value(text: &Text, control: Rect, scale: f32) {
    let full = Rect::from_min_size(text.pos, text.galley.size());
    assert_eq!(text.galley.rows.len(), 1, "{:?} wraps at {scale}", text.text);
    assert!(!text.galley.elided, "{:?} ends in an ellipsis at {scale}", text.text);
    assert!(text.rect.expand(0.01).contains_rect(full), "{:?} is clipped at {scale}", text.text);
    // The accessible target is in points. Buttons snap their painted rectangle to the nearest pixel.
    assert!(control.expand(0.5 / scale + 0.001).contains_rect(full), "{:?} spills out of {control:?} at {scale}", text.text);
}

fn assert_drop_down_value(text: &Text, control: Rect, scale: f32) {
    assert_whole_value(text, control, scale);
    // With some fonts a wrapping layout happens to fit at every sampled scale.
    // The painted value must still be a single-line layout if font metrics round differently.
    let wrap = &text.galley.job.wrap;
    assert!(wrap.max_rows == 1 || wrap.max_width.is_infinite(),
        "{:?} permits wrapping at {} points at scale {scale}", text.text, wrap.max_width);
}

#[test]
fn settings_control_values_fit_at_every_display_scale() {
    use egui::accesskit::Role;
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        for (open, changed) in [(false, false), (true, false), (true, true)] {
            let port = scripted(|s| {
                if changed {
                    s.advanced.at_once = Some(true);
                    s.advanced.realtime = Some(true);
                    s.advanced.catch_up_frames = Some(8);
                }
            });
            let mut view = SettingsView::new(port.clone());
            view.advanced.open = open;
            let mut h = H::sized(port, Box::new(view), snap("kitchen-playing"), crate::surface::panel::WIDTH, scale);
            h.ctx.enable_accesskit();
            h.settle();
            let mut combos = 0;
            for (_, node) in &h.tree.as_ref().unwrap().nodes {
                match node.role() {
                    Role::ComboBox => {
                        let control = bounds(node);
                        let (_, value) = node.name().unwrap().split_once(": ").unwrap();
                        let text = h.texts.iter().find(|t| t.text == value && control.contains(t.pos))
                            .unwrap_or_else(|| panic!("missing painted value {value} at {scale}"));
                        assert_drop_down_value(text, control, scale);
                        combos += 1;
                    }
                    Role::Button | Role::Link => {
                        let control = bounds(node);
                        // Inline links share a paragraph with prose. Only the link sits inside the target.
                        for t in h.texts.iter().filter(|t| control.contains(t.rect.center())
                            && !(node.role() == Role::Link && t.galley.job.sections.len() > 1)) {
                            assert_whole_value(t, control, scale);
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(combos, if open { 5 } else { 1 });
        }
    }
}

#[test]
fn the_advanced_row_exposes_its_state_and_toggles_from_the_keyboard() {
    use egui::accesskit::{Action, ActionRequest, Role};
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    h.ctx.enable_accesskit();
    h.settle();
    let header = |h: &H| {
        let (id, node) = h.tree.as_ref().unwrap().nodes.iter().find(|(_, n)| n.name() == Some("Advanced settings")).unwrap();
        assert_eq!(node.role(), Role::Button);
        (*id, node.is_expanded(), bounds(node))
    };
    let (id, state, r) = header(&h);
    assert_eq!(state, Some(false));
    h.run(vec![Event::AccessKitActionRequest(ActionRequest { target: id, action: Action::Focus, data: None })]);
    h.key(egui::Key::Enter);
    assert_eq!(header(&h).1, Some(true));
    h.key(egui::Key::Space);
    assert_eq!(header(&h).1, Some(false));
    h.click_at(egui::pos2(r.right() - 1.0, r.center().y));
    assert_eq!(header(&h).1, Some(true));
}

/// Read each menu from the same pages and ports that supply the real controls.
fn menu_options(mut h: H, expected_menus: usize) -> Vec<Vec<String>> {
    use egui::accesskit::Role;
    h.ctx.enable_accesskit();
    h.settle();
    let combos: Vec<_> = h.tree.as_ref().unwrap().nodes.iter().filter(|(_, n)| n.role() == Role::ComboBox)
        .map(|(_, n)| bounds(n).center()).collect();
    assert_eq!(combos.len(), expected_menus);
    let mut menus = Vec::new();
    for pos in combos {
        let before: std::collections::HashSet<_> = h.tree.as_ref().unwrap().nodes.iter().map(|(id, _)| *id).collect();
        h.click_at(pos);
        let options: Vec<_> = h.tree.as_ref().unwrap().nodes.iter()
            .filter(|(id, n)| !before.contains(id) && n.role() == Role::Button && n.toggled().is_some())
            .map(|(_, n)| n.name().unwrap().to_owned()).collect();
        assert!(!options.is_empty(), "empty drop-down at {pos:?}");
        menus.push(options);
        h.key(egui::Key::Escape);
    }
    menus
}

#[test]
fn every_drop_down_option_fits_its_natural_width_at_seven_scales() {
    use crate::ui::inputs::DropDown;
    let p = scripted(|s| {
        s.advanced.catch_up_frames = Some(4096);
        s.advanced.drift_ppm = Some(-9999);
        s.advanced.silence_pace_ms = Some(1000);
    });
    let page = |view| H::new(p.clone(), view, snap("kitchen-playing"));
    let mut menus = menu_options(page(Box::new(advanced_view(p.clone(), false))), 5);
    menus.extend(menu_options(page(Box::new(SpeakerOptions::new(p.clone(), "kitchen").with_open("bands"))), 1));
    menus.extend(menu_options(page(Box::new(MissingView::new(p.clone()).by_hand())), 2));

    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 3.0] {
        let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
        let mut expected = Vec::new();
        let out = ctx.run(preview::input(Vec2::new(480.0, 5000.0), scale, 0.0), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for (menu, options) in menus.iter().enumerate() {
                    let refs: Vec<_> = options.iter().map(String::as_str).collect();
                    for (i, value) in options.iter().enumerate() {
                        let response = ui.scope(|ui| DropDown::new((menu, i), "Choice", &refs, i).min_width(0.0).show(ui));
                        expected.push((value, response.response.rect));
                    }
                }
            });
        });
        let mut texts = vec![];
        for s in out.shapes { collect(&s.shape, s.clip_rect, &mut texts); }
        assert_eq!(texts.len(), expected.len());
        for (t, (value, mut rect)) in texts.iter().zip(expected) {
            assert_eq!(&t.text, value);
            rect.set_right(rect.right() - 26.0); // Left edge of the chevron.
            assert_drop_down_value(t, rect, scale);
        }
    }
}

#[test]
fn a_constrained_drop_down_paints_an_ellipsis() {
    let ctx = preview::context(crate::fonts::definitions(&[], &mut |_| None).0, Mode::Light);
    let out = ctx.run(preview::input(Vec2::new(100.0, 80.0), 1.25, 0.0), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = crate::ui::inputs::DropDown::new("network", "Network", &["An unusually long network name"], 0).show(ui);
        });
    });
    let mut texts = vec![];
    for s in out.shapes { collect(&s.shape, s.clip_rect, &mut texts); }
    let [t] = texts.as_slice() else { panic!("expected one value") };
    assert_eq!(t.galley.rows.len(), 1);
    assert!(t.galley.rows[0].text().ends_with('…'));
}

fn every_view(port: Arc<ScriptedSettings>) -> Vec<(String, Box<dyn crate::shell::ViewContent>)> {
    let p: Arc<dyn SettingsPort> = port;
    let mut v: Vec<(String, Box<dyn crate::shell::ViewContent>)> = vec![
        ("settings".into(), Box::new(SettingsView::new(p.clone()))),
        ("missing".into(), Box::new(MissingView::new(p.clone()).by_hand())),
        ("missing upnp".into(), Box::new(MissingView::new(p.clone()).by_hand_upnp())),
        ("cant hear".into(), Box::new(CantHearView::new(p.clone()))),
        ("music assistant".into(), Box::new(MusicAssistantView::new(p.clone()))),
        ("about".into(), Box::new(super::AboutView::new(p.clone()))),
        ("advanced settings".into(), Box::new(advanced_view(p.clone(), true))),
    ];
    for id in ["kitchen", "living", "bedroom", "office", "garage", "den", "desk"] {
        v.push((id.into(), Box::new(SpeakerOptions::new(p.clone(), id).with_open("bands").with_open("details"))));
    }
    v
}

pub(in crate::settings) fn keyboard_focus_in_every_view() {
    let port = scripted(|_| ());
    for (name, view) in every_view(port.clone()) {
        let mut h = H::new(port.clone(), view, snap("kitchen-playing"));
        crate::ui::look::set_focus_visible(&h.ctx, false);
        h.key(egui::Key::Tab);
        assert!(crate::ui::look::focus_visible(&h.ctx), "{name}");
    }
}

fn assert_clean(texts: &[Text], right: f32, what: &str) {
    for (i, a) in texts.iter().enumerate() {
        assert!(a.rect.right() <= right + 0.5, "{what}: {:?} runs past the panel ({} > {right})", a.text, a.rect.right());
        for b in &texts[i + 1..] {
            let x = a.rect.intersect(b.rect);
            assert!(
                !(a.rect.intersects(b.rect) && x.width() > 1.0 && x.height() > 1.0),
                "{what}: {:?} at {:?} overlaps {:?} at {:?}",
                a.text,
                a.rect,
                b.text,
                b.rect
            );
        }
        let words = a.text.split_whitespace().count();
        assert!(
            !(a.words_per_row.len() >= 3 && words >= 3 && a.words_per_row.iter().all(|w| *w <= 1)),
            "{what}: {:?} is squeezed into a column of single words",
            a.text
        );
    }
}

#[test]
fn a_speaker_with_no_known_way_of_playing_has_no_delay_part() {
    // Nothing is known of how it plays, so there is nothing to set, and
    // no sentence about hearing a change.
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.speakers.iter_mut().find(|s| s.id == sid("garage")).unwrap().ways.clear();
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SpeakerOptions::new(port, "garage")), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Tone") && h.has("Volume limit"));
    assert!(!h.has("Delay") && !h.shows("isn’t playing now"));
    // Why it isn't found is one click away, as on its row in the panel.
    h.click("Why?");
    assert_eq!(h.asks(), vec![Asked::Open(Open::SpeakerMissing(Some(sid("garage"))))]);
    // A found speaker that isn't playing has both.
    let h = speaker("office");
    assert!(h.has("Delay") && h.shows("Office isn’t playing now"));
}

#[test]
fn an_inactive_rooms_route_is_identified_before_its_settings() {
    use crate::model::{samples::way, situation::WayChoice};
    let mut scene = snap("kitchen-playing").scene.clone();
    let office = scene.speakers.iter_mut().find(|s| s.id == sid("office")).unwrap();
    office.ways = vec![way(WayChoice::Native, 150), way(WayChoice::AirPlaySteady, 2000)];
    office.way = WayChoice::AirPlaySteady;
    let port = scripted(|_| ());
    let page = SpeakerOptions::new(port.clone(), "office");
    let h = H::new(port, Box::new(page), Arc::new(crate::model::view::view(scene, None, false, 1)));
    if let Some(live_heading) = h.find("How this PC sends sound to Office") {
        let context = h.texts.iter().filter(|t| t.rect.top() <= live_heading.top()).any(|t|
            t.text.contains("Kitchen") || t.text.contains("isn’t playing") || t.text.to_lowercase().contains("next time"));
        assert!(context, "Office is described as the live route before the page explains where sound plays");
    }
}

/// The rule: on a speaker's page the heading over its ways says what happens
/// only while that speaker plays. Wherever the page says under the controls
/// that the speaker isn't playing now (the sound is somewhere else, or it is
/// on this speaker while it connects, is tried again, is away or nothing
/// plays), the heading says what will be used. It runs over every sample,
/// for a speaker the sound is mostly on and one it mostly isn't on.
///
/// The panel (and with it the phone page and the menu by the clock) shows
/// ways only for the speaker the sound is on and keeps its heading in every
/// state: `delay_limits_fixed_progress_and_dimmed_states` states that.
#[test]
fn the_way_heading_says_what_happens_only_while_the_speaker_plays() {
    use crate::model::{panel::{About, DelayHead}, samples::{self, way}, situation::{Doing, WayChoice}};
    const NOW: &str = "How this PC sends sound to ";
    const NEXT: &str = "How this PC will send sound to ";
    // The states a page with ways was seen in: the sound is on the speaker,
    // what the sound is doing, the speaker is away.
    let mut seen = std::collections::HashSet::new();
    for sample in samples::all() {
        for id in ["kitchen", "office"] {
            let mut scene = sample.scene.clone();
            // The speaker looked at has a choice of ways.
            let Some(speaker) = scene.speakers.iter_mut().find(|s| s.id == sid(id)) else { continue };
            if let [only] = &speaker.ways[..] {
                let other = if only.way == WayChoice::Native { WayChoice::AirPlaySteady } else { WayChoice::Native };
                speaker.ways.push(way(other, 2000));
            }
            let view = Arc::new(crate::model::view::view(scene, None, false, 1));
            let what = format!("{}: the page of {id}", sample.name);
            if let About::Delay(d) = &view.panel.about {
                assert_eq!(Some(&d.speaker), view.scene.situation.place_speaker(), "{what}");
                if let DelayHead::Ways { label, .. } = &d.head {
                    assert!(label.starts_with(NOW), "{what}: the panel says {label:?}");
                }
            }
            let port = scripted(|_| ());
            let h = H::new(port.clone(), Box::new(SpeakerOptions::new(port, id)), view.clone());
            let heads: Vec<&str> = h.texts.iter().map(|t| t.text.as_str()).filter(|t| t.starts_with(NOW) || t.starts_with(NEXT)).collect();
            // A speaker with no known way of playing has no ways to head.
            let [head] = &heads[..] else {
                assert!(heads.is_empty(), "{what}: {heads:?}");
                continue;
            };
            let sit = &view.scene.situation;
            let here = sit.place_speaker() == Some(&sid(id));
            let plays = here && sit.doing == Doing::Playing;
            assert_eq!(head.starts_with(NOW), plays, "{what}: {head:?} while the sound is on it: {here}, and it is {:?}", sit.doing);
            // The heading and the line under the controls say the same.
            assert_eq!(h.shows(" isn’t playing now"), head.starts_with(NEXT), "{what}: {head:?}");
            seen.insert((here, sit.doing, sit.away.is_some()));
        }
    }
    for state in [
        (true, Doing::Playing, false),
        (true, Doing::Connecting, false),
        (true, Doing::Trying, false),
        (true, Doing::NothingPlaying, false),
        (true, Doing::NothingPlaying, true),
        (false, Doing::Playing, false),
    ] {
        assert!(seen.contains(&state), "no sample shows a page with ways in the state {state:?}");
    }
}

#[test]
fn office_inactive_sentence_keeps_its_last_two_words_at_both_scales() {
    let sentence = "Office isn’t playing now: you’ll hear a change the next time it plays.";
    for scale in [1.0, 2.0] {
        let mut h = speaker("office");
        h.scale = scale;
        h.settle();
        // Choose a page width where the original wrap ends in only its final word,
        // even when the test machine uses fallback fonts.
        let office = h.texts.iter().find(|t| t.text == sentence).unwrap();
        assert!(office.words_per_row.last().unwrap() >= &2, "at panel width, scale {scale}");
        let mut job = (*office.galley.job).clone();
        job.wrap.max_width = f32::INFINITY;
        let unwrapped = h.ctx.fonts(|f| f.layout_job(job.clone()));
        let row = &unwrapped.rows[0];
        let width = row.x_offset(row.glyphs.len() - "plays.".len()).ceil() + 1.0;
        job.wrap.max_width = width;
        let original = h.ctx.fonts(|f| f.layout_job(job));
        assert_eq!(original.rows.last().unwrap().text(), "plays.");
        h.width = width + 32.0;
        h.settle();
        let wrapped = h.texts.iter().find(|t| t.text == sentence).unwrap();
        assert!(wrapped.galley.rows.last().unwrap().text().ends_with("it plays."));
        assert!((original.rows.len()..=original.rows.len()+1).contains(&wrapped.words_per_row.len()));
        assert!((width*0.75..width).contains(&wrapped.galley.job.wrap.max_width));
    }
}

#[test]
fn every_view_holds_at_the_panels_width_at_200_percent_with_longer_words_and_long_names() {
    STRETCH.with(|s| s.set(true));
    for scale in [1.0, 2.0] {
        for names in [Names::Long, Names::Chinese] {
            let port = Arc::new(ScriptedSettings::with_names(names));
            port.set(|s| {
                s.carried_over = Some(CarriedOver {
                    airplay_ms: Some(500),
                    homepod_ms: Some(150),
                    homepod_buffered: true,
                    speakers: vec![crate::settings::scripted::CHINESE_NAME.into()],
                });
                s.probe = Probe::Found {
                    address: "192.168.20.40".into(),
                    ways: vec![
                        Found { name: crate::settings::scripted::CHINESE_NAME.into(), kind: SpeakerKind::Sonos, delay_ms: 200, way: Way::Upnp },
                        Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay },
                    ],
                };
                s.general.what_plays = Some(WhatPlays::OnlySentApps);
                s.privacy.mode = crate::user_config::ListeningMode::AlwaysAllow;
                if let Some(a) = &mut s.privacy.api {
                    a.on = true;
                }
                if let Some(k) = &mut s.general.shortcuts {
                    k.status = [crate::platform::KeyStatus::Taken, crate::platform::KeyStatus::Rejected, crate::platform::KeyStatus::Registered];
                }
                s.ma.paused = true;
                // Devices that asked for Kitchen's sound, with long names
                // on their buttons.
                let long = crate::settings::scripted::LONG_NAME;
                s.playback.turned_away = vec![
                    turned_away(Some(long), "192.168.1.51", at(20, 40)),
                    TurnedAway { allowed: true, ..turned_away(None, "fe80::1c2b:3a4d:5e6f:7081", Seen::On(Date { day: 3, month: 10 })) },
                ];
                s.privacy.refused.as_mut().unwrap()[0].name = Some(long.into());
                s.pages[0].allowed.push(Allowed { name: Some(crate::settings::scripted::CHINESE_NAME.into()), address: "192.168.1.52".into() });
            });
            for (what, view) in every_view(port.clone()) {
                // The add-address search starts again when the view opens:
                // its result is set again after.
                port.set(|s| {
                    if s.probe == Probe::Idle {
                        s.probe = Probe::Nothing { address: "192.168.1.20".into() };
                    }
                });
                let mut h = H::sized(port.clone(), view, snap("kitchen-playing"), crate::surface::panel::WIDTH, scale);
                assert_clean(&h.texts, crate::surface::panel::WIDTH, &format!("{what} {names:?} at {scale}"));
                if what == "settings" {
                    h.click(&crate::settings::words::longer("Show the code and link"));
                    assert!(h.has(&port.privacy().phone.unwrap().link.unwrap()));
                    assert_clean(&h.texts, h.width, &format!("phone link {names:?} at {scale}"));
                }
            }
        }
    }
    STRETCH.with(|s| s.set(false));
}

#[test]
fn tab_goes_through_a_speakers_view_in_reading_order() {
    let mut h = speaker("kitchen");
    let mut last = f32::MIN;
    let mut seen = 0;
    for _ in 0..40 {
        h.run(vec![Event::Key { key: egui::Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]);
        let Some(id) = h.ctx.memory(|m| m.focused()) else { continue };
        let Some(r) = h.ctx.read_response(id) else { continue };
        if r.rect.top() + 1.0 < last {
            break;
        }
        assert!(r.rect.top() + 1.0 >= last, "focus went up: {:?} after {last}", r.rect);
        last = r.rect.top();
        seen += 1;
    }
    assert!(seen >= 15, "Tab reached {seen} controls");
}

/// Every view in each of its states, for the test that every sentence of
/// the table's Settings block is said: what they drew.
/// The Music Assistant page while it shows its code, at `width` and `scale`:
/// each text drawn with its place, and the characters drawn that none of
/// the fonts has.
pub(in crate::settings) fn music_assistant_code_page(width: f32, scale: f32) -> (Vec<(String, Rect)>, Vec<char>) {
    let port = scripted(|s| {
        s.ma.offer = Some(true);
        s.ma.paused = false;
        s.ma.paired_with.clear();
        s.ma.found_by = None;
        s.ma.paired_connection = false;
        s.ma.code = Some(("482917".to_owned(), Some(120)));
        s.ma.failed = None;
    });
    let h = H::sized(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"), width, scale);
    let boxes = h.texts.iter().flat_map(|t| preview::boxed(&h.ctx, &t.galley)).collect();
    (h.texts.iter().map(|t| (t.text.clone(), Rect::from_min_size(t.pos, t.galley.size()))).collect(), boxes)
}

pub(in crate::settings) fn say_everything() -> Vec<String> {
    allowed_device_rows_name_the_remaining_permission_in_each_listening_mode();
    for state in ["before", "approach", "result", "high-tick", "no-ticks"] {
        let (page, snap) = scenes::delay_check_example(state);
        H::new(Arc::new(ScriptedSettings::new()), Box::new(page), Arc::new(snap));
    }
    both_exact_editors_set_the_delay_the_listener_sees();
    truth_other_outputs_and_readers_never_confirm_the_selected_destination();
    help_without_a_local_output_names_only_the_speaker_being_checked();
    an_inactive_fixed_way_has_no_delay_change_to_hear();
    only_airplay_help_explains_what_airplay_reports();
    check_zero_limit(Some(0));
    carried_delay_is_explained_on_its_speaker_page();
    exact_delay_sets_the_displayed_total_and_the_reply_reports_the_limit();
    help_follows_the_failed_speaker_and_offers_its_own_action();
    missing_names_the_room_its_address_or_last_sighting_and_its_return();
    playback_help_names_the_pc_output_or_the_player_that_needs_attention();
    a_shared_name_explains_how_to_identify_and_rename_the_speaker();
    checks_this_pcs_current_output_and_volume();
    missing_help_follows_its_speaker();
    let lang = crate::model::text::Lang::English;
    quitting_explains_the_silence_only_for_chosen_apps();
    replacing_the_scripts_key_explains_the_effect_before_and_afterwards();
    unsaved_closings_and_an_unreadable_scripts_key_say_so_with_their_way_out();
    advanced_reset_restores_every_value_and_expires_on_edit_or_close();
    recording_keeps_shift_for_the_large_step();
    recording_each_shortcut_keeps_the_other_and_explains_rejected_keys();
    setup_uses_the_current_connection_and_can_pick_music_assistant();
    two_servers_with_the_same_name_can_be_told_apart_before_unpairing();
    credentials_can_be_forgotten_independently();
    music_assistant_and_about_act_at_once();
    reset_and_remove_only_act_after_confirmation();
    a_busy_chime_asks_in_the_page_before_playing();
    the_discovery_check_explains_why_search_is_off();
    a_search_reports_its_progress_and_lists_the_visible_rooms();
    cant_hear_allows_a_refused_device_for_the_speaker_and_says_so_in_place();
    cant_hear_says_a_refused_device_while_the_speaker_takes_the_sound();
    cant_hear_gives_each_refused_device_its_own_line_and_button();
    a_speakers_page_lists_its_refused_and_allowed_devices_in_the_checks_words();
    cant_hear_says_when_an_airplay_speaker_hasnt_reached_this_pc();
    cant_hear_says_when_windows_treats_the_speakers_network_as_public();
    cant_hear_says_why_the_sound_stayed_on_this_pc();
    silence_explains_how_to_start_each_available_source();
    tone_name_and_speaker_commands();
    a_groups_page_says_which_rooms_play_and_what_the_volume_moves();
    speaker_missing_says_what_a_pair_waiting_for_a_homepod_is_and_what_to_do();
    the_page_uses_the_panel_delay_commands_and_the_selected_ways_limits();
    // Draw the exact-delay row with a saved change so the reset link is covered too.
    let mut editor = speaker_in("kitchen", "kitchen-least-delay", |_| ());
    editor.click("Type an exact delay…");
    let mut drawn: Vec<String> = editor.texts.iter().map(|t| t.text.clone()).collect();
    // Every view in the states the example and these variants give.
    let variants: Vec<fn(&mut State)> = vec![
        |_| (),
        |s| s.about.updates.state = UpdateState::Skipped { version: "0.2.1".into() },
        |s| {
            s.privacy.blocked.push(Allowed { name: Some("Office".into()), address: "192.0.2.7".into() });
            s.privacy.refused.as_mut().unwrap()[0].temporary = true;
            for (speaker, scope, unsaved) in [("", ListeningScope::UntilClose, false), ("kitchen", ListeningScope::UntilClose, false),
                ("office", ListeningScope::AwaitingIdentity, false), ("kitchen", ListeningScope::Remembered, true)] {
                s.privacy.permissions.push(ListeningPermission {
                    speaker: speaker.into(), speaker_name: if speaker.is_empty() { "".into() } else { "Kitchen".into() },
                    device: Allowed { name: Some("Desk".into()), address: "192.0.2.90".into() }, scope, unsaved
                });
            }
        },
        |s| {
            s.privacy.mode = crate::user_config::ListeningMode::AlwaysAllow;
            s.general.what_plays = Some(WhatPlays::OnlySentApps);
            s.general.start_at_sign_in = Some(Err("access denied".into()));
            if let Some(a) = &mut s.privacy.api {
                a.on = true;
            }
            if let Some(k) = &mut s.general.shortcuts {
                k.status = [crate::platform::KeyStatus::Taken, crate::platform::KeyStatus::Rejected, crate::platform::KeyStatus::Registered];
            }
            if let Some(p) = &mut s.privacy.phone {
                p.problem = Some("port in use".into());
            }
            s.ma.paused = true;
            s.ma.failed = Some("port 8928 is in use".into());
            s.ma.found_by = None;
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "Music Assistant (Home)".into())];
            s.ma.paired_connection = s.ma.found_by.is_some();
            s.ma.played = Some(Some(Date { day: 12, month: 10 }));
            s.about.updates.state = UpdateState::Failed { why: "no network".into() };
            s.carried_over = Some(CarriedOver { airplay_ms: Some(500), homepod_ms: Some(150), homepod_buffered: true, speakers: vec![] });
            s.playback.volume = Some(Err(Volume::Zero));
            s.playback.taking = Some(Taking::NotAsking { two_ways: true });
            s.playback.public_network = Some("HomeNet".into());
            // Settings’ list of devices refused beside no speaker, with one the
            // search knows.
            s.privacy.refused.as_mut().unwrap()[1].name = Some("Guest Room TV".into());
            s.speakers.networks.as_mut().unwrap().looking = Looking::AdapterOff { adapter: "Wi-Fi".into() };
            s.discovery.lines = vec![
                FindLine::Profile { network: "HomeNet".into(), private: false },
                FindLine::AirPlaySearchFailed,
                FindLine::SendspinSearchFailed,
                FindLine::AdapterOff { adapter: "Wi-Fi".into() },
                FindLine::Failed { adapter: "Wi-Fi".into(), why: "no answer".into() },
            ];
            let mut tv = s.speakers.hidden[0].clone();
            tv.id = "guest".into();
            tv.presence = Presence::CantPlay;
            s.speakers.speakers.push(tv);
        },
        |s| {
            s.speakers.networks.as_mut().unwrap().looking = Looking::Nowhere;
            s.ma.offer = None;
            s.about.updates.state = UpdateState::NeverChecked;
            s.playback.taking = Some(Taking::NotAsking { two_ways: false });
            s.playback.turned_away = vec![
                turned_away(Some("Kitchen Sub"), "192.168.1.51", at(20, 40)),
                TurnedAway { allowed: true, ..turned_away(None, "192.168.1.77", Seen::On(Date { day: 3, month: 10 })) },
            ];
            s.playback.playing = Some(Ok(Some("Chrome".into())));
            s.playback.windows = Some(Err(WindowsSends::AppsElsewhere(vec![("Chrome".into(), "Speakers".into())])));
            s.general.shortcuts.as_mut().unwrap().on = true;
            for p in &mut s.pages {
                p.row.presence = Presence::Connecting;
            }
        },
        |s| {
            s.playback.windows = Some(Ok(WindowsSends::AppsElsewhere(vec![("Chrome".into(), "Speakers".into())])));
            s.speakers.networks.as_mut().unwrap().pinned = Some("192.168.1.23".into());
            s.playback.playing = Some(Err(None));
            s.playback.untested = true;
            s.playback.apple_tv = true;
            s.playback.on_short = true;
            s.ma.offer = Some(false);
            s.about.updates.state = UpdateState::Checking;
            for p in &mut s.pages {
                p.row.presence = Presence::Ready;
            }
        },
        |s| {
            s.playback.speaker = None;
            s.playback.windows = Some(Err(WindowsSends::InputLost));
            s.playback.connected = Some(Err(()));
            s.about.updates.state = UpdateState::Downloading { version: None, received: 0, size: None };
            s.ma.found_by = Some("Music Assistant (Home)".into());
        },
        |s| {
            s.playback.taking = Some(Taking::CantTell);
            s.about.updates.speaker = Some("Kitchen".into());
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "x".into())];
            s.ma.paired_connection = s.ma.found_by.is_some();
            s.ma.played = None;
        },
        |s| {
            s.playback.volume = Some(Err(Volume::Muted));
            s.about.updates.state = UpdateState::ReadyToInstall { version: "0.2.1".into() };
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "x".into())];
            s.ma.paired_connection = s.ma.found_by.is_some();
            s.ma.played = Some(None);
        },
        |s| {
            s.about.updates.state = UpdateState::NotSigned { version: "0.2.1".into() };
            s.general.shortcuts.as_mut().unwrap().on = false;
            s.ma.found_by = None;
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "x".into())];
            s.ma.paired_connection = s.ma.found_by.is_some();
            s.ma.public_network = Some("HomeNet".into());
        },
        |s| s.about.updates.state = UpdateState::Downloading { version: Some("0.2.1".into()), received: 120_000, size: Some(500_000) },
        |s| s.about.updates.state = UpdateState::CheckingSignature { version: "0.2.1".into() },
        |s| s.about.updates.state = UpdateState::Starting { version: "0.2.1".into() },
        |s| s.about.updates.state = UpdateState::DevBuild,
        |s| {
            s.about.updates.state = UpdateState::UpToDate { at: Seen::On(Date { day: 3, month: 1 }) };
            s.playback.windows = Some(Err(WindowsSends::InputLost));
            s.ma.found_by = None;
            s.ma.paired_with.clear();
            s.carried_over = Some(CarriedOver { airplay_ms: Some(500), homepod_ms: None, homepod_buffered: false, speakers: vec!["Office".into()] });
        },
        |s| {
            s.about.updates.state = UpdateState::Available { version: "0.2.1".into(), at: None };
            s.about.updates.installs_here = true;
            s.playback.connected = Some(Err(()));
            s.ma.found_by = Some("Music Assistant (Home)".into());
            s.ma.code = Some(("482917".into(), Some(171)));
            s.ma.paired_with.clear();
        },
        |s| {
            s.playback.taking = Some(Taking::CantTell);
            s.playback.on_short = true;
            s.ma.code = None;
            s.ma.paired_with = vec![("home-id".into(), "x".into())];
            s.ma.paired_connection = s.ma.found_by.is_some();
            s.ma.played = Some(Some(Date { day: 12, month: 10 }));
        },
        |s| {
            s.playback.untested = true;
            s.playback.apple_tv = true;
        },
    ];
    for v in variants {
        let port = scripted(v);
        for (_, view) in every_view(port.clone()) {
            let h = H::new(port.clone(), view, snap("kitchen-playing"));
            drawn.extend(h.texts.iter().map(|t| t.text.clone()));
        }
        // Speakers in the states their views have.
        for id in ["kitchen", "office", "garage", "desk", "bedroom", "den"] {
            let h = H::new(port.clone(), Box::new(SpeakerOptions::new(port.clone(), id)), snap("kitchen-playing"));
            drawn.extend(h.texts.iter().map(|t| t.text.clone()));
        }
        let h = H::new(port.clone(), Box::new(SpeakerOptions::new(port.clone(), "den")), snap("pc-den-needs-code"));
        drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    }
    // About after each reason a try of Update now or Install stopped, and
    // while Setup is open.
    for stop in [
        UpdateStopped::CantReach { why: "No connection".into() },
        UpdateStopped::RateLimited, UpdateStopped::CantRead, UpdateStopped::NoThread,
        UpdateStopped::CantDownload { version: "0.2.1".into() }, UpdateStopped::OtherPublisher { version: "0.2.1".into() },
        UpdateStopped::OtherHost { address: "cdn.example".into() },
        UpdateStopped::BrokeOff,
        UpdateStopped::DiskFull { drive: "C:".into(), mb: 42 },
        UpdateStopped::CantSave { why: "Access is denied".into() },
        UpdateStopped::Withdrawn { version: "0.2.1".into() },
        UpdateStopped::NoSetup { version: "0.2.1".into() },
        UpdateStopped::Replaced { version: "0.2.1".into() },
        UpdateStopped::Damaged,
        UpdateStopped::CouldntCheck { why: "The revocation server was offline".into() },
        UpdateStopped::WrongVersion { version: "0.2.1".into() },
        UpdateStopped::SetupDidntStart { why: "Access is denied".into() },
        UpdateStopped::SetupCancelled,
        UpdateStopped::SetupStoppedEarly { code: 7 },
        UpdateStopped::SetupFailed { code: Some(4) }, UpdateStopped::SetupFailed { code: None },
    ] {
        let port = scripted(|s| {
            s.about.updates.installs_here = true;
            s.about.updates.stopped = Some(stop);
        });
        let h = H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"));
        drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    }
    let port = scripted(|s| s.about.updates.state = UpdateState::SetupOpen { version: "0.2.1".into() });
    let h = H::new(port.clone(), Box::new(super::AboutView::new(port)), snap("kitchen-playing"));
    drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    // Speaker missing? with each result of an address.
    for probe in [
        Probe::Checking { address: "x".into() },
        Probe::Nothing { address: "x".into() },
        Probe::Invalid("That speaker is already in the list.".into()),
        Probe::Found { address: "x".into(), ways: vec![Found { name: "G".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay }] },
        Probe::Found {
            address: "x".into(),
            ways: vec![
                Found { name: "G".into(), kind: SpeakerKind::Sonos, delay_ms: 200, way: Way::Upnp },
                Found { name: "G".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay },
            ],
        },
    ] {
        let port = scripted(|_| ());
        let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("x")), snap("kitchen-playing"));
        h.click("Add");
        port.set(|s| s.probe = probe.clone());
        h.settle();
        drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    }
    // Music Assistant on another network, with each kind of port trouble
    // and each number of addresses.
    use crate::sendspin::source::PortRefusal;
    let addresses = |n: usize| ["192.168.1.23", "10.0.0.5"].iter().take(n).map(|a| a.to_string()).collect::<Vec<_>>();
    for (n, port, refused) in [
        (2, 8928, None),
        (0, 50123, Some(PortRefusal::InUse)),
        (1, 50123, Some(PortRefusal::StillClosing)),
        (1, 50123, Some(PortRefusal::Unavailable("os error 10013".into()))),
        (1, 50123, None),
    ] {
        let elsewhere = Elsewhere { addresses: addresses(n), port, wanted: 8928, refused };
        let port = scripted(move |s| {
            s.ma.found_by = None;
            s.ma_elsewhere = Some(elsewhere);
        });
        let h = H::new(port.clone(), Box::new(MusicAssistantView::new(port).with_elsewhere_open()), snap("kitchen-playing"));
        drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    }
    // A speaker that left the list, one hidden from it, one that wants its
    // password; the shortcut being recorded; advanced settings with its counters closed.
    let port = scripted(|_| ());
    let mut look = |h: &H| drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    look(&H::new(port.clone(), Box::new(SpeakerOptions::new(port.clone(), "gone")), snap("kitchen-playing")));
    let hidden = port.state().speakers.hidden[0].id.clone();
    look(&H::new(port.clone(), Box::new(SpeakerOptions::new(port.clone(), &hidden)), snap("kitchen-playing")));
    let engine = ScriptedEngine::new("pc-office-needs-password");
    look(&H::new(port.clone(), Box::new(SpeakerOptions::new(port.clone(), "office")), engine.snapshot()));
    look(&H::new(port.clone(), Box::new(advanced_view(port.clone(), false)), snap("kitchen-playing")));
    // Can't hear it? with the sound driver being installed again, in each
    // of its states.
    for state in driver_again_states() {
        let port = scripted(|s| s.driver_again = state);
        look(&H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing")));
    }
    // Can't hear it? while the app connects to the speaker.
    let connecting = scripted(|s| {
        s.playback.connected = Some(Err(()));
        s.playback.taking = None;
        s.playback.volume = None;
    });
    look(&H::new(connecting.clone(), Box::new(CantHearView::new(connecting)), snap("kitchen-connecting")));
    // Can't hear it? while Music Assistant hasn't started this PC's sound.
    let waiting = scripted(|s| {
        s.playback.taking = Some(Taking::NotAsking { two_ways: false });
        s.playback.volume = None;
    });
    look(&H::new(waiting.clone(), Box::new(CantHearView::new(waiting)), snap("music-assistant-playing")));
    // Can't hear it? for a speaker paused with its own buttons.
    let paused = scripted(|s| {
        s.playback.taking = Some(Taking::Paused);
        s.playback.volume = None;
    });
    look(&H::new(paused.clone(), Box::new(CantHearView::new(paused)), snap("kitchen-playing")));
    // Can't hear it? while Music Assistant's server isn't connected, and
    // while the app can't read this PC's sound.
    let away = scripted(|s| {
        s.playback.connected = Some(Err(()));
        s.playback.server_away = true;
        s.playback.taking = None;
        s.playback.volume = None;
    });
    look(&H::new(away.clone(), Box::new(CantHearView::new(away)), snap("music-assistant-not-connected")));
    let lost = scripted(|s| s.playback.windows = Some(Err(WindowsSends::InputLost)));
    look(&H::new(lost.clone(), Box::new(CantHearView::new(lost)), snap("kitchen-playing")));
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("kitchen-playing"));
    h.click_link_in("25 ms more delay", "Change…");
    look(&h);
    port.set(|s| s.rejected_shortcut = Some(vec!["Ctrl".into(), "F9".into()]));
    h.run(vec![Event::Key { key: egui::Key::F9, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL }]);
    assert!(h.has("Windows didn’t accept Ctrl+F9. Press other keys for 25 ms more delay… (Esc to cancel)"));
    look(&h);
    for m in 1..=12 {
        let _ = crate::settings::words::date(lang, Date { day: 1, month: m });
    }
    let _ = crate::settings::words::seen(lang, Seen::Yesterday(crate::model::text::LocalTime::new(22, 10)));
    drawn
}

fn welcome_page(snap: Arc<Snapshot>) -> H {
    H::new(scripted(|_| ()), Box::new(FirstRunPage::new(snap.scene.situation.first_run.clone().unwrap())), snap)
}

pub(crate) fn retry_from_welcome_help(situation: crate::model::situation::Situation) -> Command {
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.situation = situation;
    let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
    let mut picker = welcome_page(snap.clone());
    picker.click("Why?");
    let page = match picker.asks().as_slice() {
        [Asked::Open(page)] => page.clone(),
        asks => panic!("Why? should open Help, got {asks:?}"),
    };
    let views = SettingsViews::new(picker.port.clone());
    let mut help = H::new(picker.port, views.view(&page, &snap).unwrap(), snap);
    let retry = help.texts.iter().find(|t| {
        let label = t.text.to_lowercase();
        label.contains("again") || label.starts_with("retry") || label.starts_with("play the chime")
    }).expect("a retry action").text.clone();
    help.click(&retry);
    help.asks().into_iter().find_map(|a| match a {
        Asked::Command(c) => Some(c),
        _ => None,
    }).expect("retry should contact the speaker")
}

pub(crate) fn den_tv_after_reopening(situation: crate::model::situation::Situation) -> Command {
    let mut scene = snap("pc-welcome-code").scene.clone();
    scene.situation = situation;
    let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
    if snap.scene.situation.first_run.is_some() {
        let mut picker = welcome_page(snap);
        picker.click("Den TV");
        if let [Asked::Command(c)] = picker.asks().as_slice() { return c.clone(); }
        panic!("selecting Den TV did not start its test");
    }
    let row = snap.panel.list.rows.iter().find(|row| row.place == Place::Speaker(sid("den"))).unwrap();
    row.command.clone().expect("Den TV should remain selectable")
}

#[test]
fn help_for_an_unheard_first_chime_addresses_the_test_speakers_mute() {
    // Kitchen said it is muted when the chime played. (Where the app
    // doesn't know, Help adds nothing: the rule test below.)
    let port = scripted(|s| {
        s.chime = ChimeCheck::Requested;
        s.chime_muted = Some(true);
    });
    let help = CantHearView::for_speaker(port.clone(), Some(sid("kitchen")));
    let h = H::new(port, Box::new(help), snap("pc-welcome-chime"));
    assert!(h.texts.iter().any(|t| t.text.to_lowercase().contains("mute")),
        "Kitchen fetched the chime at a nonzero level, but Help has no unmute action or advice to check mute on Kitchen");
}

/// The rule Help keeps for the first chime: where it tells someone to raise
/// the volume and the speaker is known to be muted, it says so and offers
/// to unmute it. Where the mute isn't known, or Help doesn't give that
/// advice, nothing is added.
#[test]
fn first_chime_help_offers_unmute_only_for_a_speaker_known_to_be_muted() {
    for check in [ChimeCheck::Waiting, ChimeCheck::Requested, ChimeCheck::Reached, ChimeCheck::Unknown,
        ChimeCheck::NotFetched(None), ChimeCheck::NotReached(None)] {
        let advised = !matches!(check, ChimeCheck::NotFetched(_) | ChimeCheck::NotReached(_));
        for muted in [None, Some(false), Some(true)] {
            let what = format!("{check:?}, muted: {muted:?}");
            let asked = check.clone();
            let port = scripted(move |s| {
                s.chime = asked;
                s.chime_muted = muted;
            });
            let help = CantHearView::for_speaker(port.clone(), Some(sid("kitchen")));
            let mut h = H::new(port, Box::new(help), snap("pc-welcome-chime"));
            let offered = advised && muted == Some(true);
            assert_eq!(h.has("Kitchen is muted."), offered, "{what}");
            assert_eq!(h.has("Unmute"), offered, "{what}");
            if offered {
                h.acts();
                h.click("Unmute");
                assert_eq!(h.acts(), [Act::UnmuteTested(sid("kitchen"))], "{what}");
                assert!(h.asks().is_empty(), "{what}: the PC’s sound isn’t touched");
                h.settle();
                assert!(!h.has("Kitchen is muted.") && !h.has("Unmute"), "{what}: unmuted, the line goes");
            }
        }
    }
    // The test speaker is where the sound plays: its mute is the one the
    // app shows for it, and *Unmute* is the app's own.
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.situation.first_run = Some(crate::model::situation::FirstRunStep::Two { speaker: sid("kitchen"), level: Some(25), limit: 100 });
    for muted in [false, true] {
        scene.volume.place = Some(crate::model::facts::Level { value: 25, muted, limit: None });
        // What it said at an earlier chime doesn't count for it now.
        let port = scripted(move |s| {
            s.chime = ChimeCheck::Requested;
            s.chime_muted = Some(!muted);
        });
        let help = CantHearView::for_speaker(port.clone(), Some(sid("kitchen")));
        let mut h = H::new(port, Box::new(help), Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
        assert_eq!(h.has("Kitchen is muted."), muted, "the place, muted: {muted}");
        if muted {
            h.acts();
            h.click("Unmute");
            assert_eq!(h.asks(), [Asked::Command(Command::SetMuted { owner: VolumeOwner::Speaker(sid("kitchen")), muted: false })]);
            assert!(h.acts().is_empty());
        }
    }
}

/// The rule the address field keeps: once a speaker is added, the next
/// action offered is to try that speaker (its chime in the welcome, a test
/// chime on its own page elsewhere), and the unchanged entry can't be sent
/// again, by the button or by Enter.
#[test]
fn an_added_speaker_is_tried_next_and_its_entry_is_not_sent_twice() {
    use crate::manual_speakers::{validate, ManualKind};
    use crate::model::command::FirstRunAction;
    use crate::model::situation::{RowState, SpeakerNow, WayChoice};
    // The same view once the app lists the new speaker.
    let listed = |snap: &Arc<Snapshot>, id: &SpeakerId, name: &str, can_chime: bool| {
        let mut scene = snap.scene.clone();
        let mut garage = crate::model::samples::seen(id.clone(), name);
        garage.kind = crate::model::facts::SpeakerKind::AirPlay;
        garage.ways = vec![crate::model::samples::way(WayChoice::AirPlaySteady, 2000)];
        garage.way = garage.ways[0].way;
        scene.situation.speakers.push(SpeakerNow { id: id.clone(), way: garage.way, state: RowState::Plain, is_place: false, can_chime });
        scene.speakers.push(garage);
        Arc::new(crate::model::view::view(scene, None, false, 2))
    };
    for (sample, welcome) in [("pc-welcome-none-found", true), ("kitchen-playing", false)] {
        for by_hand in [false, true] {
            let what = format!("{sample}, by hand: {by_hand}");
            let port = scripted(|_| ());
            let view = MissingView::new(port.clone()).with_address("garage.local");
            let mut h = H::new(port.clone(), Box::new(if by_hand { view.by_hand() } else { view }), snap(sample));
            h.acts();
            h.click("Add");
            let (id, name) = if by_hand {
                assert!(matches!(&h.acts()[..], [Act::AddByHand { host, .. }] if host == "garage.local"), "{what}");
                let entry = validate(ManualKind::AirPlay, "", "garage.local", "", &[]).unwrap();
                (sid(&entry.id()), entry.display_name())
            } else {
                assert!(matches!(&h.acts()[..], [Act::Find { .. }]), "{what}");
                port.set(|s| s.probe = Probe::Found { address: "garage.local".into(),
                    ways: vec![Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay }] });
                h.settle();
                assert_eq!(h.acts(), [Act::AddFound { way: Way::AirPlay, name: "Garage".into() }], "{what}");
                let entry = validate(ManualKind::AirPlay, "Garage", "garage.local", "7000", &[]).unwrap();
                (sid(&entry.id()), "Garage".to_string())
            };
            h.settle();
            assert!(h.has(&format!("Added {name}.")), "{what}");
            // Until the app lists it, or where it can't play a chime, no chime is offered.
            assert!(!h.has("Play a test chime"), "{what}: a chime offered on a speaker the app doesn't list");
            let before = h.snap.clone();
            h.snap = listed(&before, &id, &name, false);
            h.settle();
            assert!(!h.has("Play a test chime"), "{what}: a chime offered on a speaker that can't play one");
            h.snap = listed(&before, &id, &name, true);
            h.settle();
            assert!(h.has("Play a test chime"), "{what}: the next action isn't to try {name}");
            // The unchanged entry isn't sent again.
            h.click("Add");
            h.key(egui::Key::Enter);
            assert!(h.acts().is_empty(), "{what}: the same entry was sent a second time");
            h.asks();
            h.click("Play a test chime");
            let expected = if welcome {
                vec![Asked::Command(Command::FirstRunAction(FirstRunAction::Chime(id.clone()))), Asked::Back]
            } else {
                vec![Asked::Command(Command::PlayChime { speaker: id.clone(), confirmed: false }), Asked::Open(Open::SpeakerSettings(id.clone()))]
            };
            assert_eq!(h.asks(), expected, "{what}");
            assert!(h.acts().is_empty(), "{what}");
            // A changed entry is a new one.
            if let Some(field) = h.find("garage.local") {
                h.click_at(field.center());
                h.type_text("2");
                h.acts();
                h.click("Add");
                assert!(h.acts().iter().any(|a| matches!(a, Act::Find { .. } | Act::AddByHand { .. })), "{what}: a changed entry can't be sent");
            }
        }
    }
}

/// What the address field keeps of *the unchanged entry can't be sent
/// again*: it holds for the speaker that was added, by the way it was
/// added, while that speaker is in the list. An address that answered in
/// two ways can still be asked for the other one, and a speaker that was
/// removed can be added again without retyping its address.
#[test]
fn the_other_way_and_a_removed_speaker_can_still_be_added() {
    use crate::manual_speakers::{validate, ManualKind};
    let garage = |kind, way, delay_ms| Found { name: "Garage".into(), kind, delay_ms, way };
    let find = [Act::Find { address: "192.168.20.40".into(), name: String::new() }];
    // Two ways answered; one is added.
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("192.168.20.40")), snap("kitchen-playing"));
    h.acts();
    h.click("Add");
    assert_eq!(h.acts(), find);
    port.set(|s| s.probe = Probe::Found { address: "192.168.20.40".into(),
        ways: vec![garage(SpeakerKind::Sonos, Way::Upnp, 200), garage(SpeakerKind::AirPlay, Way::AirPlay, 2000)] });
    h.settle();
    h.click("AirPlay");
    h.click("Add Garage");
    assert_eq!(h.acts(), [Act::AddFound { way: Way::AirPlay, name: "Garage".into() }]);
    let airplay = validate(ManualKind::AirPlay, "Garage", "192.168.20.40", "7000", &[]).unwrap().id();
    assert_eq!(port.probe(), Probe::Added(airplay));
    h.settle();
    assert!(h.has("Added Garage."));
    // *Add* asks the address again: the app answers with what isn't in the
    // list yet, here the other way, which is added as any one way is.
    h.click("Add");
    assert_eq!(h.acts(), find, "the other way to Garage can't be asked for");
    port.set(|s| s.probe = Probe::Found { address: "192.168.20.40".into(), ways: vec![garage(SpeakerKind::Sonos, Way::Upnp, 200)] });
    h.settle();
    assert_eq!(h.acts(), [Act::AddFound { way: Way::Upnp, name: "Garage".into() }]);
    h.settle();
    assert!(h.has("Added Garage."));
    // Nothing is left to add at this address: the entry isn't sent again.
    h.click("Add");
    h.key(egui::Key::Enter);
    assert!(h.acts().is_empty(), "the same entry was sent again");
    assert!(!h.view.holds_unused_text());
    // The speaker is removed (the app then no longer says it is added):
    // the page stops saying *Added*, and the same address can be sent.
    port.set(|s| s.probe = Probe::Idle);
    h.settle();
    assert!(!h.has("Added Garage."), "Garage was removed and the page still says it is added");
    assert!(h.view.holds_unused_text(), "the address typed is all that is left of it");
    h.click("Add");
    assert_eq!(h.acts(), find, "a removed speaker can't be added again");
}

#[test]
fn a_manual_add_offers_to_test_the_new_speaker_without_adding_it_again() {
    use crate::manual_speakers::{validate, ManualKind};
    let port = scripted(|_| ());
    let view = MissingView::new(port.clone()).with_address("garage.local");
    let mut h = H::new(port, Box::new(view), snap("pc-welcome-none-found"));
    h.click("Enter the details yourself…");
    h.acts();
    h.click("Add");
    assert!(matches!(&h.acts()[..], [Act::AddByHand { host, .. }] if host == "garage.local"));
    let entry = validate(ManualKind::AirPlay, "", "garage.local", "", &[]).unwrap();
    let id = sid(&entry.id());
    let mut scene = h.snap.scene.clone();
    let mut garage = crate::model::samples::seen(id.clone(), &entry.display_name());
    garage.kind = crate::model::facts::SpeakerKind::AirPlay;
    garage.ways = vec![crate::model::samples::way(crate::model::situation::WayChoice::AirPlaySteady, 2000)];
    garage.way = garage.ways[0].way;
    scene.situation.speakers.push(crate::model::situation::SpeakerNow { id: id.clone(), way: garage.way,
        state: crate::model::situation::RowState::Plain, is_place: false, can_chime: true });
    scene.speakers.push(garage);
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("Added garage.local."));
    if h.has("Add") { h.click("Add"); }
    assert!(!h.acts().iter().any(|act| matches!(act, Act::AddByHand { .. })),
        "clicking Add after success submitted garage.local a second time");
    assert!(offers_action(&mut h, |name| {
        let label = name.to_lowercase();
        label.contains("try") || label.contains("chime") || label.contains("test")
    }, |a| matches!(a, Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::Chime(target))
        | Command::PlayTestSound(target) | Command::PlayChime { speaker: target, .. }) if target == &id)),
        "no way to test the newly added speaker here");
}

#[test]
fn welcome_accounts_for_a_video_that_is_the_only_app_making_sound() {
    use crate::model::situation::{Doing, FirstRunStep};
    let mut scene = snap("kitchen-except-an-app").scene.clone();
    scene.situation.doing = Doing::NothingPlaying;
    scene.situation.input_active = false;
    scene.situation.first_run = Some(FirstRunStep::Three { speaker: sid("kitchen") });
    let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert_eq!(h.snap.panel.place.state.text, "Chrome plays on this PC");
    assert!(h.shows("Chrome") || !h.has("Kitchen now plays this PC’s sound"),
        "welcome says Kitchen plays the PC’s sound while the only audible app, Chrome, is still local");
}

/// Exercise the visible actions by clicking them. Their wording may differ
/// between the welcome, Settings and sound checks.
fn offers_action(h: &mut H, label: impl Fn(&str) -> bool, wanted: impl Fn(&Asked) -> bool) -> bool {
    h.ctx.enable_accesskit();
    h.settle();
    let choices: Vec<_> = h.tree.as_ref().unwrap().nodes.iter()
        .filter(|(_, node)| matches!(node.role(), egui::accesskit::Role::Button | egui::accesskit::Role::Link)
            && node.name().is_some_and(&label))
        .map(|(_, node)| bounds(node).center()).collect();
    choices.into_iter().any(|at| {
        h.click_at(at);
        h.asks().iter().any(&wanted)
    })
}

#[test]
fn a_local_output_is_offered_throughout_the_listening_checks() {
    let back = Command::Switch { place: Place::ThisPc, way: None };
    for check in [ChimeCheck::Waiting, ChimeCheck::Requested, ChimeCheck::Reached, ChimeCheck::Unknown,
        ChimeCheck::NotFetched(None), ChimeCheck::NotReached(None)] {
        let port = scripted(|s| s.chime = check);
        let help = CantHearView::for_speaker(port.clone(), Some(sid("kitchen")));
        let mut h = H::new(port, Box::new(help), snap("pc-welcome-chime"));
        h.click("Use this PC for now");
        assert_eq!(h.asks(), [Asked::Command(Command::StayOnThisPc), Asked::Command(Command::FirstRunAction(
            crate::model::command::FirstRunAction::Close)), Asked::Back]);
    }
    for sample in ["kitchen-playing", "airplay-recovery", "apps-panel-playing", "music-assistant-playing"] {
        for taking in [Taking::Yes, Taking::CantTell, Taking::NotAsking { two_ways: false }, Taking::Paused, Taking::OtherReader("Radio".into())] {
            let port = scripted(|s| s.playback.taking = Some(taking));
            let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap(sample));
            h.click("Switch to this PC");
            assert_eq!(h.asks(), [Asked::Command(back.clone())], "{sample}");
        }
    }
    let mut h = speaker_in("kitchen", "airplay-recovery", |_| ());
    h.click("Check the delay");
    h.click("Start ticks");
    assert!(!h.has("Switch to this PC"));
    h.click("I hear no ticks");
    h.click("Switch to this PC");
    assert_eq!(h.asks(), [Asked::Command(back)]);
}

#[test]
fn welcome_completion_accounts_for_the_browser_still_playing_on_this_pc() {
    use crate::model::situation::FirstRunStep;
    let mut scene = snap("kitchen-except-an-app").scene.clone();
    scene.situation.first_run = Some(FirstRunStep::Three { speaker: sid("kitchen") });
    let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.snap.panel.place.state.text.contains("Chrome"));
    assert!(h.shows("Chrome") || !h.has("Kitchen now plays this PC’s sound"),
        "welcome claims Kitchen plays the PC's sound while Chrome is playing locally");
}

#[test]
fn welcome_and_playback_status_follow_the_same_speaker_and_sound() {
    use crate::model::{scene::PlaybackIssue, situation::FirstRunStep};
    for (sample, issue, expected) in [
        ("kitchen-playing", None, "Playing"),
        ("kitchen-except-an-app", None, "Playing · Chrome on this PC"),
        ("kitchen-nothing-playing", None, "Nothing playing"),
        ("kitchen-except-an-app", Some(PlaybackIssue::NoReader), "Not playing yet"),
        ("apps-panel-playing", Some(PlaybackIssue::OtherReader), "Connected to Kitchen."),
        ("airplay-recovery", Some(PlaybackIssue::ClockNotReached), "Not playing yet"),
        ("music-assistant-playing", Some(PlaybackIssue::Disconnected), "Not connected"),
    ] {
        let mut scene = snap(sample).scene.clone();
        scene.playback_issue = issue;
        scene.situation.first_run = Some(FirstRunStep::Three { speaker: scene.situation.place_speaker().unwrap().clone() });
        // The person said *I heard it*: the title may say that the speaker plays.
        scene.situation.heard_at_welcome = true;
        let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
        assert_eq!(h.snap.panel.place.state.text, expected, "{sample}");
        assert_eq!(crate::model::phone::status(&h.snap).place.state, expected);
        assert!(h.snap.tray.tooltip.contains(expected) && h.snap.cli_status.contains(expected));
        let bar = h.view.bar(&h.snap);
        if expected == "Playing" {
            assert_eq!(bar.title, "Kitchen now plays this PC’s sound");
        } else {
            assert_eq!(bar.title, h.snap.panel.place.name);
            assert_eq!(bar.line.as_deref(), Some(expected));
        }
    }
}

/// The README tells a newcomer which sentence to expect after *I heard it*.
/// The welcome says it only while something plays on this PC (on a first
/// start often nothing does, the chime being the app's own sound): the
/// README promises it on the same condition.
#[test]
fn the_readme_promises_the_welcomes_now_plays_sentence_as_the_welcome_gives_it() {
    use crate::model::situation::FirstRunStep;
    let title = "Kitchen now plays this PC’s sound";
    let after_i_heard_it = |sample: &str| {
        let mut scene = snap(sample).scene.clone();
        scene.situation.first_run = Some(FirstRunStep::Three { speaker: sid("kitchen") });
        scene.situation.heard_at_welcome = true;
        let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
        h.view.bar(&h.snap).title
    };
    assert_eq!(after_i_heard_it("kitchen-playing"), title);
    assert_ne!(after_i_heard_it("kitchen-nothing-playing"), title, "with nothing playing the welcome doesn’t say it");
    let readme = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../README.md")).unwrap();
    let words = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    let promises: Vec<&str> = words.split(". ").filter(|sentence| sentence.contains("now plays this PC’s sound")).collect();
    assert!(!promises.is_empty(), "set-up: the README quotes the sentence");
    for sentence in promises {
        assert!(sentence.contains("I heard it") && sentence.contains("once something is playing"), "{sentence}");
    }
}

#[test]
fn reopening_sound_settings_still_offers_the_mixer_for_windows_app_assignments() {
    let port = scripted(|s| s.general.what_plays = Some(WhatPlays::OnlySentApps));
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("apps-panel-playing"));
    h.flip("Send only selected apps to the speaker");
    assert_eq!(port.general().what_plays, Some(WhatPlays::Everything));
    h.view.hidden();
    h.snap = snap("kitchen-playing");
    h.settle();
    assert!(offers_action(&mut h, |s| s.contains("app") || s.contains("mixer"), |a| *a == Asked::Open(Open::VolumeMixer)),
        "the mixer link disappeared on reopening Settings");
}

#[test]
fn the_mixer_and_buffered_recovery_remain_available_when_pages_reopen() {
    for (mode, sample) in [
        (WhatPlays::Everything, "kitchen-playing"),
        (WhatPlays::OnlySentApps, "apps-panel-playing"),
    ] {
        let port = scripted(|s| s.general.what_plays = Some(mode));
        let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap(sample));
        h.click("Select apps in Windows…");
        assert_eq!(h.asks(), [Asked::Open(Open::VolumeMixer)]);
    }
    let mut h = speaker_in("kitchen", "airplay-recovery", |_| ());
    h.click("Check the delay");
    h.click("Start ticks");
    h.view.hidden();
    h.settle();
    h.click("Back to Buffered");
    assert_eq!(h.asks(), [Asked::Command(Command::BackToBuffered(sid("kitchen")))]);
}

#[test]
fn a_listener_can_switch_to_this_pc_directly_when_all_speaker_checks_pass() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("Everything this PC can check looks right."));
    assert!(h.snap.scene.situation.can_switch_to_pc());
    assert!(offers_action(&mut h, |s| s.contains("PC"), |a| matches!(a, Asked::Command(
        Command::Switch { place: Place::ThisPc, .. } | Command::StayOnThisPc | Command::SwitchOutput(_)
    ))), "all checks passed but the page offers no local switch");
}

pub(crate) fn use_this_pc_for_now(situation: crate::model::situation::Situation) -> Vec<Command> {
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.situation = situation;
    let mut page = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    page.click("Use this PC for now");
    page.asks().into_iter().filter_map(|ask| match ask {
        Asked::Command(c) => Some(c),
        _ => None,
    }).collect()
}

#[test]
fn first_run_shows_the_output_note_and_its_action_above_the_speakers() {
    for (sample, title, command) in [
        ("pc-welcome-repair", "The Stream To Speaker output device is missing", Command::RepairOutput),
        ("pc-welcome-output-turned-off", "The Stream To Speaker output device is turned off in Windows", Command::TurnOnOutput),
    ] {
        let mut page = welcome_page(snap(sample));
        let heading = page.texts.iter().find(|text| text.text == title).unwrap();
        let theme = crate::ui::theme::Theme::of(&page.ctx);
        assert_eq!(heading.galley.job.sections[0].format.font_id, theme.strong(crate::surface::grid::BODY));
        assert!(page.has("App needs repair"));
        assert!(page.find("Repair").unwrap().bottom() <= page.find("Kitchen").unwrap().top());
        page.click("Repair");
        assert_eq!(page.asks(), [Asked::Command(command)]);
    }
}

#[test]
fn first_run_explains_routing_for_chosen_apps() {
    for (sample, chimed, title) in [
        ("pc-welcome-pick", true, "Where should selected apps play?"),
        ("pc-welcome-chime", false, "Play selected apps on Kitchen?"),
        ("pc-welcome-chime", true, "Did you hear the chime on Kitchen?"),
        ("kitchen-welcome-done", true, "Kitchen is ready for selected apps"),
    ] {
        let mut scene = snap(sample).scene.clone();
        scene.situation.only_some_apps = true;
        if !chimed {
            if let Some(crate::model::situation::FirstRunStep::Two { level, .. }) = &mut scene.situation.first_run {
                *level = None;
            }
        }
        let mut page = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
        assert!(page.has(title), "{title}");
        assert!(!page.shows("this PC’s sound"));
        if sample == "kitchen-welcome-done" {
            assert!(page.has("Start the app you want to select and play something so Windows lists it. Set its output device in Windows to the one with “Stream To Speaker” in its name. Windows remembers your choice. Some apps need to restart before the change takes effect. To undo this, choose Default."));
            assert!(page.has("Selected apps are silent whenever Stream To Speaker isn’t running."));
            let warning = page.find("Selected apps are silent whenever Stream To Speaker isn’t running.").unwrap();
            let icon = page.find("Click the icon or open Stream To Speaker from the Start menu to return to your speakers and volume.").unwrap();
            assert!(warning.top() >= icon.bottom());
            assert!(warning.bottom() <= page.find("Start when I sign in to Windows").unwrap().top());
            page.click("Select apps in Windows…");
            assert_eq!(page.asks(), [Asked::Open(Open::VolumeMixer)]);
        } else if sample == "pc-welcome-chime" {
            assert!(page.has(if chimed {
                "If you did, selected apps will play on Kitchen."
            } else {
                "Kitchen can’t play a test chime first. Switch to it, then play something in a selected app."
            }));
        }
    }
}

pub(crate) fn draw_welcome_words() {
    welcome_pages_and_their_controls();
    for sample in ["pc-welcome-no-speaker-chosen", "pc-welcome-no-speaker-before-switch"] {
        let mut page = welcome_page(snap(sample));
        assert!(page.has("No speaker chosen") && page.has("You can choose a network speaker when you’re ready."));
        page.click("Close");
        assert_eq!(page.asks(), [Asked::Command(Command::CloseNote)]);
    }
    let mut page = welcome_page(snap("kitchen-welcome-done"));
    for (location, words) in [(crate::shell::tray_guide::Location::Taskbar, "The app’s icon is in the system tray on the taskbar."),
        (crate::shell::tray_guide::Location::Overflow, "Open the ^ arrow (Show hidden icons) in the system tray on the taskbar to find the app’s icon.")] {
        location.set(&page.ctx);
        page.settle();
        assert!(page.has(words));
    }
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.search.searching = true;
    let searching = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(searching.has("Searching for more speakers…"));
    first_run_explains_routing_for_chosen_apps();
    welcome_without_chime();
    for sample in ["pc-welcome-pick", "pc-welcome-busy", "pc-welcome-looking", "pc-welcome-none-found", "pc-welcome-chime", "kitchen-welcome-done"] {
        welcome_page(snap(sample));
    }
    welcome_page(snap("pc-welcome-mixed"));
    welcome_page(snap("pc-welcome-pair-only"));
    for sample in ["pc-welcome-chime", "pc-welcome-volume-limit"] {
        let port = scripted(|_| ());
        let view = CantHearView::for_speaker(port.clone(), Some(sid("kitchen")));
        H::new(port, Box::new(view), snap(sample));
    }
}

#[test]
fn welcome_pages_and_their_controls() {
    use crate::model::command::FirstRunAction as A;
    let command = |a| Asked::Command(Command::FirstRunAction(a));
    let page = |name| welcome_page(snap(name));
    let ordered = |h: &H, words: &[&str]| {
        let mut texts = h.texts.iter();
        for word in words {
            assert!(texts.any(|t| t.text == *word), "missing or out of order: {word} in {:?}", h.texts.iter().map(|t| &t.text).collect::<Vec<_>>());
        }
        assert_clean(&h.texts, h.width, words[0]);
    };
    let engine = ScriptedEngine::new("pc-welcome-pick");
    let mut scene = engine.snapshot().scene.clone();
    for speaker in &mut scene.speakers { speaker.used_here = false; }
    engine.publish(scene);
    // None used from this PC yet: the panel lists every speaker all the
    // same, as the welcome does.
    assert_eq!(engine.snapshot().panel.list.rows.len(), engine.snapshot().scene.speakers.len());
    let mut h = welcome_page(engine.snapshot());
    ordered(&h, &["Where should this PC’s sound play?", "Choose a speaker to try a short chime.", "Bedroom", "Kitchen", "Office", "New speakers appear here as they’re found.", "Speaker missing?", "Settings", "Use this PC for now"]);
    assert!(!h.view.has_back(&h.snap) && !h.has("This PC") && !h.has("Can’t hear it?"));
    assert_eq!(h.find("Kitchen").unwrap().left(), 46.0);
    h.click("Kitchen");
    assert_eq!(h.asks(), [command(A::Chime(sid("kitchen")))]);
    h.click_at(egui::pos2(358.0, h.find("Kitchen").unwrap().center().y));
    assert_eq!(h.asks(), [command(A::Chime(sid("kitchen")))], "the gear slot belongs to the row");
    h.click("Settings");
    assert_eq!(h.asks(), [Asked::Open(Open::Settings)]);
    assert!(page("pc-welcome-looking").has("Searching for speakers…"));
    let mut h = page("pc-welcome-none-found");
    assert!(!h.has("Choose a speaker to try a short chime.") && !h.has("Click a speaker to play this PC’s sound on it."));
    ordered(&h, &["No network speakers in the list yet.",
        "This app supports Sonos, other UPnP speakers and AirPlay speakers such as HomePods and Apple TVs. Switch the speaker on and connect it to the same network as this PC.",
        "For a Bluetooth speaker, pair it with Windows, then choose it in Windows’ sound settings.", "Open Windows’ sound settings",
        "Stream To Speaker can’t play to Chromecast or other Google Cast speakers.", "Search again", "Speaker missing?", "Settings", "Use this PC for now"]);
    assert!(!h.has("Why?"));
    h.click("Search again");
    assert_eq!(h.asks(), [Asked::Command(Command::SearchAgain)]);
    h.click("Use this PC for now");
    assert_eq!(h.asks(), [Asked::Command(Command::StayOnThisPc), command(A::Close)]);
    h.click("Speaker missing?");
    assert_eq!(h.asks(), [Asked::Open(Open::SpeakerMissing(None))]);
    let mut h = page("pc-welcome-busy");
    ordered(&h, &["Kitchen", "Kitchen is playing something else. A test chime stops it, and it may not start again by itself.", "Play a test chime", "Cancel", "Living Room + Dining Room"]);
    for (label, yes) in [("Cancel", false), ("Play a test chime", true)] {
        h.click(label);
        assert_eq!(h.asks(), [Asked::Command(Command::Confirm { seq: 7, yes })]);
    }

    let mut h = page("pc-welcome-chime");
    ordered(&h, &["Did you hear the chime on Kitchen?", "If you did, this PC’s sound will play on Kitchen.", "I heard it", "I didn’t hear it", "Kitchen volume", "25", "Play it again", "Choose another speaker"]);
    assert!(h.view.has_back(&h.snap) && !h.has("Bedroom"));
    h.key(egui::Key::Tab);
    h.key(egui::Key::Enter);
    assert_eq!(h.asks(), [Asked::Open(Open::CantHear(Some(sid("kitchen"))))]);
    h.click_at(egui::pos2(170.0, h.find("25").unwrap().center().y));
    let levels = h.asks();
    assert!(matches!(levels.last(), Some(Asked::Command(Command::FirstRunAction(A::ChimeVolume(v)))) if *v > 25));
    assert!(!h.has("Use Kitchen anyway"));
    assert_eq!(h.find("I heard it").unwrap().center().y, h.find("I didn’t hear it").unwrap().center().y);
    for (word, act) in [("Choose another speaker", A::ChooseAnother), ("I heard it", A::Heard), ("Play it again", A::ChimeAgain)] {
        h.click(word);
        assert_eq!(h.asks(), [command(act)]);
    }
    h.click("I didn’t hear it");
    let dest = Open::CantHear(Some(sid("kitchen")));
    assert_eq!(h.asks(), [Asked::Open(dest.clone())]);
    let views = SettingsViews::new(h.port.clone());
    let mut help = H::new(h.port.clone(), views.view(&dest, &h.snap).unwrap(), h.snap.clone());
    assert!(help.has("This PC can’t tell whether the chime reached Kitchen."));
    assert!(help.has("If you heard the chime in another room, that speaker is called “Kitchen” in this app."));
    assert!(!help.has("Open network settings"));
    for (check, line) in [
        (ChimeCheck::Waiting, "Waiting for Kitchen to ask for the chime…"),
        (ChimeCheck::Requested, "This PC received a request for the chime on Kitchen."),
        (ChimeCheck::Reached, "Kitchen connected back to this PC during the chime."),
        (ChimeCheck::NotReached(None), "Kitchen hasn’t connected back to this PC."),
        (ChimeCheck::NotFetched(None), "This PC hasn’t received a request for the chime on Kitchen."),
    ] {
        help.port.set(|s| s.chime = check);
        help.settle();
        assert!(help.has(line), "{line}");
    }
    assert!(!help.has("Kitchen volume") && !help.shows("Turn up the volume"));
    help.click("Open Windows Security");
    assert_eq!(help.asks(), [Asked::Open(Open::WindowsSecurity)]);
    help.click("Use Kitchen anyway");
    assert_eq!(help.asks(), [command(A::UseWithoutChecking), Asked::Back]);
    help.port.set(|s| s.chime = ChimeCheck::NotFetched(Some(("Wi-Fi".into(), false))));
    help.settle();
    help.click("Open network settings");
    assert_eq!(help.asks(), [Asked::Open(Open::NetworkSettings)]);
    help.click("Play it again");
    assert_eq!(help.asks(), [command(A::ChimeAgain)]);
    help.click("Choose another speaker");
    assert_eq!(help.asks(), [command(A::ChooseAnother), Asked::Back]);
    let mut h = page("kitchen-welcome-done");
    ordered(&h, &["Kitchen now plays this PC’s sound", "If the connection to Kitchen fails, the sound moves to this PC and the app tells you why.", "Click the icon or open Stream To Speaker from the Start menu to return to your speakers and volume.", "Start when I sign in to Windows", "Done"]);
    assert!(!h.view.has_back(&h.snap));
    h.flip("Start when I sign in to Windows");
    assert_eq!(h.asks(), [command(A::StartAtSignIn(false))]);
    h.click("Done");
    assert_eq!(h.asks(), [command(A::Done)]);
}

fn welcome_without_chime() -> H {
    let mut scene = snap("pc-welcome-chime").scene.clone();
    if let Some(crate::model::situation::FirstRunStep::Two { level, .. }) = &mut scene.situation.first_run {
        *level = None;
    }
    welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)))
}

#[test]
fn a_speaker_without_a_chime_offers_the_switch_without_a_volume() {
    let mut page = speaker_in("office", "pc-welcome-pick", |_| ());
    let mut scene = page.snap.scene.clone();
    scene.situation.speakers.iter_mut().find(|s| s.id == sid("office")).unwrap().can_chime = false;
    page.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    page.settle();
    assert!(!page.has("Play a test chime"));
    assert!(page.has("Switch to Office"));
    let mut h = welcome_without_chime();
    for text in ["Play this PC’s sound on Kitchen?", "Kitchen can’t play a test chime first. Switch to it, then play something on this PC to check.",
        "Switch to Kitchen", "Choose another speaker"] {
        assert!(h.has(text), "{text}");
    }
    for text in ["I heard it", "I didn’t hear it", "Play it again", "Use Kitchen without checking", "Kitchen volume"] { assert!(!h.has(text), "{text}"); }
    h.click("Switch to Kitchen");
    assert_eq!(h.asks(), [Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::UseWithoutChecking))]);
}

#[test]
fn a_first_run_failure_outlives_its_row_and_shows_once_above_the_list() {
    use crate::model::situation::{PickFailed, PickWhy, SwitchBy, SwitchFrom};
    let mut scene = snap("pc-welcome-pick").scene.clone();
    let speaker = sid("kitchen");
    scene.situation.pick_failed = Some(PickFailed { password_request: None, speaker: speaker.clone(), why: PickWhy::NotResponding, by: SwitchBy::FirstRun, from: SwitchFrom::Window });
    scene.speakers.retain(|s| s.id != speaker);
    let (title, sentence) = crate::model::notes::didnt_get_ready(&scene, &speaker, &PickWhy::NotResponding);
    let mut h = welcome_page(Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
    assert_eq!(h.texts.iter().filter(|t| t.text == title).count(), 1);
    assert!(h.find(&title).unwrap().bottom() <= h.find("Bedroom").unwrap().top());
    assert!(!h.has(&sentence));
    scene.situation.pick_failed = None;
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(!h.has(&title));
}

#[test]
fn first_run_failure_under_its_speaker_offers_the_secret_it_needs() {
    use crate::model::situation::{PickFailed, PickWhy, SwitchBy, SwitchFrom};
    let mut scene = snap("pc-welcome-pick").scene.clone();
    for why in [PickWhy::Refused, PickWhy::CouldntStart, PickWhy::NoNetwork, PickWhy::NotResponding,
        PickWhy::NotFound, PickWhy::WrongSecret(crate::model::state::Secret::Code), PickWhy::NeedsSecret(crate::model::state::Secret::Code),
        PickWhy::WrongSecret(crate::model::state::Secret::Password), PickWhy::NeedsSecret(crate::model::state::Secret::Password)] {
        scene.situation.pick_failed = Some(PickFailed { password_request: None, speaker: sid("kitchen"), why: why.clone(), by: SwitchBy::FirstRun, from: SwitchFrom::Window });
        let (title, sentence) = crate::model::notes::didnt_get_ready(&scene, &sid("kitchen"), &why);
        let h = welcome_page(Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
        let mut h = h;
        let line = h.find(&title).unwrap();
        assert!(h.find("Kitchen").unwrap().bottom() <= line.top() && line.bottom() <= h.find("Office").unwrap().top());
        assert!(!h.has(&sentence));
        match why {
            PickWhy::NeedsSecret(crate::model::state::Secret::Code) | PickWhy::WrongSecret(crate::model::state::Secret::Code) => {
                h.click("Enter the code…");
                assert_eq!(h.asks(), [Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::Chime(sid("kitchen"))))]);
            }
            PickWhy::NeedsSecret(crate::model::state::Secret::Password) | PickWhy::WrongSecret(crate::model::state::Secret::Password) => {
                h.click("Enter the password…");
                assert_eq!(h.asks(), [Asked::Open(Open::WelcomePassword(sid("kitchen")))]);
            }
            _ => {}
        }
    }
}

#[test]
fn welcome_done_follows_the_place_and_its_note() {
    use crate::model::situation::{FirstRunStep, Standing};
    for sample in ["pc-plain", "pc-kitchen-stopped-responding", "pc-headphones-connected"] {
        let mut scene = snap(sample).scene.clone();
        scene.situation.first_run = Some(FirstRunStep::Three { speaker: sid("kitchen") });
        if sample == "pc-plain" { scene.situation.standing.push(Standing::WindowsDidntSwitch { speaker: sid("kitchen") }); }
        let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
        let crate::model::panel::About::Note(note) = &snap.panel.about else { panic!("{sample}") };
        let mut h = welcome_page(snap.clone());
        assert!(h.has(&snap.panel.place.name) && h.has(&note.title) && h.has(&note.sentence));
        assert!(!h.shows("now plays") && !h.shows("it moves to this PC") && !h.has("Switch to this PC"));
        if let Some(button) = &note.button {
            h.click(&button.label);
            let expected = match &button.command { Command::Open(o) => Asked::Open(o.clone()), c => Asked::Command(c.clone()) };
            assert_eq!(h.asks(), [expected]);
        }
    }
    let mut scene = snap("pc-kitchen-stopped-responding").scene.clone();
    scene.situation.first_run = Some(FirstRunStep::Three { speaker: sid("kitchen") });
    scene.situation.only_some_apps = true;
    scene.start_at_sign_in = false;
    let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.shows("If it doesn’t start when you sign in to Windows, open it to hear them again."));
}

#[test]
fn leaving_a_reopened_welcome_keeps_the_playing_speaker() {
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.situation.first_run = Some(crate::model::situation::FirstRunStep::One);
    let mut h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(!h.has("Use this PC for now"));
    h.click("Close");
    assert_eq!(h.asks(), [Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::Close))]);
}

#[test]
fn welcome_done_without_tray_omits_the_icon_sentence() {
    let snap = snap("kitchen-welcome-done");
    let mut page = FirstRunPage::new(snap.scene.situation.first_run.clone().unwrap());
    page.tray = false;
    let h = H::new(scripted(|_| ()), Box::new(page), snap);
    assert!(h.has("Kitchen now plays this PC’s sound") && h.has("Switch to this PC"));
    assert!(!h.shows("system tray") && !h.shows("Start menu"));
}

#[test]
fn welcome_with_search_off_never_shows_a_search_in_progress() {
    use crate::model::facts::SearchPhase;
    for empty in [false, true] {
        let mut scene = snap("pc-welcome-pick").scene.clone();
        if empty { scene.speakers.clear(); }
        scene.search.phase = SearchPhase::Off;
        let search = crate::model::panel::first_run_search(&scene);
        assert!(search.is_none());
        let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
        assert!(!h.has("No network speakers in the list yet."));
        assert_eq!(h.shows("This app supports Sonos"), empty);
        assert_eq!(h.has("Not searching for speakers: speaker search was turned off when the app was started."), empty);
        assert!(!h.shows("Looking for") && !h.shows("Searching"));
    }
}

#[test]
fn step_two_shows_only_its_speakers_failure_title() {
    use crate::model::situation::{FirstRunStep, PickFailed, PickWhy, SwitchBy, SwitchFrom};
    let mut scene = snap("pc-welcome-chime").scene.clone();
    for chimed in [false, true] {
        if let Some(FirstRunStep::Two { level, .. }) = &mut scene.situation.first_run { *level = chimed.then_some(25); }
        for speaker in [sid("kitchen"), sid("office")] {
            let why = PickWhy::Refused;
            scene.situation.pick_failed = Some(PickFailed { password_request: None, speaker: speaker.clone(), why: why.clone(), by: SwitchBy::Switch, from: SwitchFrom::Tray });
            let (title, sentence) = crate::model::notes::didnt_get_ready(&scene, &speaker, &why);
            let h = welcome_page(Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
            assert_eq!(h.has(&title), speaker == sid("kitchen"));
            assert!(!h.has(&sentence));
        }
    }
}

#[test]
fn step_one_offers_a_chime_only_if_a_listed_speaker_can_play_one() {
    let mut scene = snap("pc-welcome-pick").scene.clone();
    scene.speakers.retain(|s| s.id == sid("kitchen"));
    for available in [false, true] {
        scene.situation.speakers.iter_mut().find(|s| s.id == sid("kitchen")).unwrap().can_chime = available;
        let h = welcome_page(Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
        assert_eq!(h.has("Choose a speaker to try a short chime."), available);
        assert_eq!(h.has("Choose a speaker to continue."), !available);
    }
}

#[test]
fn step_three_shows_how_to_start_the_music_assistant_input() {
    use crate::model::situation::{FirstRunStep, Standing};
    let mut scene = snap("music-assistant-playing").scene.clone();
    scene.situation.first_run = Some(FirstRunStep::Three { speaker: SpeakerId::music_assistant() });
    scene.situation.standing.push(Standing::MusicAssistantNotStarted);
    let mut h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
    let stays = h.find("If the connection to Music Assistant fails, the sound moves to this PC and the app tells you why.").unwrap();
    assert!(h.has("Music Assistant") && !h.shows("now plays"));
    let title = h.find("Music Assistant hasn’t started playing").unwrap();
    assert!(stays.bottom() <= title.top());
    assert!(h.has("In Music Assistant, play this PC’s line-in, or set Music Assistant to play it automatically."));
    h.click("How to start it");
    assert_eq!(h.asks(), [Asked::Open(Open::MusicAssistantHowTo)]);
}

#[test]
fn the_speaker_page_links_to_delay_shortcuts_in_settings() {
    let label = "Keyboard shortcuts for the delay…";
    for (scenario, visible) in [
        ("office-playing", true),
        ("kitchen-least-delay", true),
        ("kitchen-playing", true),
        ("kitchen-fixed-way", false),
        ("kitchen-changing-way", false),
    ] {
        for on in [false, true] {
            let mut h = speaker_in("kitchen", scenario, |s| s.general.shortcuts.as_mut().unwrap().on = on);
            assert_eq!(h.has(label), visible, "{scenario}, shortcuts on = {on}");
            assert!(!h.shows("From the keyboard"), "{scenario}");
            for key in ["Ctrl+Win+Comma", "Ctrl+Win+Period"] {
                assert!(!h.shows(key), "{scenario} shows {key}");
            }
            if visible {
                h.click(label);
                assert_eq!(h.asks(), [Asked::Open(Open::DelayShortcutSettings)]);
            }
        }
    }
}

#[test]
fn opening_the_delay_shortcuts_scrolls_to_and_focuses_the_switch() {
    let port = scripted(|_| ());
    let snapshot = snap("kitchen-playing");
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snapshot.clone());
    h.vs.cap = Some(220.0);
    h.settle();
    h.view = SettingsViews::new(port).view(&Open::DelayShortcutSettings, &snapshot).unwrap();
    for _ in 0..12 { h.run(vec![]); }
    let label = h.find("Keyboard shortcuts for the delay").unwrap();
    assert!(label.height() > 10.0 && label.bottom() <= 220.0);
    let focused = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id)).unwrap();
    assert!((focused.rect.center().y - label.center().y).abs() < 35.0);
    h.key(egui::Key::Space);
    assert!(h.acts().iter().any(|act| matches!(act, Act::Shortcuts(_))));
}

#[test]
fn recording_keeps_shift_for_the_large_step() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    let press = |key, modifiers| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
    for (what, key) in [("less delay", egui::Key::ArrowDown), ("more delay", egui::Key::ArrowUp)] {
        h.click_link_in(&format!("25 ms {what}"), "Change…");
        assert_eq!(h.acts(), [Act::RecordShortcuts(true)]);
        let modifiers = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        h.run(vec![press(egui::Key::F9, modifiers)]);
        h.run(vec![Event::Key { key: egui::Key::F9, physical_key: None, pressed: false, repeat: false, modifiers }]);
        assert!(h.has(&format!("Shift is reserved for the 100 ms step. Press other keys for 25 ms {what}… (Esc to cancel)")), "{what}");
        assert!(h.acts().is_empty());
        h.run(vec![press(key, egui::Modifiers::CTRL)]);
        assert!(matches!(h.acts().as_slice(), [Act::ShortcutKeys(_), Act::RecordShortcuts(false)]));
        h.settle();
    }
    let saved = h.port.general().shortcuts.unwrap();
    assert_eq!([saved.remove, saved.add], ["Down", "Up"].map(|key| vec![String::from("Ctrl"), key.into()]));
}

#[test]
fn shortcut_lines_distinguish_windows_errors() {
    use crate::platform::KeyStatus::*;
    let port = scripted(|s| {
        let keys = s.general.shortcuts.as_mut().unwrap();
        keys.status = [Rejected, Taken, Rejected];
        keys.remove = vec!["Ctrl".into(), "Win".into(), ",".into()];
        keys.add = vec!["Ctrl".into(), "Win".into(), ".".into()];
    });
    let h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("Ctrl+Win+Comma. Windows didn’t accept this shortcut."));
    assert!(h.shows("Ctrl+Win+Period. This shortcut is already in use. Choose another."));
}

#[test]
fn shortcut_names_spell_out_punctuation() {
    let punctuation = [",", ".", ";", "/", "\\", "-", "=", "'", "`", "[", "]", "+"].map(String::from);
    assert_eq!(crate::settings::words::shortcut_name(&punctuation),
        "Comma+Period+Semicolon+Slash+Backslash+Minus+Equals+Quote+Backtick+Left Bracket+Right Bracket+Plus");
}

#[test]
fn a_held_answer_on_any_page_cannot_answer_a_new_question_with_the_same_words() {
    let p = scripted(|_| ());
    let mut routing = snap("question").scene.clone();
    routing.situation.confirm_under_routing = Some(crate::model::situation::RoutingQuestion::StartSwitch);
    let settings = H::new(p.clone(), Box::new(SettingsView::new(p.clone())),
        Arc::new(crate::model::view::view(routing, None, false, 1)));
    let mut chime = snap("pc-welcome-chime").scene.clone();
    chime.situation.confirm_in_panel = snap("question").scene.situation.confirm_in_panel.clone();
    let chime = Arc::new(crate::model::view::view(chime, None, false, 1));
    let help = H::new(p.clone(), Box::new(CantHearView::for_speaker(p, Some(sid("kitchen")))), chime.clone());
    for mut h in [settings, speaker_in("kitchen", "question", |_| ()), welcome_page(snap("pc-welcome-busy")), welcome_page(chime), help] {
        let crate::model::panel::About::Question(q) = &h.snap.panel.about else { panic!("no question") };
        for label in [q.yes.label.clone(), q.no.label.clone()] {
            // The speaker page also has an ordinary switch button above its question.
            let pos = h.texts.iter().rfind(|t| t.text == label).unwrap().rect.center();
            let button = |pressed| Event::PointerButton { pos, pressed, button: egui::PointerButton::Primary, modifiers: Default::default() };
            h.run(vec![Event::PointerMoved(pos), button(true)]);
            let mut scene = h.snap.scene.clone();
            scene.situation.confirm_in_panel.as_mut().unwrap().seq += 1;
            h.snap = Arc::new(crate::model::view::view(scene, None, false, h.snap.version + 1));
            h.run(vec![button(false)]);
            assert!(h.asks().is_empty(), "{label}");
            h.click_at(pos);
            let seq = h.snap.scene.situation.confirm_in_panel.as_ref().unwrap().seq;
            assert!(matches!(h.asks().as_slice(), [Asked::Command(Command::Confirm { seq: answered, .. })] if *answered == seq), "{label}");
        }
    }
}

#[test]
fn the_routing_question_can_be_answered_under_the_setting() {
    for yes in [false, true] {
        let port = scripted(|s| s.general.what_plays = Some(WhatPlays::OnlySentApps));
        let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
        let apps = "Send only selected apps to the speaker";
        h.flip(apps);
        let mut scene = h.snap.scene.clone();
        let question = crate::model::samples::shown(crate::model::situation::Confirm::ScreenReader {
            speaker: sid("kitchen"), way: crate::model::situation::WayChoice::Native,
        });
        let words = crate::model::notes::question(&scene, &question);
        scene.situation.confirm_in_panel = Some(question);
        scene.situation.confirm_under_routing = Some(crate::model::situation::RoutingQuestion::TakePlayback);
        h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
        h.settle();
        let title = h.texts.iter().find(|t| t.text == words.title).unwrap();
        assert!(title.rect.top() >= h.find(apps).unwrap().bottom());
        let format = &title.galley.job.sections[0].format;
        let theme = crate::ui::theme::Theme::of(&h.ctx);
        assert_eq!(format.font_id, theme.strong(crate::ui::theme::size::BODY));
        assert_eq!(format.color, theme.c.text);
        assert!(h.has(&words.sentence));
        assert!(h.has("Play this PC’s sound on Kitchen"));
        h.click(if yes { "Play this PC’s sound on Kitchen" } else { "Cancel" });
        assert_eq!(h.asks(), [Asked::Command(Command::Confirm { seq: 7, yes })]);
    }
}

#[test]
fn group_volume_words_match_the_coordinators_advertised_controls() {
    use crate::{app::App, settings::real::AppSettings, ssdp::{DiscoveryState, Renderer}, user_config::UserConfig};
    let id = "uuid:living";
    let mut leader = Renderer::sonos_for_tests(id, "Living Room", "192.0.2.20");
    leader.group_members.push("Dining Room".into());
    leader.group_rendering_control_control_url = None;
    assert!(leader.group_volume_control_url().is_none());
    let discovery = DiscoveryState::new();
    discovery.replace(vec![leader]);
    let app = App::with_settings(App::test_config(), UserConfig::in_memory(), Some(discovery), None);
    let settings = Arc::new(AppSettings::new(app));
    let h = H::new(scripted(|_| ()), Box::new(SpeakerOptions::new(settings, id)), snap("pc-plain"));
    assert!(h.shows("Living Room") && h.shows("Dining Room"));
    assert!(!h.shows("The volume moves both"), "the page promises group volume with only a room control");
}

/// A Sonos group's page says whose settings these are, which rooms play
/// along and what the volume moves; a Sonos speaker's says how to play in
/// more rooms, any other speaker's that the sound plays on one at a time.
#[test]
fn a_groups_page_says_which_rooms_play_and_what_the_volume_moves() {
    let h = speaker("living");
    assert!(h.shows("These are Living Room’s settings. Dining Room plays along while the two are grouped. The volume moves both."));
    assert!(h.shows("To play in more rooms, group them in the Sonos app. The group shows here as one row."));
    assert!(h.shows("Sonos keeps the group’s volume as the average of its rooms"));
    let three = speaker_in("living", "kitchen-playing", |s| {
        let page = s.pages.iter_mut().find(|p| p.row.id == "living").unwrap();
        page.group = Some(GroupRooms { group_volume: true, leader: "Living Room".into(), others: vec!["Dining Room".into(), "Kitchen".into(), "Patio".into()] });
    });
    assert!(three.shows("These are Living Room’s settings. Dining Room, Kitchen and Patio play along while they are grouped. The volume moves all of them."));
    let pair = speaker("bedroom");
    assert!(pair.shows("This PC’s sound plays on one speaker, or one Sonos group, at a time."));
    assert!(!pair.shows("These are"));
}

#[test]
fn skipped_release_has_only_check_now_in_both_views() {
    let port = scripted(|s| s.about.updates.state = UpdateState::Skipped { version: "2.1.0".into() });
    let views: Vec<Box<dyn ViewContent>> = vec![Box::new(super::AboutView::new(port.clone())), Box::new(SettingsView::new(port.clone()))];
    for view in views {
        let mut h = H::new(port.clone(), view, snap("pc-plain"));
        assert!(h.has("You skipped version 2.1.0."));
        assert!(!h.has("Update now") && !h.has("Open the download page"));
        h.click("Check now");
        assert_eq!(h.acts(), [Act::CheckNow]);
    }
}

#[test]
fn a_disconnected_adapter_can_be_changed_to_all_networks() {
    let port = scripted(|s| {
        let n = s.speakers.networks.as_mut().unwrap();
        n.chosen = Some("missing".into());
        n.looking = Looking::AdapterOff { adapter: "USB Ethernet".into() };
    });
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("pc-plain"));
    assert_eq!(h.acts(), [Act::ResetProbe]);
    assert!(!h.has("Search again"));
    h.click("Search all networks");
    assert_eq!(h.acts(), [Act::LookOn(None)]);
    h.port.set(|s| s.speakers.networks.as_mut().unwrap().chosen = Some("missing".into()));
    h.settle();
    h.click("USB Ethernet");
    h.click("All networks");
    assert_eq!(h.acts(), [Act::LookOn(None)]);
}

#[test]
fn help_follows_the_failed_speaker_and_offers_its_own_action() {
    let port = scripted(|s| {
        s.playback.speaker = None;
        s.discovery.lines.push(FindLine::Profile { network: "Office".into(), private: false });
    });
    let target = sid("kitchen");
    let snapshot = snap("pc-kitchen-stopped-responding");
    assert_eq!(snapshot.panel.links[0].command, Command::Open(Open::CantHear(Some(target.clone()))));
    let page = || Box::new(CantHearView::for_speaker(port.clone(), Some(target.clone())));
    let mut h = H::new(port.clone(), page(), snapshot);
    assert!(h.has("You’re checking Kitchen. Your sound is on this PC.") && h.has("Kitchen stopped responding"));
    assert!(h.has("Windows treats “Office” as a public network."));
    h.click("Search only on Wi-Fi");
    assert_eq!(h.acts(), [Act::LookOnlyOn("wifi".into())]);
    h.click("Open network settings");
    assert_eq!(h.asks(), [Asked::Open(Open::NetworkSettings)]);
    h.click("Try Kitchen again");
    assert_eq!(h.asks(), [Asked::Command(Command::TryAgain(target.clone()))]);
    let mut scene = h.snap.scene.clone();
    scene.situation.only_some_apps = true;
    scene.situation.note = None;
    h.snap = Arc::new(crate::model::view::view(scene.clone(), None, false, 2));
    h.settle();
    assert!(h.has("You’re checking Kitchen. Your selected apps are set to play on this PC."));
    assert!(h.has("Check that Kitchen is switched on and on the same network as this PC."));
    scene.situation.speakers.iter_mut().find(|r| r.id == target).unwrap().state = crate::model::situation::RowState::NotFound;
    h.snap = Arc::new(crate::model::view::view(scene.clone(), None, false, 3));
    h.settle();
    h.click("Speaker missing?");
    assert_eq!(h.asks(), [Asked::Open(Open::SpeakerMissing(Some(target.clone())))]);
    scene.situation.speakers.iter_mut().find(|r| r.id == target).unwrap().state = crate::model::situation::RowState::Plain;
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 4));
    h.settle();
    assert!(h.has("Switch to Kitchen to check its sound."));
    h.click("Switch to Kitchen");
    assert_eq!(h.asks(), [Asked::Command(Command::Switch { place: crate::model::Place::Speaker(target), way: None })]);
}

#[test]
fn missing_names_the_room_its_address_or_last_sighting_and_its_return() {
    let target = sid("garage");
    let port = scripted(|s| {
        s.pages.iter_mut().find(|s| s.row.id == "garage").unwrap().details.address = Some("192.168.1.9".into());
    });
    let page = Box::new(MissingView::new(port.clone()).for_target(Some(target.clone())));
    let mut h = H::new(port.clone(), page, snap("kitchen-playing"));
    assert!(h.has("Garage was added by its address and isn’t responding at 192.168.1.9."));
    assert!(h.has("Check that the speaker is on. If its address changed, add it below with its new address."));
    port.set(|s| s.pages.iter_mut().find(|s| s.row.id == "garage").unwrap().row.added_by_address = false);
    h.settle();
    assert!(h.has("This PC can’t find Garage."));
    assert!(h.has("Last found yesterday 22:10. It appears again when this PC finds it on the network."));
    let mut scene = h.snap.scene.clone();
    scene.situation.speakers.iter_mut().find(|s| s.id == target).unwrap().state = crate::model::situation::RowState::Plain;
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("This PC found Garage."));
}

#[test]
fn playback_help_names_the_pc_output_or_the_player_that_needs_attention() {
    let port = scripted(|s| s.playback.speaker = None);
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port.clone())), snap("pc-output-wont-play"));
    let output = h.snap.panel.place.output.clone().unwrap();
    assert!(h.has(&format!("Windows can’t play on this PC’s {output}.")));
    assert!(h.has("Another app may be using this output on its own, or the output may have stopped responding. Stream To Speaker keeps trying. You can choose another output under This PC, or pick a speaker."));
    h.click("Open Windows’ sound settings");
    assert_eq!(h.asks(), [Asked::Open(Open::SoundSettings)]);
    h.snap = snap("pc-no-output");
    h.settle();
    assert!(h.has("Connect speakers or headphones to this PC, or pick a speaker in the panel."));
    assert!(!h.has("Open Windows’ sound settings"));
    port.set(|s| s.playback.speaker = Some("Kitchen".into()));
    h.snap = snap("kitchen-away");
    h.settle();
    assert!(h.has("Kitchen didn’t respond") && h.has("If Kitchen still can’t play when sound starts, the sound plays on this PC.") && !h.has("Play a test chime"));
    assert!(!h.has("A VPN or a firewall on this PC blocks connections like this."));
    // This PC refused the connection: the check says so, what does that,
    // and what to do.
    h.snap = snap("kitchen-away-blocked-here");
    h.settle();
    assert!(h.has("This PC is blocking the connection to Kitchen") && !h.has("Kitchen didn’t respond"));
    assert!(h.has("A VPN or a firewall on this PC blocks connections like this."));
    assert!(h.has("In the VPN’s settings, allow access to the local network, or disconnect the VPN. In a firewall, allow Stream To Speaker."));
    assert!(h.has("Try Kitchen again"));
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.situation.standing.push(crate::model::situation::Standing::PausedPlayer { speaker: sid("kitchen"), app: "Spotify".into() });
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("Kitchen paused Spotify.") && h.has("To hear Spotify again, press play in Spotify on this PC."));
}

#[test]
fn a_shared_name_explains_how_to_identify_and_rename_the_speaker() {
    let mut h = speaker_in("kitchen", "twins", |_| ());
    let tops = ["Play a test chime", "Another speaker is also named Kitchen. Play a test chime to hear which one this is, then give it its own name below.", "Name in this app", "Delay"]
        .map(|label| h.find(label).unwrap().top());
    assert!(tops.windows(2).all(|pair| pair[0] < pair[1]));
    let mut scene = h.snap.scene.clone();
    scene.situation.speakers.iter_mut().find(|s| s.id == sid("kitchen")).unwrap().can_chime = false;
    h.snap = Arc::new(crate::model::view::view(scene, None, false, 2));
    h.settle();
    assert!(h.has("Another speaker is also named Kitchen. You can give this one its own name below."));
    assert!(!speaker("kitchen").shows("Another speaker is also named"));
}

#[test]
fn the_welcome_picker_shows_a_discovered_room_after_a_rest() {
    let port = scripted(|_| ());
    let mut h = H::new(port, Box::new(FirstRunPage::new(crate::model::situation::FirstRunStep::One)), snap("pc-welcome-looking"));
    let at = h.find("Searching for speakers…").unwrap().center();
    h.run(vec![Event::PointerMoved(at)]);
    h.snap = snap("pc-welcome-pick");
    h.settle();
    assert!(h.has("Searching for speakers…") && !h.has("Kitchen"));
    h.frame += 20;
    h.settle();
    assert!(h.has("Kitchen"));
    h.type_text("living");
    h.frame += 40;
    h.key(egui::Key::Space);
    assert!(h.asks().is_empty());
    h.type_text("room");
    h.key(egui::Key::Enter);
    assert_eq!(h.asks(), [Asked::Command(Command::FirstRunAction(crate::model::command::FirstRunAction::Chime(sid("living"))))]);

    let mut h = welcome_page(snap("pc-welcome-looking"));
    h.key(egui::Key::Tab);
    h.snap = snap("pc-welcome-pick");
    h.settle();
    h.key(egui::Key::Enter);
    assert_eq!(h.asks(), [Asked::Open(Open::SpeakerMissing(None))], "discovery stole focus from the link");
}

#[test]
fn setup_uses_the_current_connection_and_can_pick_music_assistant() {
    let port = scripted(|s| {
        s.ma.found_by = None;
        s.ma.paired_with = vec![("old".into(), "Old server".into())];
    });
    let mut settings = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap("pc-plain"));
    assert!(settings.has("Music Assistant isn’t connected right now."));
    settings.click("Music Assistant’s settings");
    assert_eq!(settings.asks(), [Asked::Open(Open::MusicAssistantSettings)]);
    assert!(settings.acts().is_empty());
    port.set(|s| { s.ma.found_by = Some("New server".into()); s.ma.played = Some(None); });
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port.clone())), snap("pc-plain"));
    assert!(h.has("Being set up") && !h.has("Send this PC’s sound to Music Assistant"));
    port.set(|s| { s.ma.paired_connection = true; s.ma.played = None; });
    h.settle();
    assert!(h.has("Being set up"));
    h.click("Send this PC’s sound to Music Assistant");
    assert_eq!(h.asks(), [Asked::Command(Command::Switch { place: Place::MusicAssistant, way: None })]);
    port.set(|s| { s.ma.picked = true; s.ma.previous_name = Some("Earlier name".into()); });
    h.settle();
    assert!(h.shows("Music Assistant is picked. Play something on this PC.") && !h.has("Send this PC’s sound to Music Assistant"));
    port.set(|s| s.ma.played = Some(None));
    h.settle();
    assert!(h.has("Ready") && h.shows("Earlier name") && h.has("Music Assistant gets this name the next time it connects."));
    assert!(h.shows("give it only to a server you run.") && h.has("Copy token"));
    assert!(!h.shows("SP:0") && !h.shows("••••"));
    h.click("Show the token");
    assert!(h.shows("SP:0"));
    h.click("Hide the token");
    assert!(!h.shows("SP:0"));
}

#[test]
fn two_servers_with_the_same_name_can_be_told_apart_before_unpairing() {
    let port = scripted(|s| {
        s.ma.paired_with = ["old", "live"].map(|id| (id.into(), "Music Assistant".into())).to_vec();
        s.ma.paired_connection = true;
        s.ma.connected_at = Some(("live".into(), "192.168.1.15".parse().unwrap()));
    });
    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
    assert!(h.shows("Music Assistant (device ID old)"));
    h.click_link_in("Paired with Music Assistant at 192.168.1.15.", "Unpair");
    assert!(h.shows("Unpair Music Assistant at 192.168.1.15?"));
    h.click("Unpair");
    assert_eq!(h.acts(), [Act::Unpair("live".into())]);
    assert_eq!(h.port.music_assistant().paired_with.len(), 1);
    assert!(!h.port.music_assistant().paired_connection);
}

#[test]
fn a_failed_save_does_not_confirm_that_the_speaker_password_was_forgotten() {
    use crate::{app::App, settings::real::AppSettings, user_config::UserConfig};
    let id = "airplay:KITCHEN";
    let mut cfg = UserConfig::unsaveable();
    cfg.airplay_passwords.insert(id.into(), "sample-password".into());
    cfg.speaker_settings.entry(id.into()).or_default().seen_name = Some("Kitchen".into());
    let app = App::with_settings(App::test_config(), cfg, None, None);
    let settings = Arc::new(AppSettings::new(app.clone()));
    let mut h = H::new(scripted(|_| ()), Box::new(SpeakerOptions::new(settings, id)), snap("pc-plain"));
    h.click_link("Forget the password");
    assert!(app.settings_unsaved());
    assert!(!h.shows("Password forgotten."), "the page confirms deletion while settings cannot be saved");
}

#[test]
fn credentials_can_be_forgotten_independently() {
    let mut pending = speaker_in("kitchen", "kitchen-playing", |s| {
        s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap().password_removal_unsaved = true;
    });
    assert!(pending.shows("The app has stopped using the password."));
    pending.click("Save again");
    assert_eq!(pending.acts(), [Act::SaveAgain]);
    let mut h = speaker_in("kitchen", "kitchen-playing", |s| {
        let page = s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap();
        page.saved_password = true;
        page.saved_pairing = true;
    });
    h.click_link("Forget the password");
    assert_eq!(h.acts(), [Act::ForgetPassword("kitchen".into())]);
    assert!(h.shows("Password forgotten."));
    h.click_link("Forget the pairing…");
    assert!(h.shows("Forget this PC’s pairing with Kitchen?"));
    h.click("Cancel");
    assert!(h.acts().is_empty());
    h.click_link("Forget the pairing…");
    h.click("Forget the pairing");
    assert_eq!(h.acts(), [Act::ForgetPairing("kitchen".into())]);
    assert!(!h.shows("This PC is paired with"));
}

#[test]
fn settings_puts_daily_choices_first_and_keeps_a_save_warning_on_editing_pages() {
    let port = scripted(|_| ());
    let snap = snap("notice-settings-save");
    let mut h = H::new(port.clone(), Box::new(SettingsView::new(port.clone())), snap.clone());
    let mut y = 0.0;
    for label in ["General", "Start when I sign in to Windows", "Show pop-ups about where the sound is playing",
        "Sound", "Send only selected apps to the speaker", "Use the speaker as the default communication device",
        "Switch back to this PC after 30 minutes with nothing playing",
        "Keyboard shortcuts for the delay", "Other devices on this network", "When a device you didn’t pick plays the stream", "Let Music Assistant play this PC’s sound", "Control from your phone",
        "Show the code and link", "Let scripts and home automation control this app"] {
        let r = h.find(label).unwrap();
        assert!(r.top() > y, "{label}");
        y = r.bottom();
    }
    let label = "Open the settings folder";
    h.click_link(label);
    assert_eq!(h.asks(), [Asked::Open(Open::SettingsFolder)]);
    let mut speaker = H::new(port.clone(), Box::new(SpeakerOptions::new(port, "kitchen")), snap);
    speaker.click_link(label);
    assert_eq!(speaker.asks(), [Asked::Open(Open::SettingsFolder)]);
    assert!(speaker.find("Name in this app").unwrap().top() < speaker.find("Delay").unwrap().top());
}

#[test]
fn checks_this_pcs_current_output_and_volume() {
    use crate::model::situation::Doing;
    let mut scene = snap("pc-plain").scene.clone();
    let owner = VolumeOwner::PcOutput(scene.situation.pc_output.clone().unwrap());
    for (doing, level, muted, line, action) in [
        (Doing::Playing, 40, false, "This PC can’t check what you hear.", None),
        (Doing::Playing, 40, true, "This PC is muted.", Some(("Unmute", Asked::Command(Command::SetMuted { owner: owner.clone(), muted: false })))),
        (Doing::Playing, 0, false, "This PC’s volume is 0.", Some(("Set to 20", Asked::Command(Command::SetVolume { owner, level: 20 })))),
        (Doing::OutputWontPlay, 40, false, "Windows can’t play on this PC’s Speakers", Some(("Open Windows’ sound settings", Asked::Open(Open::SoundSettings)))),
        (Doing::NothingPlaying, 40, false, "Nothing on this PC is playing right now.", None),
        (Doing::NothingToPlayOn, 40, false, "Connect speakers or headphones", None),
    ] {
        scene.situation.doing = doing;
        scene.situation.input_active = false;
        let volume = scene.volume.pc.as_mut().unwrap();
        volume.value = level;
        volume.muted = muted;
        let port = scripted(|s| s.playback.speaker = None);
        let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), Arc::new(crate::model::view::view(scene.clone(), None, false, 1)));
        assert!(h.shows(line), "{line}");
        if let Some((button, expected)) = action {
            h.click(button);
            assert_eq!(h.asks(), [expected]);
        }
    }
    scene.situation.doing = Doing::NothingPlaying;
    scene.situation.input_active = true;
    let port = scripted(|s| s.playback.speaker = None);
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    assert!(h.has("Nothing is playing on Speakers."));
    assert!(!h.has("Nothing on this PC is playing right now."));
}

#[test]
fn missing_speaker_address_advice_matches_the_available_protocols() {
    let port = scripted(|s| s.speakers.sendspin = Some(true));
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
    let advice = h.texts.iter().filter(|t| t.text.contains("another network")).map(|t| t.text.clone()).collect::<Vec<_>>();
    let promises_any_speaker = advice.iter().any(|line| {
        line.contains("address") && !["AirPlay", "UPnP", "Sonos", "Sendspin"].iter().any(|kind| line.contains(kind))
    });
    h.click("Enter the details yourself…");
    h.click("AirPlay");
    assert!(h.has("UPnP"), "manual protocol menu is open");
    assert!(!promises_any_speaker || h.has("Sendspin speaker") || h.has("Sendspin"),
        "address advice promises every speaker while the manual choices are AirPlay and UPnP: {advice:?}");
}

#[test]
fn manual_address_has_one_add_and_preserves_the_address_when_switching_modes() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port).with_address("garage.local")), snap("pc-plain"));
    h.click("Enter the details yourself…");
    assert_eq!(h.texts.iter().filter(|t| t.text == "Add").count(), 1);
    assert!(h.shows("Leave this empty") && !h.has("7000"));
    h.click("Let the app find the details");
    assert!(h.has("garage.local") && !h.has("Port"));
    h.click("Enter the details yourself…");
    h.acts();
    h.click("Add");
    assert_eq!(h.acts(), [Act::AddByHand { airplay: true, host: "garage.local".into(), port: String::new(), description: String::new(), name: String::new() }]);
}

#[test]
fn missing_help_follows_its_speaker() {
    use crate::model::situation::RowState;
    let id = sid("garage");
    let mut scene = snap("pc-plain").scene.clone();
    let port = scripted(|s| {
        let page = s.pages.iter_mut().find(|p| p.row.id == "garage").unwrap();
        page.row.added_by_address = true;
        page.details.address = Some("garage.local".into());
    });
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).for_target(Some(id.clone()))), snap("pc-plain"));
    assert!(h.has("Garage was added by its address and isn’t responding at garage.local."));
    port.set(|s| s.pages.iter_mut().find(|p| p.row.id == "garage").unwrap().row.added_by_address = false);
    h.settle();
    assert!(h.has("This PC can’t find Garage."));
    for (state, line, button, command) in [
        (RowState::NotResponding, "Garage is on the network but isn’t responding.", "Try Garage again", Command::TryAgain(id.clone())),
        (RowState::Plain, "This PC found Garage.", "Switch to Garage", Command::Switch { place: Place::of_speaker(&id), way: None }),
    ] {
        scene.situation.speakers.iter_mut().find(|r| r.id == id).unwrap().state = state;
        h.snap = Arc::new(crate::model::view::view(scene.clone(), None, false, 1));
        h.settle();
        assert!(h.has(line));
        h.click(button);
        assert_eq!(h.asks(), [Asked::Command(command)]);
    }
}

#[test]
fn truth_the_zero_volume_remedy_respects_every_limit() {
    for limit in (0..=100).map(Some).chain([None]) {
        check_zero_limit(limit);
    }
}

fn check_zero_limit(limit: Option<u8>) {
    let mut scene = snap("kitchen-playing").scene.clone();
    scene.volume.place.as_mut().unwrap().limit = limit;
    let port = scripted(|s| s.playback.volume = Some(Err(Volume::Zero)));
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), Arc::new(crate::model::view::view(scene, None, false, 1)));
    let target = limit.unwrap_or(100).min(20);
    if target == 0 {
        assert!(h.has("Kitchen’s volume limit is 0."));
        h.click("Change volume limit");
        assert_eq!(h.asks(), [Asked::Open(Open::SpeakerVolumeLimit(sid("kitchen")))]);
    } else {
        h.click(&format!("Set to {target}"));
        assert_eq!(h.asks(), [Asked::Command(Command::SetVolume { owner: VolumeOwner::Speaker(sid("kitchen")), level: target })]);
    }
}

#[test]
fn the_volume_limit_link_focuses_the_slider_in_a_short_window() {
    let port = scripted(|_| ());
    let snapshot = snap("kitchen-playing");
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port.clone())), snapshot.clone());
    h.vs.cap = Some(220.0);
    h.view = SettingsViews::new(port).view(&Open::SpeakerVolumeLimit(sid("kitchen")), &snapshot).unwrap();
    for _ in 0..12 { h.run(vec![]); }
    let focused = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id)).unwrap();
    assert!(focused.rect.top() >= 0.0 && focused.rect.bottom() <= 220.0);
    h.key(egui::Key::ArrowLeft);
    assert!(h.acts().iter().any(|act| matches!(act, Act::VolumeLimit(id, _) if id == "kitchen")));
}

#[test]
fn both_exact_editors_set_the_delay_the_listener_sees() {
    use crate::delay::check::{Measurement, Route, Setting};
    use crate::model::{facts::DelayFrom, phone, situation::WayChoice, PortCore, Surface};
    use crate::stream_profile::StreamProfile;
    for from in [DelayFrom::Measured(260), DelayFrom::Measured(35), DelayFrom::Asked, DelayFrom::Reported] {
        for on_phone in [false, true] {
            let app = crate::app::App::for_tests();
            let mut driver = crate::engine::place_driver::PlaceDriver::new(app.clone(),
                crate::platform::fake::FakePlatform::new().platform(), Default::default(), std::time::Instant::now());
            app.set_delay_to("kitchen", 150).unwrap();
            let status = app.delay_status_of("kitchen");
            if let DelayFrom::Measured(ms) = from {
                let setting = Setting { route: Route::Upnp(StreamProfile::Legacy), own_ms: status.figure.own_ms,
                    floor_ms: status.figure.floor_ms, change_ms: status.change_ms };
                app.user_config.lock().unwrap().speaker_settings.entry("kitchen".into()).or_default()
                    .checked_delay.insert(WayChoice::Native, Measurement { setting, ms });
            }
            let snapshot = || {
                let mut scene = snap("kitchen-playing").scene.clone();
                let way = &mut scene.speakers.iter_mut().find(|s| s.id == sid("kitchen")).unwrap().ways[0];
                let status = app.delay_status_of("kitchen");
                way.delay.own_ms = status.figure.own_ms;
                way.delay.change_ms = status.change_ms;
                let limits = status.limits.unwrap();
                way.range = crate::model::facts::DelayRange { max_removed_ms: limits.remove_ms, max_added_ms: limits.add_ms };
                way.delay.from = app.checked_delay_ms(&status, way.way, true).map_or(from, DelayFrom::Measured);
                crate::model::view::view(scene, None, false, 1)
            };
            let port = Arc::new(PortCore::new(snapshot()));
            assert!(app.engine_port.set(Arc::downgrade(&port)).is_ok());
            let page = crate::remote::for_app(app.clone());
            let (send, commands) = std::sync::mpsc::channel();
            let before = port.snapshot();
            app.set_command_sink(Box::new(move |_, cmd| {
                send.send(cmd).unwrap();
                let (reply, ticket) = crate::model::command::ticket();
                reply.send(crate::model::Outcome { result: Ok(crate::model::Effect::Done), snapshot: before.clone() });
                ticket
            }));
            let shown = if let DelayFrom::Measured(ms) = from { ms } else { 150 };
            let delay = page.status().unwrap().delay.unwrap();
            let exact = delay.exact.unwrap();
            let settings = scripted(|_| ());
            let mut h = H::new(settings.clone(), Box::new(SpeakerOptions::new(settings, "kitchen")), port.snapshot());
            let figure = if shown == 35 { "about 0.035 s".into() } else { format!("about 0.{} s", shown / 10) };
            assert!(h.shows(&figure));
            assert_eq!(exact.label, "Delay");
            let way = &h.snap.scene.speaker(&sid("kitchen")).unwrap().ways[0];
            let shift = i64::from(shown) - 150;
            let (low, high) = way.bounds();
            let shifted = |ms: u32| (i64::from(ms) + shift).max(0) as u32;
            assert_eq!((exact.min_ms, exact.max_ms), (shifted(low), shifted(high)));
            assert!(exact.range.contains(&format!("from {} to {} ms", shifted(low), shifted(high))));
            assert!(exact.below.contains(&format!("{} ms", shifted(low))));
            assert!(exact.above.contains(&format!("{} ms", shifted(high))));
            let command = if on_phone {
                assert_eq!(exact.ms, shown);
                page.delay(Some("kitchen"), Some(&delay.connection), crate::http_server::DelayAsk::Heard(311)).unwrap();
                let Command::PhoneControl { target, command } = commands.recv().unwrap() else { panic!("missing phone guard") };
                assert_eq!(target, phone::delay_connection(&h.snap.scene));
                *command
            } else {
                h.click(&exact.open);
                assert!(h.has(&shown.to_string()), "{from:?}: desktop field should open at {shown} ms");
                assert!(h.has(&exact.range));
                h.type_text("311");
                h.click("Set");
                let Asked::Command(command) = h.asks().pop().unwrap() else { panic!("missing Set command") };
                command
            };
            driver.command(if on_phone { Surface::Phone } else { Surface::Panel }, &command).unwrap();
            h.snap = port.publish(snapshot());
            h.settle();
            assert!(h.shows("about 0.311 s"), "{from:?}, phone={on_phone}, {command:?}");
            let delay = page.status().unwrap().delay.unwrap();
            assert!(delay.ways.unwrap().options.iter().any(|opt| opt.chosen && opt.gives.contains("about 0.311 s")));
            assert_eq!(delay.exact.unwrap().ms, 311);
            app.request_shutdown();
        }
    }
}

#[test]
fn truth_sendspin_switch_describes_disconnection() {
    for on in [false, true] {
        let port = scripted(|s| s.speakers.sendspin = Some(on));
        let mut h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
        assert!(h.has("Use Sendspin speakers"));
        assert!(h.shows("Turning this off disconnects any Sendspin speaker you’re using."));
        h.flip("Use Sendspin speakers");
        assert!(h.acts().contains(&Act::SendspinSpeakers(!on)));
    }
}

#[test]
fn truth_welcome_opens_sound_help_for_the_speaker() {
    for sample in ["kitchen-welcome-done", "apps-first-done"] {
        let mut h = welcome_page(snap(sample));
        h.click("Can’t hear it?");
        assert_eq!(h.asks(), [Asked::Open(Open::CantHear(Some(sid("kitchen"))))]);
    }
}

#[test]
fn disconnected_playback_help_names_the_room_at_the_connect_action() {
    let port = scripted(|s| {
        s.playback.speaker = Some("Kitchen".into());
        s.playback.connected = Some(Err(()));
        s.playback.taking = None;
        s.playback.volume = None;
    });
    let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
    // The button says where the sound will play, in the panel's form, right
    // under the step it mends. No button says only "Connect".
    let status = h.find("Not connected.").unwrap();
    let button = h.find("Play on Kitchen").expect("the action omits Kitchen");
    assert!(button.top() >= status.bottom() && button.top() - status.bottom() <= 40.0, "{button:?} under {status:?}");
    assert!(!h.has("Connect"));
}

/// The rule: the button that connects again in *Can't hear it?* names the
/// speaker it connects to, whichever place the sound has, at each width.
#[test]
fn the_button_that_connects_again_names_its_speaker() {
    for (sample, name) in [("kitchen-playing", "Kitchen"), ("office-playing", "Office"), ("music-assistant-playing", "Music Assistant")] {
        for (width, scale) in [(crate::surface::panel::WIDTH, 1.0), (crate::surface::panel::WIDTH, 2.0), (320.0, 1.0)] {
            let port = scripted(|s| {
                s.playback.speaker = Some(name.into());
                s.playback.connected = Some(Err(()));
                s.playback.taking = None;
                s.playback.volume = None;
            });
            let mut h = H::sized(port.clone(), Box::new(CantHearView::new(port.clone())), snap(sample), width, scale);
            let label = format!("Play on {name}");
            assert!(h.has("Not connected.") && !h.has("Connect"), "{sample} at {width}");
            let button = h.find(&label).unwrap_or_else(|| panic!("{sample} at {width}: no {label:?}"));
            assert!(button.left() >= 0.0 && button.right() <= width, "{sample} at {width}: {button:?}");
            h.click(&label);
            assert_eq!(port.acts(), vec![Act::Reconnect], "{sample} at {width}");
        }
    }
}

#[test]
fn help_without_a_local_output_names_only_the_speaker_being_checked() {
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(CantHearView::for_speaker(port, Some(sid("kitchen")))), snap("pc-no-output"));
    assert!(h.has("You’re checking Kitchen."));
    assert!(!h.shows("sound is on this PC"));
}

#[test]
fn an_inactive_fixed_way_has_no_delay_change_to_hear() {
    let mut fixed = snap("kitchen-fixed-way").scene.clone();
    fixed.situation.doing = crate::model::situation::Doing::NothingPlaying;
    let port = scripted(|_| ());
    let h = H::new(port.clone(), Box::new(SpeakerOptions::new(port, "kitchen")), Arc::new(crate::model::view::view(fixed, None, false, 1)));
    assert!(h.has("Kitchen isn’t playing now."));
    assert!(!h.shows("you’ll hear a change"));
    // Its ways are headed as what will be used, not as what is happening.
    assert!(h.has("How this PC will send sound to Kitchen") && !h.shows("How this PC sends sound to"));
}

#[test]
fn only_airplay_help_explains_what_airplay_reports() {
    let detail = "HomePods and other AirPlay speakers accept the stream and report faults, but not whether they play.";
    for (sample, airplay) in [("kitchen-playing", false), ("kitchen-fixed-way", true)] {
        let port = scripted(|s| {
            s.playback.taking = Some(Taking::CantTell);
            s.playback.on_short = false;
        });
        let help = H::new(port.clone(), Box::new(CantHearView::new(port)), snap(sample));
        assert_eq!(help.has(detail), airplay);
        assert!(help.has("This PC can’t tell whether Kitchen is playing."));
    }
}

#[test]
fn truth_other_outputs_and_readers_never_confirm_the_selected_destination() {
    let port = scripted(|s| s.playback.speaker = None);
    let mut h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("pc-sound-on-headphones"));
    assert!(h.has("Windows is playing sound on Headphones."));
    assert!(!h.has("Windows is playing sound on Speakers.") && !h.shows("check its connection and volume"));
    h.click("Open the Windows volume mixer");
    assert_eq!(h.asks(), [Asked::Open(Open::VolumeMixer)]);
    for taking in [Taking::Renderer("Kitchen".into()), Taking::OtherReader("Desk radio".into()), Taking::CantTell] {
        let port = scripted(|s| s.playback.taking = Some(taking.clone()));
        let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-playing"));
        assert_eq!(h.has("Kitchen is getting the sound."), matches!(taking, Taking::Renderer(_)));
        if matches!(taking, Taking::OtherReader(_)) {
            assert!(h.shows("Desk radio is getting the sound."));
            assert!(!h.shows("Everything this PC can check looks right.") && !h.shows("first broken step"));
        }
    }
}

#[test]
fn reported_partial_checks_describe_only_what_they_observed() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("garage.local")), snap("kitchen-playing"));
    port.set(|s| s.probe = Probe::Nothing { address: "garage.local".into() });
    h.settle();
    assert!(h.shows("The app couldn’t identify a speaker at garage.local.") && h.has("Enter the details yourself…"));

    for sent in [true, false] {
        let port = scripted(|s| {
            let observed = WindowsSends::AppsElsewhere(vec![
                ("Chrome".into(), "Headphones".into()), ("Music".into(), "Headphones".into()), ("Game".into(), "Speakers".into()),
            ]);
            s.playback.windows = Some(if sent { Ok(observed) } else { Err(observed) });
        });
        let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("kitchen-except-an-app"));
        for (app, output) in [("Chrome", "Headphones"), ("Music", "Headphones"), ("Game", "Speakers")] {
            assert!(h.shows(&format!("{app} is playing on this PC’s {output}.")));
        }
        assert!(!h.shows("The rest goes"));
        assert!(!h.snap.panel.place.state.text.contains("except"));
    }
}

#[test]
fn reported_address_results_label_every_estimate() {
    let port = scripted(|_| ());
    let mut h = H::new(port.clone(), Box::new(MissingView::new(port.clone()).with_address("garage.local")), snap("kitchen-playing"));
    h.ctx.enable_accesskit();
    let ways = [
        Found { name: "Garage".into(), kind: SpeakerKind::Sonos, delay_ms: 200, way: Way::Upnp },
        Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay },
    ];
    for found in [&ways[..1], &ways[1..], &ways[..]] {
        port.set(|s| s.probe = Probe::Found { address: "garage.local".into(), ways: found.to_vec() });
        h.settle();
        for f in found {
            let estimate = format!("{} delay", crate::settings::words::about(crate::model::Lang::English, f.delay_ms));
            assert!(h.shows(&estimate), "{found:?}");
            if found.len() > 1 {
                assert!(h.tree.as_ref().unwrap().nodes.iter().any(|(_, n)| n.role() == egui::accesskit::Role::RadioButton && n.description() == Some(estimate.as_str())));
            }
        }
    }
}

#[test]
fn reported_setup_and_connection_help_follow_the_observed_result() {
    for failed in [false, true] {
        for code in [None, Some(("482917".to_owned(), Some(120)))] {
            for paused in [false, true] {
                for paired in [false, true] {
                    let port = scripted(|s| {
                        s.ma.offer = Some(true);
                        s.ma.paused = paused;
                        s.ma.paired_with.clear();
                        s.ma.found_by = None;
                        s.ma.paired_connection = paired;
                        s.ma.code = code.clone();
                        s.ma.failed = failed.then(|| "no socket".into());
                    });
                    let mut h = H::new(port.clone(), Box::new(MusicAssistantView::new(port)), snap("kitchen-playing"));
                    assert_eq!(h.shows("Type the 6-digit code"), !failed && !paused && !paired && code.is_some(), "failed={failed}, paired={paired}, code={code:?}");
                    assert_eq!(h.shows("choose Pair device"), !failed && !paused && !paired);
                    if paused && !paired && !failed {
                        assert!(h.has("Code pairing paused"));
                        h.click_link("Allow pairing again");
                        assert_eq!(h.acts(), [Act::AllowPairingAgain]);
                    }
                    if failed { assert!(h.shows("Couldn’t start") && !h.shows("Being set up")); }
                }
            }
        }
    }

    for not_reached in [false, true] {
        for short in [false, true] {
            for public in [false, true] {
                let port = scripted(|s| {
                    s.playback.taking = Some(Taking::CantTell);
                    s.playback.on_short = short;
                    s.playback.not_reached = not_reached;
                    s.playback.public_network = public.then(|| "HomeNet".into());
                });
                let h = H::new(port.clone(), Box::new(CantHearView::new(port)), snap("airplay-recovery"));
                assert_eq!(h.shows("hasn’t connected back to this PC"), not_reached, "short={short}, public={public}");
                assert_eq!(h.has("Open network settings"), not_reached && public);
                assert_eq!(h.has("Open Windows Security"), not_reached && !public);
            }
        }
    }
}

#[test]
fn reported_unsupported_guidance_names_only_the_known_condition() {
    for kind in [SpeakerKind::AirPlay, SpeakerKind::AppleTv, SpeakerKind::HomePod, SpeakerKind::HomePodPair] {
        let port = scripted(|s| {
            let mut row = s.speakers.hidden[0].clone();
            row.kind = kind;
            row.presence = Presence::CantPlay;
            s.speakers.speakers.push(row);
        });
        let h = H::new(port.clone(), Box::new(MissingView::new(port)), snap("kitchen-playing"));
        assert!(h.shows("This app can’t use the AirPlay connection") && !h.shows("Turn on AirPlay"));
    }
}

#[test]
fn welcome_instructions_match_the_rows_on_view() {
    use crate::model::{facts::SearchPhase, situation::{RowState, Standing}};
    let pair = RowState::PairWaiting { found: 1, of: 2 };
    for (states, chime, choose, mixed) in [
        (vec![], false, false, false),
        (vec![(pair, false)], false, false, false),
        (vec![(RowState::NotFound, true)], false, false, false),
        (vec![(RowState::RepairFirst, true)], false, false, false),
        (vec![(pair, false), (RowState::Plain, true)], true, false, false),
        (vec![(RowState::Plain, false)], false, true, false),
        (vec![(RowState::Plain, true), (RowState::Plain, false)], false, true, true),
    ] {
        let mut scene = snap("pc-welcome-pick").scene.clone();
        scene.speakers.truncate(states.len());
        // A speaker known to the app need not have a row in this list.
        scene.unlisted.push((sid("group-member"), "Dining Room".into()));
        scene.situation.standing.push(Standing::NoSpeakerChosen);
        for (speaker, &(state, can_chime)) in scene.speakers.iter().zip(&states) {
            let r = scene.situation.speakers.iter_mut().find(|r| r.id == speaker.id).unwrap();
            r.state = state;
            r.can_chime = can_chime;
        }
        for phase in [SearchPhase::NoneFound, SearchPhase::Off, SearchPhase::Looking, SearchPhase::Found] {
            scene.search.phase = phase;
            for apps in [false, true] {
                scene.situation.only_some_apps = apps;
                let snap = Arc::new(crate::model::view::view(scene.clone(), None, false, 1));
                let h = welcome_page(snap.clone());
                assert_eq!(h.has("Choose a speaker to try a short chime."), chime, "{states:?}");
                assert_eq!(h.has("Choose a speaker to continue."), choose, "{states:?}");
                assert_eq!(h.has("No test chime"), mixed, "{states:?}");
                assert_eq!(h.has("Check that both HomePods are on and connected to the same network as this PC."), states == [(pair, false)]);
                assert!(!h.shows("Click a speaker to play"), "{states:?}");
                assert_eq!(h.has("No network speakers in the list yet."), states.is_empty() && phase == SearchPhase::NoneFound, "{phase:?}, {states:?}");
                if phase != SearchPhase::Off {
                    let port = scripted(|_| ());
                    let help = H::new(port.clone(), Box::new(MissingView::new(port)), snap.clone());
                    let names = snap.panel.list.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>();
                    assert_eq!(help.has("No network speakers in the list yet."), names.is_empty());
                    if !names.is_empty() { assert!(help.has(&format!("In the list now: {}.", names.join(", ")))); }
                }
            }
        }
    }
    let engine = ScriptedEngine::new("pc-welcome-mixed");
    let mut mixed = welcome_page(engine.snapshot());
    assert!(mixed.has("Choose a speaker to continue.") && mixed.has("No test chime"));
    mixed.click("Music Assistant");
    let command = Command::FirstRunAction(crate::model::command::FirstRunAction::Chime(SpeakerId::music_assistant()));
    assert_eq!(mixed.asks(), [Asked::Command(command.clone())]);
    engine.send(crate::model::Surface::Panel, command);
    let next = welcome_page(engine.snapshot());
    assert!(next.shows("Music Assistant can’t play a test chime first."));
}

#[test]
fn welcome_bluetooth_directions_open_the_output_choices_from_both_views() {
    let snap = snap("pc-welcome-none-found");
    let port = scripted(|_| ());
    for mut h in [welcome_page(snap.clone()), H::new(port.clone(), Box::new(MissingView::new(port)), snap)] {
        assert!(h.has("For a Bluetooth speaker, pair it with Windows, then choose it in Windows’ sound settings."));
        h.click("Open Windows’ sound settings");
        assert_eq!(h.asks(), [Asked::Open(Open::SoundSettings)]);
    }
}

#[test]
fn welcome_chime_advice_matches_the_slider_range() {
    use crate::model::situation::FirstRunStep;
    for limit in [1, 35, 100] {
        for level in [0, limit - 1, limit] {
            let mut scene = snap("pc-welcome-chime").scene.clone();
            scene.situation.first_run = Some(FirstRunStep::Two { speaker: sid("kitchen"), level: Some(level), limit });
            let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
            let port = scripted(|_| ());
            let h = H::new(port.clone(), Box::new(CantHearView::for_speaker(port, Some(sid("kitchen")))), snap);
            assert_eq!(h.shows("Turn up the volume"), level < limit, "{level}/{limit}");
            assert_eq!(h.has(&format!("The chime volume is at its limit of {limit}. Listen near Kitchen while you play it again.")), level == limit);
        }
    }
}

#[test]
fn welcome_only_offers_the_current_switch_action() {
    use crate::model::situation::{Confirm, FirstRunStep, SwitchBy, WayChoice};
    for level in [None, Some(25)] {
        for apps in [false, true] {
            for cancel in [false, true] {
                let mut scene = snap("pc-connecting-to-kitchen").scene.clone();
                scene.situation.only_some_apps = apps;
                scene.situation.first_run = Some(FirstRunStep::Two { speaker: sid("kitchen"), level, limit: 100 });
                let pick = scene.situation.picking.as_mut().unwrap();
                pick.by = SwitchBy::FirstRun;
                pick.can_cancel = cancel;
                let snap = Arc::new(crate::model::view::view(scene, None, false, 1));
                let mut views = vec![welcome_page(snap.clone())];
                if level.is_some() {
                    let port = scripted(|_| ());
                    views.push(H::new(port.clone(), Box::new(CantHearView::for_speaker(port, Some(sid("kitchen")))), snap));
                }
                for mut h in views {
                    assert!(h.has("Connecting to Kitchen…"), "{level:?}, {apps}, {cancel}");
                    for stale in ["Did you hear", "I heard it", "Play it again", "Switch to Kitchen", "Choose another speaker", "Kitchen volume"] {
                        assert!(!h.shows(stale), "{stale}");
                    }
                    assert_eq!(h.has("Cancel"), cancel);
                    if cancel {
                        h.key(egui::Key::Escape);
                        assert_eq!(h.asks(), [Asked::Command(Command::CancelSwitch)]);
                        h.click("Cancel");
                        assert_eq!(h.asks(), [Asked::Command(Command::CancelSwitch)]);
                    }
                }
            }
        }
        // A switch to this speaker completes the welcome even if another surface
        // requested it. A switch to a different room leaves this question alone.
        for by in [SwitchBy::FirstRun, SwitchBy::Switch, SwitchBy::TryAgain, SwitchBy::Way] {
            for id in [sid("kitchen"), sid("office")] {
                let mut scene = snap("pc-welcome-chime").scene.clone();
                scene.situation.first_run = Some(FirstRunStep::Two { speaker: sid("kitchen"), level, limit: 100 });
                let mut picking = crate::model::samples::pick(id.clone());
                picking.by = by;
                scene.situation.picking = Some(picking);
                let h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
                assert_eq!(h.has("Connecting to Kitchen…"), id == sid("kitchen"), "{by:?}");
                assert_eq!(h.has("Choose another speaker"), id != sid("kitchen"), "{by:?}");
            }
        }
        let speaker = sid("kitchen");
        let way = WayChoice::Native;
        for confirm in [
            Confirm::Busy { speaker: speaker.clone(), way, who: None },
            Confirm::MayBeInUse { speaker: speaker.clone(), way },
            Confirm::ScreenReader { speaker: speaker.clone(), way },
            Confirm::ChimeBusy { speaker: speaker.clone(), who: None },
        ] {
            let mut scene = snap("pc-welcome-chime").scene.clone();
            scene.situation.first_run = Some(FirstRunStep::Two { speaker: speaker.clone(), level, limit: 100 });
            scene.situation.confirm_in_panel = Some(crate::model::samples::shown(confirm));
            let mut h = welcome_page(Arc::new(crate::model::view::view(scene, None, false, 1)));
            assert!(!h.has("I heard it") && !h.has("Choose another speaker"));
            h.key(egui::Key::Enter);
            assert_eq!(h.asks(), [Asked::Command(Command::Confirm { seq: 7, yes: false })]);
            h.key(egui::Key::Escape);
            assert_eq!(h.asks(), [Asked::Command(Command::Confirm { seq: 7, yes: false })]);
        }
    }
}

#[test]
fn field_rule_manual_details_submit_from_each_field() {
    for airplay in [true, false] {
        for last in [true, false] {
            let port = scripted(|_| ());
            let v = MissingView::new(port.clone()).with_address("garage.local");
            let v = if airplay { v.by_hand() } else { v.by_hand_upnp() };
            let mut h = H::new(port, Box::new(v), snap("pc-plain"));
            let label = h.find(if airplay { "Port" } else { "Device description URL" }).unwrap();
            h.click_at(egui::pos2(label.left() + 20.0, label.bottom() + 20.0));
            h.type_text(if airplay { "7000" } else { "http://garage.local/device.xml" });
            if !last { h.click("garage.local"); }
            h.acts();
            h.key(egui::Key::Enter);
            assert!(matches!(h.acts().as_slice(), [Act::AddByHand { .. }]), "airplay={airplay}, last={last}");
        }
    }
}

#[test]
fn field_rule_manual_drafts_include_each_detail() {
    let port = scripted(|_| ());
    for (airplay, label, text) in [(true, "Port", "5000"), (false, "Device description URL", "http://garage/device.xml")] {
        let page = MissingView::new(port.clone());
        let mut h = H::new(port.clone(), Box::new(if airplay { page.by_hand() } else { page.by_hand_upnp() }), snap("pc-plain"));
        let r = h.find(label).unwrap();
        h.click_at(egui::pos2(r.left() + 20.0, r.bottom() + 20.0));
        h.type_text(text);
        assert!(h.view.holds_unused_text(), "{label} alone is an unfinished draft");
    }
}

#[test]
fn field_rule_shortcut_recording_ends_when_focus_leaves() {
    for which in ["25 ms less delay", "25 ms more delay"] {
        for modifiers in [egui::Modifiers::NONE, egui::Modifiers::SHIFT] {
            let port = scripted(|_| ());
            let mut h = H::new(port.clone(), Box::new(SettingsView::new(port)), snap("kitchen-playing"));
            h.click_link_in(which, "Change…");
            h.acts();
            let press = |key, modifiers| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
            h.run(vec![press(egui::Key::Tab, modifiers)]);
            h.run(vec![press(egui::Key::F9, egui::Modifiers::CTRL)]);
            assert_eq!(h.acts(), [Act::RecordShortcuts(false)]);
        }
    }
}

#[test]
fn field_rule_speaker_feedback_describes_the_observed_result() {
    for scenario in ["kitchen-playing", "notice-settings-save", "notice-settings-refused", "notice-settings-disk-full"] {
        let mut h = speaker_in("kitchen", scenario, |_| ());
        let label = h.find("Name in this app").unwrap();
        h.click_at(egui::pos2(label.left() + 40.0, label.bottom() + 20.0));
        h.type_text(" shelf");
        h.key(egui::Key::Enter);
        assert!(h.has("Name changed"), "the change is known in memory, {scenario}");
        h.click("Hide from the list");
        assert!(h.shows("stays in the list until you choose another speaker"), "the page says why the speaker is still listed");
    }
}

#[test]
fn reopening_home_preserves_the_stack_when_any_view_holds_a_draft() {
    use crate::shell::{main_window::{MainWindow, Windows}, views::ViewMemory};
    for elapsed in [1.0, 120.0] {
        for draft in [false, true] {
            let port = scripted(|_| ());
            let mut windows = Windows::default();
            let main = windows.open(|| MainWindow::new(None, None));
            let page = MissingView::new(port.clone()).with_address(if draft { "garage.local" } else { "" });
            main.page(Box::new(page), true);
            main.page(Box::new(SettingsView::new(port)), true);
            let mut memory = ViewMemory::default();
            windows.close(&mut memory, 0.0, false);
            let main = windows.open(|| MainWindow::new(None, None));
            main.pages = memory.reopen(elapsed, |(v, _)| v.holds_unused_text());
            main.home();
            assert_eq!(main.pages.len(), if draft { 2 } else { 0 });
        }
    }
}

#[test]
fn arrows_choose_each_stream_permission_and_discovery_method() {
    use crate::user_config::ListeningMode::*;
    for speaker_page in [false, true] {
        let port = scripted(|s| s.privacy.mode = TellMe);
        let view: Box<dyn ViewContent> = if speaker_page { Box::new(SpeakerOptions::new(port.clone(), "kitchen")) }
            else { Box::new(SettingsView::new(port.clone())) };
        let mut h = H::new(port, view, snap("kitchen-playing"));
        h.click("Let it play and tell me");
        h.acts();
        for (key, mode) in [(egui::Key::ArrowLeft, AlwaysBlock), (egui::Key::ArrowDown, TellMe),
            (egui::Key::ArrowRight, AlwaysAllow), (egui::Key::ArrowUp, TellMe)] {
            h.key(key);
            assert_eq!(h.acts(), [Act::ListeningMode(mode)]);
        }
    }
    let port = scripted(|_| ());
    let page = MissingView::new(port.clone()).with_address("garage.local");
    port.set(|s| s.probe = Probe::Found { address: "garage.local".into(), ways: vec![
        Found { name: "Garage".into(), kind: SpeakerKind::Sonos, delay_ms: 200, way: Way::Upnp },
        Found { name: "Garage".into(), kind: SpeakerKind::AirPlay, delay_ms: 2000, way: Way::AirPlay },
    ] });
    let mut h = H::new(port, Box::new(page), snap("pc-plain"));
    h.click("AirPlay");
    h.key(egui::Key::ArrowUp);
    h.acts();
    h.click("Add Garage");
    assert_eq!(h.acts(), [Act::AddFound { way: Way::Upnp, name: "Garage".into() }]);
}
