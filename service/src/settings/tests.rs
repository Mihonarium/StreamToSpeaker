//! Tests of the dialogs on the scripted port: each control makes exactly
//! the change it names; every dialog lays out at its size, at 200 %, with
//! words a third longer and a long name in Chinese. Every sentence of the
//! table's Settings block is said by a view or a dialog. On the real app,
//! each act changes the setting it names and the port reads it back.

use crate::user_config::ListeningMode;
use std::sync::{atomic::Ordering, Arc, Mutex};

use egui::{Color32, Event, Pos2, Rect, Shape, Vec2};

use super::dialogs::{CodeDialog, Dialog, PasswordDialog, ReportDialog, SendspinDialog};
use super::port::*;
use super::real::{AppSettings, Desktop};
use super::scripted::{Names, ScriptedSettings, State, CHINESE_NAME};
use super::words::{is_settings_key, STRETCH};
use crate::model::text::{Key, LocalTime, USED};
use crate::ui::preview;
use crate::ui::theme::Mode;

fn fonts() -> egui::FontDefinitions {
    crate::fonts::definitions(&[], &mut |_| None).0
}

/// A piece of text drawn, where.
#[derive(Clone, Debug)]
struct Text {
    text: String,
    rect: Rect,
    words_per_row: Vec<usize>,
    galley: Arc<egui::Galley>,
    /// Where the galley starts (its top left, before clipping).
    pos: Pos2,
}

/// The text shapes in `shape`, each with the part of it that shows (a
/// field's text scrolls inside the field's clip).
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


/// A dialog on the scripted port; `None` once it closed.
struct Harness {
    ctx: egui::Context,
    port: Arc<ScriptedSettings>,
    dialog: Option<Dialog>,
    size: Vec2,
    scale: f32,
    pass: usize,
    texts: Vec<Text>,
    clipboard: String,
    focus_rings: Vec<Rect>,
}

impl Harness {
    fn dialog(d: Dialog, port: ScriptedSettings) -> Self {
        let size = d.size();
        Self::with(d, port, Vec2::new(size[0], size[1] + 200.0), 1.0)
    }

    fn with(dialog: Dialog, port: ScriptedSettings, size: Vec2, scale: f32) -> Self {
        let mut h = Harness { ctx: preview::context(fonts(), Mode::Light), port: Arc::new(port), dialog: Some(dialog), size, scale, pass: 0, texts: Vec::new(), clipboard: String::new(), focus_rings: Vec::new() };
        h.settle();
        h
    }

    /// One frame with `events`.
    fn run(&mut self, events: Vec<Event>) {
        let mut input = preview::input(self.size, self.scale, self.pass as f64 * 0.05);
        input.events = events;
        self.pass += 1;
        let port = self.port.clone();
        let d = &mut self.dialog;
        let out = self.ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                if let Some(dialog) = d {
                    if !dialog.show_in(ui, &*port) {
                        *d = None;
                    }
                }
            });
        });
        let outer = crate::ui::theme::Theme::of(&self.ctx).c.focus_outer;
        self.focus_rings = out.shapes.iter().filter_map(|s| match &s.shape {
            Shape::Rect(r) if r.stroke.color == outer => Some(r.rect),
            _ => None,
        }).collect();
        self.texts.clear();
        if !out.platform_output.copied_text.is_empty() {
            self.clipboard = out.platform_output.copied_text;
        }
        for cs in &out.shapes {
            collect(&cs.shape, cs.clip_rect, &mut self.texts);
        }
    }

    fn report_mark(&self) -> Option<crate::ui::text::Mark> {
        match self.dialog.as_ref() {
            Some(Dialog::Report(r)) => r.done.as_ref().map(|(mark, _)| *mark),
            _ => None,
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

    fn focused_rect(&self) -> Option<Rect> {
        self.ctx.memory(|m| m.focused()).and_then(|id| self.ctx.read_response(id)).map(|r| r.rect)
    }

    fn click_at(&mut self, at: Pos2) {
        let button = |pressed| Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        self.run(vec![Event::PointerMoved(at)]);
        self.run(vec![button(true)]);
        self.run(vec![button(false)]);
        self.settle();
    }

    /// Click the text `text` (a button's words, a row's title).
    fn click(&mut self, text: &str) {
        let r = self.find(text).unwrap_or_else(|| panic!("no {text:?} drawn; drawn: {:?}", self.texts.iter().map(|t| &t.text).collect::<Vec<_>>()));
        self.click_at(r.center());
    }

    /// Whether some text drawn contains `part`.
    fn shows(&self, part: &str) -> bool {
        self.texts.iter().any(|t| t.text.contains(part))
    }

    /// Click the link `link` at the end of a line of words (its spaces
    /// are kept together, so they are no-break spaces there).
    fn click_link(&mut self, link: &str) {
        let glued = link.replace(' ', "\u{a0}");
        let (t, at) =
            self.texts.iter().find_map(|t| t.text.find(&glued).map(|i| (t.clone(), t.text[..i].chars().count()))).unwrap_or_else(|| panic!("no link {link:?}"));
        let middle = at + link.chars().count() / 2;
        let r = t.galley.pos_from_cursor(&t.galley.from_ccursor(egui::text::CCursor::new(middle)));
        self.click_at(t.pos + r.center().to_vec2());
    }

    /// Type `text` into the field that has the focus.
    fn type_text(&mut self, text: &str) {
        self.run(vec![Event::Text(text.into())]);
        self.settle();
    }

    fn acts(&self) -> Vec<Act> {
        self.port.take_acts()
    }

    fn open(&self) -> bool {
        self.dialog.is_some()
    }
}

// -------------------------------------------------------------------------
// Dialogs
// -------------------------------------------------------------------------

#[test]
fn the_code_goes_in_by_itself_after_the_fourth_digit() {
    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::Showing, seconds_left: Some(102) })));
    let mut h = Harness::dialog(Dialog::Code(CodeDialog::new("den")), port);
    assert!(h.has("ON DEN TV"));
    assert!(h.shows("1:42 left · it’s sent when you type the fourth digit"));
    assert!(!h.texts.iter().any(|t| t.text.chars().all(|c| c.is_ascii_digit()) && t.text.len() == 4), "no example code is drawn");
    h.type_text("12");
    assert_eq!(h.acts(), vec![]);
    h.type_text("34");
    assert_eq!(h.acts(), vec![Act::SubmitCode { id: "den".into(), code: "1234".into() }]);
    // The scripted app paired: the dialog closes and the connection goes on.
    assert!(!h.open());
}

#[test]
fn the_password_window_says_whether_the_password_is_saved() {
    let saved = "The app saves it on this PC for next time.";
    let once = "Used for this connection only: another speaker reports the same device ID, so it isn’t saved.";
    // Opened by the person, from the speaker's page or its row.
    let h = Harness::dialog(Dialog::Password(PasswordDialog::to_connect("office", "Office")), ScriptedSettings::new());
    assert!(h.has(saved) && !h.has(once));
    let port = ScriptedSettings::new();
    port.set(|s| s.password_once = true);
    let h = Harness::dialog(Dialog::Password(PasswordDialog::to_connect("office", "Office")), port);
    assert!(h.has(once) && !h.has(saved));
}

#[test]
fn the_real_app_says_when_a_typed_password_is_used_once() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    assert!(!port.password_once(&id));
    // An id that names one announcement of two with the same identity:
    // nothing is saved under it.
    assert!(port.password_once("airplay:B8E93735AC11/Kitchen 2"));
}

#[test]
fn asking_for_a_new_code_after_no_answer_requests_one() {
    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::NoAnswer, seconds_left: None })));
    let mut h = Harness::dialog(Dialog::Code(CodeDialog::new("den")), port);
    assert!(h.has("Asking Den TV to show a code didn’t work."));
    h.click("Show a new code");
    assert_eq!(h.acts(), vec![Act::NewCode("den".into())]);
}

#[test]
fn a_wrong_code_clears_the_boxes_and_says_so() {
    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::Wrong, seconds_left: None })));
    let mut h = Harness::dialog(Dialog::Code(CodeDialog::new("den")), port);
    assert!(h.has("That code didn’t work. Den TV is showing a new code."));
    h.click_link("Show a new code");
    h.click("Cancel");
    assert_eq!(h.acts(), vec![Act::NewCode("den".into()), Act::CancelPairing("den".into())]);
    assert!(!h.open());
}

#[test]
fn a_password_is_kept_or_used_to_connect() {
    let mut h = Harness::dialog(Dialog::Password(PasswordDialog::change("office", "Office")), ScriptedSettings::new());
    assert!(h.has("Enter the AirPlay password from Office’s settings."));
    h.type_text("hunter2");
    h.click("Save");
    assert_eq!(h.acts(), vec![Act::SubmitPassword { id: "office".into(), password: "hunter2".into(), after: AfterPassword::Save }]);
    assert!(!h.open());
    let mut h = Harness::dialog(Dialog::Password(PasswordDialog::to_connect("office", "Office")), ScriptedSettings::new());
    assert!(!h.texts.iter().any(|t| t.text.contains("hunter")), "the field starts empty");
    h.type_text("pw");
    h.click("Connect");
    assert_eq!(h.acts(), vec![Act::SubmitPassword { id: "office".into(), password: "pw".into(), after: AfterPassword::Connect }]);
}

#[test]
fn a_welcome_password_plays_only_the_chime() {
    let mut dialog = PasswordDialog::change("airplay:office", "Office");
    dialog.after = AfterPassword::Chime(crate::model::SpeakerId::new("office"));
    let mut h = Harness::dialog(Dialog::Password(dialog), ScriptedSettings::new());
    h.type_text("secret");
    h.click("Save and play the chime");
    assert_eq!(h.acts(), [Act::SubmitPassword { id: "airplay:office".into(), password: "secret".into(),
        after: AfterPassword::Chime(crate::model::SpeakerId::new("office")) }]);
    assert!(!h.open());
}

#[test]
fn a_sendspin_code_or_its_token() {
    let port = ScriptedSettings::new();
    port.set(|s| {
        s.wanted = Some(Wanted::SendspinCode(SendspinAsk {
            id: "desk".into(),
            name: "Desk Speaker".into(),
            kind: crate::sendspin_app::PairPromptKind::LiveCode,
            seconds_left: Some(160),
            identity_changed: false,
            lost: false,
            wrong: false,
        }))
    });
    let mut h = Harness::dialog(Dialog::Sendspin(SendspinDialog::new("desk")), port);
    h.click("No code? Paste its pairing token (starts with SP:)");
    assert!(h.has("Paste Desk Speaker’s pairing token here. It starts with SP:"));
    h.type_text("SP:0abc");
    h.click("Pair");
    assert_eq!(h.acts(), vec![Act::SubmitSendspin { id: "desk".into(), code: "SP:0abc".into() }]);
}

#[test]
fn the_report_is_made_again_only_when_what_it_includes_changes_or_it_is_refreshed() {
    // With the log in it, making the report reads the whole log file: not
    // at every frame the dialog draws.
    let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), ScriptedSettings::new());
    let made = |h: &Harness| {
        let mut n = 0;
        h.port.set(|s| n = s.reports_made);
        n
    };
    for _ in 0..10 {
        h.run(vec![]);
    }
    assert_eq!(made(&h), 1, "one report for 13 frames");
    h.click("The end of the log");
    assert_eq!(made(&h), 2, "made again for what it includes now");
    // Three seconds of repaints leave the preview unchanged.
    for _ in 0..60 {
        h.run(vec![]);
    }
    assert_eq!(made(&h), 2);
    h.click("Refresh report");
    assert_eq!(made(&h), 3);
}

#[test]
fn copying_saving_and_opening_an_issue_reuse_the_reviewed_snapshot() {
    let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), ScriptedSettings::new());
    let preview = h.texts.iter().find(|t| t.text.contains("Speakers: Kitchen")).unwrap().text.clone();
    for label in ["Copy report", "Save as a file…", "Open a public GitHub issue"] {
        h.click(label);
        assert_eq!(h.clipboard, preview);
        h.port.set(|s| {
            assert_eq!(s.reports_made, 1, "{label}");
            if label == "Save as a file…" { assert_eq!(s.saved_report.as_ref(), Some(&preview)); }
        });
    }
    h.click("Refresh report");
    h.port.set(|s| assert_eq!(s.reports_made, 2));
}

#[test]
fn a_reviewed_report_stays_the_same_until_the_listener_changes_it() {
    let (app, settings, _) = real();
    let ctx = preview::context(fonts(), Mode::Light);
    let mut dialog = Dialog::Report(ReportDialog::default());
    let mut preview_text = |time| {
        let out = ctx.run(preview::input(Vec2::new(840.0, 1200.0), 1.0, time), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { dialog.show_in(ui, &settings); });
        });
        let mut drawn = Vec::new();
        for shape in out.shapes { collect(&shape.shape, shape.clip_rect, &mut drawn); }
        drawn.into_iter().find(|t| t.text.contains("[now]")).unwrap().text
    };
    app.record_error("Audio capture stopped");
    let reviewed = preview_text(0.0);
    assert!(reviewed.contains("Audio capture stopped"));
    app.record_error("Connection refused");
    assert!(preview_text(30.0) == reviewed, "the preview changed without a listener action");
}

#[test]
fn the_report_previews_exactly_what_is_copied() {
    let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), ScriptedSettings::new());
    let preview = |h: &Harness| h.texts.iter().find(|t| t.text.contains("Speakers: Kitchen")).unwrap().text.clone();
    assert!(h.shows("You need a free GitHub account"));
    let option = "Speaker names, kinds, addresses and device IDs";
    assert!(h.shows("Up to 400 recent lines from the app’s log"));
    h.click(option);
    assert!(h.shows("to include the log. It can contain those details too."));
    h.click(option);
    let with_diagnostics = preview(&h);
    assert!(with_diagnostics.contains("Last message: Kitchen"));
    h.click("Copy report");
    assert!(h.shows("Paste the report into a GitHub issue"));
    assert_eq!(h.clipboard, with_diagnostics);
    h.click("Playback diagnostics");
    let without_diagnostics = preview(&h);
    assert!(!without_diagnostics.contains("Last message: Kitchen"));
    h.click("Open a public GitHub issue");
    assert_eq!(h.clipboard, without_diagnostics);
    assert!(h.shows("Anyone can read it once you submit it."));
    assert_eq!(h.report_mark(), Some(crate::ui::text::Mark::Done));
}

// -------------------------------------------------------------------------
// Layout
// -------------------------------------------------------------------------

/// The checks every page passes: no text overlaps other text, none runs
/// past the window, none is squeezed into a column of single words.
fn assert_clean(texts: &[Text], right: f32, what: &str) {
    for (i, a) in texts.iter().enumerate() {
        assert!(a.rect.right() <= right + 0.5, "{what}: {:?} runs past the window ({} > {right})", a.text, a.rect.right());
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

fn every_dialog() -> Vec<(Dialog, fn(&mut State))> {
    vec![
        (Dialog::Code(CodeDialog::new("den")), |s| {
            s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: CHINESE_NAME.into(), stage: CodeStage::Wrong, seconds_left: Some(102) }))
        }),
        (Dialog::Password(PasswordDialog::to_connect("office", CHINESE_NAME)), |s| s.wanted = None),
        (Dialog::Sendspin(SendspinDialog::new("desk")), |s| {
            s.wanted = Some(Wanted::SendspinCode(SendspinAsk {
                id: "desk".into(),
                name: CHINESE_NAME.into(),
                kind: crate::sendspin_app::PairPromptKind::LiveCode,
                seconds_left: Some(160),
                identity_changed: true,
                lost: false,
                wrong: true,
            }))
        }),
        (Dialog::MaCode(Default::default()), |s| {
            s.wanted = Some(Wanted::MaCode(MaCodeShow { code: "482917".into(), server: CHINESE_NAME.into(), seconds_left: Some(161) }))
        }),
        (Dialog::Report(ReportDialog::default()), |_| ()),
    ]
}

#[test]
fn the_pairing_code_fits_its_window_at_every_stage() {
    for scale in [1.0, 2.0] {
        for name in ["Den TV", super::scripted::LONG_NAME, CHINESE_NAME] {
            for stage in [CodeStage::Starting, CodeStage::Showing, CodeStage::Checking, CodeStage::Wrong, CodeStage::TimedOut, CodeStage::NoAnswer] {
                let port = ScriptedSettings::new();
                port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: name.into(), stage, seconds_left: Some(102) })));
                let d = Dialog::Code(CodeDialog::new("den"));
                let [w, h] = d.size();
                let h = Harness::with(d, port, Vec2::new(w, h), scale);
                let overflow = h.ctx.data(|d| d.get_temp::<f32>(egui::Id::new("dialog-body-overflow"))).unwrap();
                assert!(overflow <= 1.0, "{stage:?}, {name} at {scale}: {overflow}");
            }
        }
    }
}

#[test]
fn every_dialog_holds_at_its_size_at_200_percent_with_longer_words_and_chinese_names() {
    STRETCH.with(|s| s.set(true));
    for scale in [1.0, 2.0] {
        for (d, set) in every_dialog() {
            let port = ScriptedSettings::with_names(Names::Chinese);
            port.set(set);
            let size = d.size();
            let what = format!("{d:?}");
            let mut h = Harness::with(d, port, Vec2::new(size[0], size[1]), scale);
            assert_clean(&h.texts, size[0], &what);
            h.size.y += 400.0;
            h.settle();
            assert!(h.open(), "{what}: still open");
            assert_clean(&h.texts, size[0], &what);
        }
    }
    STRETCH.with(|s| s.set(false));
}

// -------------------------------------------------------------------------
// Words
// -------------------------------------------------------------------------

/// The sentences only the real app says, in situations the scripted one
/// doesn't have (a thread that couldn't start, a pairing that had ended,
/// the report's version line, a speaker's raw delay values).
const REAL_ONLY: &[Key] = &[
    Key::SetProbeNoThread,
    Key::SetPairingEnded,
    Key::SetReportVersionLine,
    // A start on another port than the link's (see
    // `the_phone_section_says_why_its_link_and_key_are_new`).
    Key::SetLinkMovedInUse,
    Key::SetLinkMovedInUseUnknown,
    Key::SetLinkMovedKept,
    Key::SetLinkMoved,
    Key::SetKeyMoved,
    Key::SetLinkMoveUnsaved,
    Key::SetKeyMoveUnsaved,
];

#[test]
fn every_sentence_of_the_settings_block_is_said_and_none_is_left_unfilled() {
    USED.with(|u| u.borrow_mut().clear());
    the_report_previews_exactly_what_is_copied();
    the_report_keeps_the_included_device_details_in_view_over_its_buttons();
    a_welcome_password_plays_only_the_chime();
    saving_a_report_reports_the_file_and_folder_results();
    a_report_includes_only_the_recent_log_lines_or_the_read_error();
    let mut drawn: Vec<String> = super::views::tests::say_everything();
    let mut look = |h: &Harness| drawn.extend(h.texts.iter().map(|t| t.text.clone()));
    // Every dialog, in each of its states.
    let mut dialogs = every_dialog();
    dialogs.push((Dialog::Discard(Box::new(Dialog::Report(ReportDialog::with_text("draft")))), |_| ()));
    dialogs.push((Dialog::Sendspin(SendspinDialog::new("desk")), |s| {
        s.wanted = Some(Wanted::SendspinCode(SendspinAsk { id: "desk".into(), name: "Desk".into(),
            kind: crate::sendspin_app::PairPromptKind::StaticCodeOrToken, seconds_left: None,
            identity_changed: false, lost: false, wrong: false }));
    }));
    dialogs.push((Dialog::Code(CodeDialog::new("den")), |s| {
        s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::Starting, seconds_left: None }))
    }));
    dialogs.push((Dialog::Code(CodeDialog::new("den")), |s| {
        s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::Checking, seconds_left: None }))
    }));
    dialogs.push((Dialog::Code(CodeDialog::new("den")), |s| {
        s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::TimedOut, seconds_left: None }))
    }));
    dialogs.push((Dialog::Code(CodeDialog::new("den")), |s| {
        s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::NoAnswer, seconds_left: None }))
    }));
    dialogs.push((Dialog::Code(CodeDialog::new("den")), |s| {
        s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage: CodeStage::Showing, seconds_left: None }))
    }));
    dialogs.push((Dialog::Password(PasswordDialog::to_connect("office", "Office")), |s| s.wanted = None));
    dialogs.push((Dialog::Password(PasswordDialog::change("office", "Office")), |s| s.wanted = None));
    dialogs.push((Dialog::Sendspin(SendspinDialog::new("desk")), |s| {
        s.wanted = Some(Wanted::SendspinCode(SendspinAsk {
            id: "desk".into(),
            name: "Desk".into(),
            kind: crate::sendspin_app::PairPromptKind::TokenOnly,
            seconds_left: None,
            identity_changed: false,
            lost: true,
            wrong: false,
        }))
    }));
    dialogs.push((Dialog::MaCode(Default::default()), |s| {
        s.wanted = Some(Wanted::MaCode(MaCodeShow { code: "482917".into(), server: "Home server".into(), seconds_left: None }))
    }));
    let pw_wrong = |s: &mut State| s.wanted = Some(Wanted::Password(PasswordAsk { id: "office".into(), name: "Office".into(), wrong: true, once: true }));
    let mut pw = PasswordDialog::to_connect("office", "Office");
    pw.id = "office".into();
    dialogs.push((Dialog::Password(pw), pw_wrong));
    for (d, set) in dialogs {
        let port = ScriptedSettings::new();
        port.set(set);
        let mut h = Harness::dialog(d, port);
        look(&h);
        for link in ["Show", "No code? Paste its pairing token (starts with SP:)", "Type a code instead"] {
            if h.has(link) {
                h.click(link);
                look(&h);
            }
        }
        // The report's buttons say what happened.
        for b in ["Copy report", "Save as a file…", "Open a public GitHub issue"] {
            if h.has(b) {
                h.click(b);
                look(&h);
            }
        }
    }
    for expected in ["Set", "Use the default: 150 ms", "Try Kitchen again", "Switch to Kitchen by AirPlay · Buffered", "Switch Kitchen to AirPlay · Buffered",
        "Show a new code",
        "Kitchen plays nothing from this PC while Setup installs the update."] {
        assert!(drawn.iter().any(|t| t == expected), "missing {expected:?}");
    }
    for t in &drawn {
        assert!(!t.contains('{') && !t.contains('}'), "an unfilled placeholder: {t:?}");
        assert!(!t.contains('\''), "a straight apostrophe: {t:?}");
    }
    let used = USED.with(|u| u.borrow().clone());
    let unused: Vec<&Key> = Key::ALL.iter().filter(|k| is_settings_key(**k) && !used.contains(k) && !REAL_ONLY.contains(k)).collect();
    assert!(unused.is_empty(), "sentences no view or dialog says: {unused:?}");
}

// -------------------------------------------------------------------------
// The real app
// -------------------------------------------------------------------------

#[derive(Default)]
struct FakeDesktop {
    opened: Mutex<Vec<String>>,
    destination: Mutex<Option<std::path::PathBuf>>,
    selected: Mutex<Vec<std::path::PathBuf>>,
    refuse_folder: std::sync::atomic::AtomicBool,
}

impl Desktop for FakeDesktop {
    fn open_url(&self, url: &str) -> std::io::Result<()> {
        // The PC's own desktop opens nothing that this check refuses.
        assert!(crate::is_openable_url(url), "the app would refuse to open {url}");
        self.opened.lock().unwrap().push(url.into());
        if self.refuse_folder.load(Ordering::Relaxed) { return Err(std::io::ErrorKind::PermissionDenied.into()); }
        Ok(())
    }
    fn report_destination(&self, _: isize, title: &str, suggested: &str) -> std::io::Result<Option<std::path::PathBuf>> {
        assert_eq!(title, "Save the report");
        assert!(suggested.starts_with("Stream To Speaker report ") && suggested.ends_with(".txt"));
        Ok(self.destination.lock().unwrap().clone())
    }
    fn open_folder(&self, dir: &std::path::Path) -> std::io::Result<()> {
        self.opened.lock().unwrap().push(dir.display().to_string());
        if self.refuse_folder.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("folder refused"));
        }
        Ok(())
    }
    fn show_file(&self, file: &std::path::Path) -> std::io::Result<()> {
        self.selected.lock().unwrap().push(file.to_owned());
        if self.refuse_folder.load(Ordering::Relaxed) { return Err(std::io::ErrorKind::PermissionDenied.into()); }
        Ok(())
    }
    fn utc_offset_secs(&self) -> i64 {
        3600
    }
}

fn real() -> (Arc<crate::app::App>, AppSettings, Arc<FakeDesktop>) {
    let app = crate::app::App::for_tests();
    let desk = Arc::new(FakeDesktop::default());
    let port = AppSettings::with_desktop(app.clone(), desk.clone());
    (app, port, desk)
}

/// A desktop on a PC with the app installed, whose driver can be installed
/// again: Windows' approval comes when `approve` is sent, the end is
/// `end`.
struct InstalledDesktop {
    probe: Option<(crossbeam_channel::Sender<()>, crossbeam_channel::Receiver<()>)>,
    approve: Mutex<crossbeam_channel::Receiver<()>>,
    end: crate::platform::Reinstall,
}

impl Desktop for InstalledDesktop {
    fn open_url(&self, _: &str) -> std::io::Result<()> { Ok(()) }
    fn open_folder(&self, _: &std::path::Path) -> std::io::Result<()> {
        Ok(())
    }
    fn utc_offset_secs(&self) -> i64 {
        0
    }
    fn can_reinstall_driver(&self) -> bool {
        if let Some((started, resume)) = &self.probe {
            started.send(()).unwrap();
            resume.recv().unwrap();
        }
        true
    }
    fn reinstall_driver(&self, approved: &mut dyn FnMut()) -> crate::platform::Reinstall {
        let _ = self.approve.lock().unwrap().recv();
        approved();
        let _ = self.approve.lock().unwrap().recv();
        self.end.clone()
    }
}

#[test]
fn installing_the_driver_again_asks_windows_first_runs_once_and_keeps_how_it_ended() {
    use crate::platform::Reinstall;
    let wait_for = |port: &AppSettings, want: DriverAgain| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while port.driver_again() != want {
            assert!(std::time::Instant::now() < until, "still {:?}, not {want:?}", port.driver_again());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    // Not offered where this copy can't install it again.
    let (_, port, _) = real();
    assert_eq!(port.driver_again(), DriverAgain::Off);
    let (tx, rx) = crossbeam_channel::unbounded();
    let desk = Arc::new(InstalledDesktop { probe: None, approve: Mutex::new(rx), end: Reinstall::Done { restart: false } });
    let port = AppSettings::with_desktop(crate::app::App::for_tests(), desk);
    assert_eq!(port.driver_again(), DriverAgain::Ready);
    port.act(Act::ReinstallDriver);
    assert_eq!(port.driver_again(), DriverAgain::Asking);
    // A second click while Windows asks starts nothing more.
    port.act(Act::ReinstallDriver);
    tx.send(()).unwrap();
    wait_for(&port, DriverAgain::Running);
    tx.send(()).unwrap();
    wait_for(&port, DriverAgain::Ended(Reinstall::Done { restart: false }));
    port.driver_page_hidden();
    assert_eq!(port.driver_again(), DriverAgain::Ready);
    // The one helper ended: nothing waits for a second approval.
    assert!(tx.send(()).is_ok() && tx.len() == 1, "a second helper was started");
}

#[test]
fn a_slow_driver_file_probe_leaves_settings_free_and_returns_the_current_run() {
    use crossbeam_channel::bounded;
    let (probing, started) = bounded(1);
    let (resume, gate) = bounded(1);
    let (approve, rx) = bounded(2);
    let desk = Arc::new(InstalledDesktop {
        probe: Some((probing, gate)),
        approve: Mutex::new(rx),
        end: crate::platform::Reinstall::Done { restart: false },
    });
    let port = Arc::new(AppSettings::with_desktop(crate::app::App::for_tests(), desk));
    let read = port.clone();
    let probe = std::thread::spawn(move || read.driver_again());
    let limit = std::time::Duration::from_secs(5);
    started.recv_timeout(limit).unwrap();
    let start = port.clone();
    let (sent, action) = bounded(1);
    let click = std::thread::spawn(move || {
        start.act(Act::ReinstallDriver);
        sent.send(()).unwrap();
    });
    let during_probe = action.recv_timeout(limit);
    resume.send(()).unwrap();
    click.join().unwrap();
    assert!(during_probe.is_ok(), "the file probe held the settings lock");
    assert_eq!(probe.join().unwrap(), DriverAgain::Asking);
    approve.send(()).unwrap();
    approve.send(()).unwrap();
}

#[test]
fn the_phone_section_says_why_its_link_and_key_are_new() {
    use crate::http_server::{Listening, PortRefused};
    let said = |refused: Option<PortRefused>, recorded: u16| {
        let (app, port, _) = real();
        app.user_config.lock().unwrap().stream_port = Some(recorded);
        app.set_web_ui_enabled(true).unwrap();
        app.set_scripts_access(true, false).unwrap();
        app.stream_server_started(&Listening { port: 5902, refused: refused.map(|why| (5901, why)) }).unwrap();
        let p = port.privacy();
        (p.phone.unwrap().moved.unwrap_or_default(), p.api.unwrap().moved.unwrap_or_default())
    };
    let (phone, scripts) = said(Some(PortRefused::InUse(Some("vncserver.exe (process 3120)".into()))), 5901);
    assert_eq!(
        phone,
        "This link is new. Port 5901, which the old link named, is in use by vncserver.exe (process 3120), so \
         this app now listens on port 5902, and the old link no longer works. Scan this code again, or copy \
         this link to your phone."
    );
    assert_eq!(
        scripts,
        "This key is new: this app now listens on port 5902, not on port 5901. Give your scripts the new port \
         and the new key; the old key no longer works."
    );
    assert!(said(Some(PortRefused::InUse(None)), 5901).0.contains("is in use by another program"));
    assert!(said(Some(PortRefused::Kept), 5901).0.contains("Windows keeps port 5901"));
    assert!(said(None, 5903).0.starts_with("This link is new. This app now listens on port 5902, not on port 5903"));
    // The port the link was made for: nothing to say.
    let (app, port, _) = real();
    app.user_config.lock().unwrap().stream_port = Some(5902);
    app.set_web_ui_enabled(true).unwrap();
    app.stream_server_started(&Listening { port: 5902, refused: None }).unwrap();
    assert_eq!(port.privacy().phone.unwrap().moved, None);
}

#[test]
fn revoked_scripts_and_passwords_stay_closed_while_saving_again() {
    use crate::{app::App, user_config::UserConfig, web_access::WebSecret};
    let dir = std::env::temp_dir().join(format!("sts-retry-closures-{}", std::process::id()));
    let folder = dir.join("settings");
    let saved = dir.join("saved");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("config.json");
    let mut cfg = UserConfig::at_path(path.clone());
    cfg.scripts_key = Some(WebSecret::generate().unwrap().to_hex());
    cfg.scripts_enabled = true;
    cfg.airplay_passwords.insert("airplay:id".into(), "private".into());
    cfg.try_save().unwrap();
    let app = App::with_settings(App::test_config(), cfg, None, None);
    let port = AppSettings::new(app.clone());
    std::fs::rename(&folder, &saved).unwrap();
    std::fs::write(&folder, b"not a folder").unwrap();
    port.act(Act::Api(false));
    port.act(Act::ForgetPassword("airplay:id".into()));
    assert!(port.privacy().api.unwrap().off_unsaved);
    assert!(app.settings_unsaved());
    assert!(!app.web_access.api_enabled());
    assert_eq!(app.airplay_password("airplay:id"), None);
    std::fs::remove_file(&folder).unwrap();
    std::fs::rename(&saved, &folder).unwrap();
    port.act(Act::SaveAgain);
    assert!(!port.privacy().api.unwrap().off_unsaved && !app.settings_unsaved());
    for file in [&path, &crate::settings_file::backup_path(&path)] {
        let config = UserConfig::load_from(file);
        assert!(!config.scripts_enabled && config.airplay_passwords.is_empty());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scripts_on_with_a_key_that_cant_be_read_say_so_and_get_a_new_one() {
    let (app, port, _) = real();
    // On, with the key sealed under another Windows account: none to use.
    app.user_config.lock().unwrap().scripts_enabled = true;
    let api = port.privacy().api.unwrap();
    assert!(api.on && !api.usable, "{api:?}");
    port.act(Act::NewKey);
    let api = port.privacy().api.unwrap();
    assert!(api.on && api.usable, "{api:?}");
    assert!(app.web_access.bearer_ok(Some(&format!("Bearer {}", api.key.unwrap()))));
}

/// A speaker the test app lists: added by address.
fn with_speaker(app: &crate::app::App) -> String {
    app.add_manual_speaker(crate::manual_speakers::ManualKind::AirPlay, "Garage", "192.0.2.40", "7000").unwrap()
}

/// What the app tells the page that adds a speaker by its address: *Added*
/// only while that speaker is in the list, and of the ways that answer at
/// an address only those that aren't in the list yet.
#[test]
fn an_added_speaker_is_added_while_it_is_listed_and_only_new_ways_are_offered() {
    use crate::manual_speakers::ManualKind;
    use crate::settings::real::found_at;
    let (app, port, _) = real();
    let by_hand = || port.act(Act::AddByHand { airplay: true, host: "192.0.2.40".into(), port: String::new(), description: String::new(), name: "Garage".into() });
    by_hand();
    let Probe::Added(id) = port.probe() else { panic!("not added: {:?}", port.probe()) };
    assert!(app.find_manual_speaker(&id).is_some());
    assert_eq!(port.probe(), Probe::Added(id.clone()), "added, while it is in the list");
    // Removed, it is added no longer, and the same entry adds it again.
    app.remove_manual_speaker(&id);
    assert_eq!(port.probe(), Probe::Idle, "the page is still told that a removed speaker is added");
    by_hand();
    assert_eq!(port.probe(), Probe::Added(id.clone()));
    // Sent once more while it is in the list, the entry is refused in the
    // app's words (the page doesn't let it be sent).
    by_hand();
    assert_eq!(port.probe(), Probe::Invalid("That speaker is already in the list.".into()));

    // The ways that answer at an address, and what is in the list.
    let way = |kind, way, delay_ms| Found { name: "Garage".into(), kind, delay_ms, way };
    let both = || vec![way(SpeakerKind::Sonos, Way::Upnp, 200), way(SpeakerKind::AirPlay, Way::AirPlay, 2000)];
    let listed = |app: &crate::app::App| app.user_config.lock().unwrap().manual_speakers.clone();
    let address = "192.0.2.41";
    assert_eq!(found_at(address, both(), &listed(&app)), Probe::Found { address: address.into(), ways: both() });
    assert_eq!(found_at(address, Vec::new(), &listed(&app)), Probe::Nothing { address: address.into() });
    app.add_manual_speaker(ManualKind::AirPlay, "Garage", address, "7000").unwrap();
    assert_eq!(found_at(address, both(), &listed(&app)), Probe::Found { address: address.into(), ways: vec![both().remove(0)] },
        "the way that is in the list is offered again");
    app.add_manual_speaker(ManualKind::Upnp, "Garage", &format!("http://{address}:1400/xml/device_description.xml"), "").unwrap();
    assert_eq!(found_at(address, both(), &listed(&app)), Probe::Invalid("That speaker is already in the list.".into()));
    // Another address is another speaker.
    assert_eq!(found_at("192.0.2.42", both(), &listed(&app)), Probe::Found { address: "192.0.2.42".into(), ways: both() });
}

#[test]
fn a_search_error_is_reported_until_the_next_search_starts() {
    let (app, settings, _) = real();
    let started = app.search_restarted();
    app.search_failed(started, "adapter unavailable".into());
    assert!(settings.discovery_check().lines.contains(&FindLine::Failed {
        adapter: "all networks".into(), why: "adapter unavailable".into(),
    }));
    app.search_restarted();
    assert!(!settings.discovery_check().lines.iter().any(|l| matches!(l, FindLine::Failed { .. })));
}

#[test]
fn an_added_homepod_keeps_the_way_and_delay_shown_by_the_probe() {
    use crate::airplay::discovery::{FEAT_AUDIO, FEAT_PTP, FEAT_TRANSIENT_PAIRING};
    use crate::manual_speakers::{airplay_renderer, ManualKind, ManualSpeaker, ReceiverInfo};
    let (app, port, _) = real();
    let entry = ManualSpeaker { kind: ManualKind::AirPlay, name: "Den".into(), host: "192.0.2.44".into(), port: 7000 };
    let info = ReceiverInfo { model: Some("AudioAccessory5,1".into()), features: Some(FEAT_AUDIO | FEAT_PTP | FEAT_TRANSIENT_PAIRING), ..Default::default() };
    let receiver = airplay_renderer(&entry, entry.host.parse().unwrap(), Some(&info));
    assert_eq!(app.probed_airplay_delay(receiver.clone()), 200);
    let id = app.add_probed_speaker(entry.kind, &entry.name, &entry.host, "7000", Some(receiver)).unwrap();
    let status = app.delay_status_of(&id);
    assert_eq!(status.choice, Some(crate::delay::DelayChoice::Short));
    assert_eq!(status.figure.with_change(status.change_ms), 200);
    assert_eq!(port.speaker(&id).unwrap().row.kind, SpeakerKind::HomePod);
}

#[test]
fn the_real_app_lists_its_speakers_and_keeps_each_change() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    let v = port.speakers();
    let row = v.speakers.iter().find(|r| r.id == id).expect("the speaker is listed");
    assert_eq!((row.name.as_str(), row.added_by_address), ("Garage", true));
    assert_eq!(row.kind, SpeakerKind::AirPlay);

    app.set_airplay_password(&id, "pw");
    port.act(Act::ClearSpeakerCredentials(id.clone()));
    assert!(app.airplay_password(&id).is_none());
    port.act(Act::HideSpeaker(id.clone()));
    assert!(port.speakers().hidden.iter().any(|r| r.id == id));
    assert!(app.speaker_settings(&id).hidden);
    port.act(Act::ShowSpeaker(id.clone()));
    assert!(!app.speaker_settings(&id).hidden);

    port.act(Act::SongTitles(id.clone(), true));
    assert_eq!(port.speaker(&id).unwrap().song_titles, Some(true));

    app.remove_manual_speaker(&id);
    assert!(port.speaker(&id).is_none(), "removed");
}

/// A " + " in a speaker's own name makes no Sonos group of it: what kind
/// it is comes from what the app found.
#[test]
fn a_plus_in_a_name_is_no_sonos_group() {
    let (app, port, _) = real();
    let id = app
        .add_manual_speaker(crate::manual_speakers::ManualKind::Upnp, "Bang + Olufsen", "http://192.0.2.41:8080/description.xml", "")
        .unwrap();
    let page = port.speaker(&id).expect("the speaker is listed");
    assert_eq!(page.row.name, "Bang + Olufsen");
    assert_eq!(page.row.kind, SpeakerKind::Other { maker: None });
    assert_eq!(page.details.connection.as_deref(), Some("UPnP"));
}

#[test]
fn the_real_app_keeps_tone_per_speaker() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    assert_eq!(port.speaker(&id).unwrap().tone, Some((0.0, 0.0)), "flat, as the app-wide equalizer");
    port.act(Act::Tone(id.clone(), ToneAct::Bass(-2.0)));
    port.act(Act::Tone(id.clone(), ToneAct::Treble(1.0)));
    assert_eq!(port.speaker(&id).unwrap().tone, Some((-2.0, 1.0)));
    assert_eq!(app.speaker_settings(&id).tone.unwrap().bands_db[0], -2.0);
    port.act(Act::Tone(id.clone(), ToneAct::Flat));
    assert_eq!(port.speaker(&id).unwrap().tone, Some((0.0, 0.0)));
    // The app-wide curve is untouched.
    assert_eq!(app.eq_saved(), crate::equalizer::EqSettings::default());
}

#[test]
fn the_real_app_keeps_general_privacy_about_and_lab() {
    let (app, port, desk) = real();
    port.act(Act::SwitchBackAfterQuiet(true));
    port.act(Act::NotesByClock(false));
    let g = port.general();
    // The delay's keyboard shortcuts are off until a person turns them on.
    assert!(!g.shortcuts.unwrap().on && g.language.is_none());
    assert_eq!(g.play_calls, Some(false));
    assert_eq!(g.what_plays, Some(WhatPlays::Everything));
    port.act(Act::Shortcuts(true));
    assert!(port.general().shortcuts.unwrap().on && app.user_config.lock().unwrap().delay_shortcuts);
    port.act(Act::WhatPlays(WhatPlays::OnlySentApps));
    port.act(Act::PlayCalls(true));
    port.act(Act::Shortcuts(false));
    port.act(Act::ShortcutKeys(crate::platform::DelayKeys(["F8", "F9"].map(|k| vec!["Alt".into(), k.into()]))));
    let g = port.general();
    assert_eq!(g.what_plays, Some(WhatPlays::OnlySentApps));
    assert_eq!(g.play_calls, Some(true));
    let keys = g.shortcuts.unwrap();
    assert!(!keys.on);
    assert_eq!(keys.add, ["Alt", "F9"]);
    assert!(port.general().switch_back_after_quiet && !port.general().notes_by_clock);
    {
        let cfg = app.user_config.lock().unwrap();
        assert!(cfg.switch_back_after_quiet && !cfg.notes_by_clock);
    }
    port.act(Act::ListeningMode(ListeningMode::AlwaysBlock));
    assert!(port.privacy().mode == ListeningMode::AlwaysBlock && (app.listening_mode() == ListeningMode::AlwaysBlock));
    let values = AdvancedSettings {
        at_once: Some(true), mfi: Some(true), realtime: Some(true), uncompressed_alac: Some(true), catch_up_frames: Some(8),
        ..port.advanced()
    };
    port.act(Act::Advanced(values));
    assert_eq!(port.advanced(), values);
    assert_eq!(port.advanced().changed_count(), 5);
    {
        let uc = app.user_config.lock().unwrap();
        assert!(uc.delay_at_once && uc.airplay_mfi_encryption && uc.prefer_realtime_airplay && uc.airplay_uncompressed_alac);
    }
    port.act(Act::Advanced(values.defaults()));
    assert_eq!(port.advanced().changed_count(), 0);
    port.act(Act::Advanced(values));
    assert_eq!(port.advanced(), values);
    port.act(Act::Donate);
    port.act(Act::LicenceAndSource);
    assert_eq!(desk.opened.lock().unwrap().len(), 2);
    assert!(desk.opened.lock().unwrap().iter().all(|u| crate::is_openable_url(u)));
}

#[test]
fn the_check_finds_a_muted_speaker_before_it_reads_the_level() {
    use super::real::volume_found;
    assert_eq!(volume_found(32, true), Err(Volume::Muted));
    assert_eq!(volume_found(0, true), Err(Volume::Muted));
    assert_eq!(volume_found(0, false), Err(Volume::Zero));
    assert_eq!(volume_found(32, false), Ok(Volume::Level(32)));
    assert_eq!(volume_found(250, false), Ok(Volume::Level(100)));
}

#[test]
fn every_link_the_app_opens_is_one_it_can_open() {
    let (_, port, desk) = real();
    for act in [Act::OpenApiHelp, Act::WhatsNew, Act::UpdateNow(None), Act::ReleaseNotes, Act::Donate, Act::LicenceAndSource] {
        let before = desk.opened.lock().unwrap().len();
        port.act(act.clone());
        // The test desktop fails on an address the real one would refuse to open.
        assert_eq!(desk.opened.lock().unwrap().len(), before + 1, "{act:?} opened nothing");
    }
    let before = desk.opened.lock().unwrap().len();
    assert_eq!(port.open_report_issue(), Ok(()));
    assert_eq!(desk.opened.lock().unwrap().len(), before + 1);
    assert!(desk.opened.lock().unwrap().last().unwrap().ends_with("/issues/new"));
    // The API's link leads to a heading that the document has.
    let opened = desk.opened.lock().unwrap();
    let (page, place) = opened[0].split_once('#').unwrap();
    assert!(page.ends_with("/TECHNICAL.md"), "{page}");
    let heading = include_str!("../../../TECHNICAL.md").lines().filter_map(|l| l.strip_prefix("## ")).find(|h| h.to_lowercase().replace(' ', "-") == place);
    assert!(heading.is_some(), "TECHNICAL.md has no heading for #{place}");
}

#[test]
fn about_shows_a_download_or_setup_under_way_before_what_the_check_found() {
    use super::real::update_view;
    use crate::update_install::{Progress, Stop};
    let checked = || UpdateState::Available { version: "0.2.1".into(), at: None };
    let ready = Progress::Ready { version: "0.2.1".into() };
    assert_eq!(update_view(checked(), Progress::Idle, None), (checked(), None));
    assert_eq!(update_view(checked(), ready, Some(Stop::SetupCancelled)),
        (UpdateState::ReadyToInstall { version: "0.2.1".into() }, Some(UpdateStopped::SetupCancelled)));
    assert_eq!(update_view(checked(), Progress::Idle, Some(Stop::NotSigned("0.2.1".into()))),
        (UpdateState::NotSigned { version: "0.2.1".into() }, None));
    assert_eq!(update_view(UpdateState::Checking, Progress::Idle, Some(Stop::CantRead)), (UpdateState::Checking, None));
    assert_eq!(update_view(checked(), Progress::Idle, Some(Stop::DiskFull { drive: "C:".into(), needed: 40_000_001 })).1,
        Some(UpdateStopped::DiskFull { drive: "C:".into(), mb: 41 }));
    // This app, a development build, doesn't update in place: its Update
    // now opens the download page.
    let (_, port, desk) = real();
    assert!(!port.about().updates.installs_here);
    port.act(Act::UpdateNow(None));
    assert_eq!(desk.opened.lock().unwrap().len(), 1);
}

#[test]
fn values_from_an_earlier_version_are_carried_over_separately_from_advanced_settings() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    assert!(port.carried_over().is_none());
    app.user_config.lock().unwrap().airplay_latency_ms = 500;
    let c = port.carried_over().expect("shown as carried over");
    assert_eq!(c.airplay_ms, Some(500));
    assert!(c.speakers.contains(&"Garage".to_string()), "the AirPlay speaker whose sound changes");
    assert_eq!(port.advanced().changed_count(), 0);
    // A speaker with a delay of its own isn't named.
    app.change_delay(Some(&id), crate::delay::Request::Remove(100)).unwrap();
    assert!(port.carried_over().unwrap().speakers.is_empty());
    port.act(Act::ResetCarriedOver);
    assert!(port.carried_over().is_none());
    assert_eq!(app.user_config.lock().unwrap().airplay_latency_ms, 2000);
}

#[test]
fn music_assistants_code_says_how_long_it_stays() {
    use std::time::{Duration, Instant};
    let (app, port, _desk) = real();
    app.set_sendspin_source_enabled(true).unwrap();
    assert_eq!(port.music_assistant().code, None);
    let code = |ends: Instant| Some(("482917".to_string(), "Music Assistant".to_string(), ends));
    app.set_sendspin_source_code(code(Instant::now() + Duration::from_secs(90)));
    // The page and the window count the same seconds down.
    let (shown, left) = port.music_assistant().code.expect("a code is on display");
    assert_eq!(shown, "482917");
    assert!(matches!(left, Some(88..=90)), "{left:?}");
    match port.wanted_dialog() {
        Some(Wanted::MaCode(show)) => assert!(show.code == "482917" && matches!(show.seconds_left, Some(88..=90)), "{show:?}"),
        other => panic!("{other:?}"),
    }
    // An attempt that is over has nothing left.
    app.set_sendspin_source_code(code(Instant::now()));
    assert_eq!(port.music_assistant().code, None);
    assert!(!matches!(port.wanted_dialog(), Some(Wanted::MaCode(_))));
    app.set_sendspin_source_code(None);
    assert_eq!(port.music_assistant().code, None);
    app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn music_assistant_having_played_is_remembered_across_starts() {
    use super::real::earlier_day;
    let (app, port, _desk) = real();
    assert_eq!(port.music_assistant().played, None);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // It played three days ago, and the app has started since.
    app.user_config.lock().unwrap().sendspin.source_played_unix = Some(now - 3 * 86_400);
    assert!(matches!(port.music_assistant().played, Some(Some(_))), "{:?}", port.music_assistant().played);
    // Today's is said without its date.
    app.user_config.lock().unwrap().sendspin.source_played_unix = Some(now);
    assert_eq!(port.music_assistant().played, Some(None));
    // 2026-11-23 12:00 UTC, an hour east of it.
    let noon = 1_795_435_200;
    assert_eq!(earlier_day(noon - 3 * 3600, noon, 3600), None);
    assert_eq!(earlier_day(noon - 20 * 3600, noon, 3600), Some(Date { day: 22, month: 11 }));
    assert_eq!(earlier_day(noon - 50 * 86_400, noon, 3600), Some(Date { day: 4, month: 10 }));
}

#[test]
fn a_moment_is_said_as_today_yesterday_or_a_date() {
    use super::real::seen_at;
    // 2026-11-23 12:00 UTC, an hour east of it.
    let now = 1_795_435_200;
    assert_eq!(seen_at(now - 3 * 3600, now, 3600), Seen::Today(LocalTime::new(10, 0)));
    assert_eq!(seen_at(now - 20 * 3600, now, 3600), Seen::Yesterday(LocalTime::new(17, 0)));
    assert_eq!(seen_at(now - 50 * 86_400, now, 3600), Seen::On(Date { day: 4, month: 10 }));
    for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2026, 11, 23), (2024, 12, 31)] {
        let days = super::real::days_from_civil(y, m, d);
        assert_eq!(super::real::civil_from_days(days), (y, m as u8, d as u8));
    }
    assert_eq!(super::real::days_from_civil(2026, 11, 23) * 86_400 + 12 * 3600, now as i64);
}

#[test]
fn the_real_app_keeps_a_limit_and_a_local_name() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    assert_eq!(port.speaker(&id).unwrap().volume_limit, Some(100), "no limit");
    port.act(Act::VolumeLimit(id.clone(), 70));
    assert_eq!(port.speaker(&id).unwrap().volume_limit, Some(70));
    assert_eq!(app.volume_limit(&id), Some(70));
    port.act(Act::VolumeLimit(id.clone(), 100));
    assert_eq!(app.volume_limit(&id), None, "100 is no limit");

    port.act(Act::ShowAs(id.clone(), "Garage shelf".into()));
    assert_eq!(app.speaker_settings(&id).show_as.as_deref(), Some("Garage shelf"));
    let page = port.speaker(&id).unwrap();
    assert_eq!(page.show_as.as_deref(), Some("Garage shelf"));
    assert_eq!(page.row.name, "Garage shelf");
    port.act(Act::ShowAs(id.clone(), "  ".into()));
    assert_eq!(app.speaker_settings(&id).show_as, None, "an empty name gives it its own back");
}

#[test]
fn the_real_app_lists_refused_devices_and_allows_one() {
    let (app, port, _) = real();
    app.set_listening_mode(ListeningMode::AlwaysBlock);
    let peer: std::net::IpAddr = "192.0.2.77".parse().unwrap();
    assert!(app.check_stream_client(peer).is_err());
    let refused = port.privacy().refused.unwrap();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].address, "192.0.2.77");
    assert_eq!(refused[0].name, None, "a device discovery doesn't know has no name");
    // Only a device that asked and was refused can be allowed, from the
    // page that lists it.
    port.act(Act::Allow { address: "192.0.2.99".into(), speaker: String::new(), until_close: true });
    assert!(!app.is_speaker_peer("192.0.2.99".parse().unwrap()), "a device that never asked");
    port.act(Act::Allow { address: "192.0.2.77".into(), speaker: "kitchen".into(), until_close: true });
    assert!(!app.is_speaker_peer(peer), "it asked beside no speaker");
    assert_eq!(port.privacy().refused.unwrap().len(), 1);
    port.act(Act::Allow { address: "192.0.2.77".into(), speaker: String::new(), until_close: true });
    assert!(port.privacy().refused.unwrap().is_empty());
    assert!(app.check_stream_client(peer).is_err(), "nothing fetches while the place is This PC");
    assert_eq!(port.privacy().permissions[0].scope, ListeningScope::UntilClose);
    for id in ["Kitchen", "Den"] {
        let _session = app.stream_gate.grant_beside(id, [], []);
        assert!(app.check_stream_client(peer).is_ok());
    }
    port.act(Act::StopAllowing { address: peer.to_string(), speaker: String::new() });
    let _session = app.stream_gate.grant_beside("Den", [], []);
    assert!(app.check_stream_client(peer).is_err());
}

#[test]
fn a_speakers_page_lists_the_devices_allowed_for_it_and_takes_one_back() {
    let (app, port, _) = real();
    let den = app.add_manual_speaker(crate::manual_speakers::ManualKind::Upnp, "Den", "http://192.0.2.31:49152/desc.xml", "").unwrap();
    let garage = with_speaker(&app);
    // Allowed for Den, as kept from an earlier run: listed on Den's page,
    // in the order they were allowed, and on no other.
    app.allow_for(&den, "192.0.2.51".parse::<std::net::IpAddr>().unwrap(), Some("Den Sub".into()));
    app.allow_for(&den, "192.0.2.52".parse::<std::net::IpAddr>().unwrap(), None);
    let listed = |id: &str| port.speaker(id).unwrap().allowed;
    let sub = Allowed { name: Some("Den Sub".into()), address: "192.0.2.51".into() };
    let other = Allowed { name: None, address: "192.0.2.52".into() };
    assert_eq!(listed(&den), vec![sub.clone(), other.clone()]);
    assert!(listed(&garage).is_empty());
    // Taken back from Den's page, and only from there: no longer kept,
    // and the other stays.
    port.act(Act::StopAllowing { address: "192.0.2.51".into(), speaker: garage.clone() });
    assert_eq!(listed(&den), vec![sub, other.clone()]);
    port.act(Act::StopAllowing { address: "192.0.2.51".into(), speaker: den.clone() });
    assert_eq!(listed(&den), vec![other]);
    assert_eq!(app.allowed_for(&den).len(), 1);
}

#[test]
fn the_search_check_names_each_network_and_what_windows_treats_it_as() {
    use super::real::find_lines;
    use crate::discovery_net::{NetAdapter, Resolved};
    use crate::model::facts::NetworkSeen;
    use crate::model::situation::ConnKind;
    let adapter = |n: u8, name: &str, ip: &str| NetAdapter { key: format!("{{0A1B2C3D-0000-0000-0000-00000000000{n}}}"), name: name.into(), ipv4: vec![ip.parse().unwrap()] };
    let adapters = [adapter(1, "Wi-Fi", "192.168.1.23"), adapter(2, "Ethernet 2", "10.0.0.5"), adapter(3, "Corp VPN", "10.8.0.2")];
    // Windows writes an adapter's id without braces, in either case.
    let seen = |id: &str, name: &str, private, kind| NetworkSeen { adapter: Some(id.into()), name: Some(name.into()), private, kind, vpn: false };
    let networks = [
        seen("0a1b2c3d-0000-0000-0000-000000000001", "HomeNet", Some(true), ConnKind::WiFi),
        seen("0A1B2C3D-0000-0000-0000-000000000002", "Ethernet 2", Some(false), ConnKind::Wired),
        seen("0A1B2C3D-0000-0000-0000-000000000003", "corp.example", Some(false), ConnKind::Other),
    ];
    let place = |adapter: &str, network: Option<&str>, address: &str| NetworkPlace { adapter: adapter.into(), network: network.map(String::from), address: address.into() };
    let wifi = Adapter { key: adapters[0].key.clone(), name: "Wi-Fi".into() };
    assert_eq!(
        find_lines(&Resolved::All, &adapters, &networks, 4),
        [
            FindLine::LookingOn { place: place("Wi-Fi", Some("HomeNet"), "192.168.1.x"), found: 4 },
            // A network Windows named after its adapter goes by one name.
            FindLine::LookingOn { place: place("Ethernet 2", None, "10.0.0.x"), found: 0 },
            // A VPN goes by its adapter's name, and what Windows treats it
            // as is no finding about the network the speakers are on.
            FindLine::Vpn { vpn: place("Corp VPN", None, "10.8.0.x"), only: wifi },
            FindLine::Profile { network: "HomeNet".into(), private: true },
            FindLine::Profile { network: "Ethernet 2".into(), private: false },
        ]
    );
    // One adapter chosen: its network alone.
    let chosen = Resolved::Active { name: "Ethernet 2".into(), ip: "10.0.0.5".parse().unwrap() };
    assert_eq!(
        find_lines(&chosen, &adapters, &networks, 1),
        [FindLine::LookingOn { place: place("Ethernet 2", None, "10.0.0.x"), found: 1 }, FindLine::Profile { network: "Ethernet 2".into(), private: false }]
    );
    // Where Windows doesn't say what it treats a network as (a domain's
    // network), or says nothing of the adapter, no finding is made up.
    let quiet = [NetworkSeen { private: None, ..networks[0].clone() }];
    assert_eq!(
        find_lines(&Resolved::All, &adapters[..2], &quiet, 0),
        [
            FindLine::LookingOn { place: place("Wi-Fi", Some("HomeNet"), "192.168.1.x"), found: 0 },
            FindLine::LookingOn { place: place("Ethernet 2", None, "10.0.0.x"), found: 0 },
        ]
    );
    // A network without a name goes by its adapter's.
    let unnamed = [NetworkSeen { name: None, private: Some(false), ..networks[0].clone() }];
    assert_eq!(
        find_lines(&Resolved::All, &adapters[..1], &unnamed, 0),
        [FindLine::LookingOn { place: place("Wi-Fi", None, "192.168.1.x"), found: 0 }, FindLine::Profile { network: "Wi-Fi".into(), private: false }]
    );
    assert_eq!(find_lines(&Resolved::Paused { name: "Wi-Fi".into() }, &adapters, &networks, 0), [FindLine::AdapterOff { adapter: "Wi-Fi".into() }]);
    // A tunnel's adapter carries the name the tunnel was given: what
    // Windows says of the adapter makes it a VPN, not its name. A
    // virtual switch is no VPN, and is a network the app looks on.
    let adapters = [adapter(1, "Wi-Fi", "192.168.1.23"), adapter(2, "home", "10.99.0.2"), adapter(3, "vEthernet (Default Switch)", "172.20.0.1")];
    let networks = [
        seen("0a1b2c3d-0000-0000-0000-000000000001", "HomeNet", Some(true), ConnKind::WiFi),
        NetworkSeen { vpn: true, ..seen("0a1b2c3d-0000-0000-0000-000000000002", "home", Some(false), ConnKind::Other) },
        seen("0a1b2c3d-0000-0000-0000-000000000003", "Unidentified network", Some(false), ConnKind::Other),
    ];
    assert_eq!(
        find_lines(&Resolved::All, &adapters, &networks, 0),
        [
            FindLine::LookingOn { place: place("Wi-Fi", Some("HomeNet"), "192.168.1.x"), found: 0 },
            FindLine::LookingOn { place: place("vEthernet (Default Switch)", None, "172.20.0.x"), found: 0 },
            FindLine::Vpn { vpn: place("home", None, "10.99.0.x"), only: Adapter { key: adapters[0].key.clone(), name: "Wi-Fi".into() } },
            FindLine::Profile { network: "HomeNet".into(), private: true },
        ]
    );
}

#[test]
fn the_search_check_names_the_search_that_couldnt_start() {
    let (app, settings, _) = real();
    let failed = || -> Vec<FindLine> {
        let lines = settings.discovery_check().lines;
        lines.into_iter().filter(|l| matches!(l, FindLine::AirPlaySearchFailed | FindLine::SendspinSearchFailed)).collect()
    };
    assert!(failed().is_empty());
    *app.sendspin.discovery_error.lock().unwrap() = Some("no socket".into());
    assert_eq!(failed(), [FindLine::SendspinSearchFailed]);
    app.set_airplay_discovery_error(Some("no socket".into()));
    assert_eq!(failed(), [FindLine::AirPlaySearchFailed, FindLine::SendspinSearchFailed]);
    *app.sendspin.discovery_error.lock().unwrap() = None;
    assert_eq!(failed(), [FindLine::AirPlaySearchFailed]);
}

#[test]
fn music_assistants_page_hears_of_a_public_network_the_app_looks_on() {
    use crate::discovery_net::NetAdapter;
    use crate::model::facts::NetworkSeen;
    use crate::model::situation::ConnKind;
    use crate::model::{samples, view::view, PortCore};
    let (app, settings, _) = real();
    app.set_network_adapters(vec![NetAdapter {
        key: "{0A1B2C3D-0000-0000-0000-000000000001}".into(),
        name: "Wi-Fi".into(),
        ipv4: vec!["192.168.1.23".parse().unwrap()],
    }]);
    // Before the panel's state is there, nothing is known of the network.
    assert_eq!(settings.music_assistant().public_network, None);
    let mut scene = samples::named("kitchen-playing");
    scene.networks = vec![NetworkSeen {
        adapter: Some("0A1B2C3D-0000-0000-0000-000000000001".into()),
        name: Some("HomeNet".into()),
        private: Some(false),
        kind: ConnKind::WiFi,
        vpn: false,
    }];
    let port = Arc::new(PortCore::new(view(scene, None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    // Music Assistant isn't connected, and it has to reach this PC.
    assert_eq!(settings.music_assistant().public_network.as_deref(), Some("HomeNet"));
}

#[test]
fn the_search_check_reads_the_networks_the_panel_knows() {
    use crate::discovery_net::NetAdapter;
    use crate::model::facts::NetworkSeen;
    use crate::model::situation::ConnKind;
    use crate::model::{samples, view::view, PortCore};
    let (app, settings, _) = real();
    app.set_network_adapters(vec![NetAdapter {
        key: "{0A1B2C3D-0000-0000-0000-000000000001}".into(),
        name: "Wi-Fi".into(),
        ipv4: vec!["192.168.1.23".parse().unwrap()],
    }]);
    let looking = |network: Option<&str>| FindLine::LookingOn {
        place: NetworkPlace { adapter: "Wi-Fi".into(), network: network.map(String::from), address: "192.168.1.x".into() },
        found: 0,
    };
    // Before the panel's state is there, the adapter alone is named.
    assert_eq!(settings.discovery_check().lines, [looking(None)]);
    let mut scene = samples::named("kitchen-playing");
    scene.networks = vec![NetworkSeen {
        adapter: Some("0A1B2C3D-0000-0000-0000-000000000001".into()),
        name: Some("HomeNet".into()),
        private: Some(false),
        kind: ConnKind::WiFi,
        vpn: false,
    }];
    let port = Arc::new(PortCore::new(view(scene, None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    assert_eq!(settings.discovery_check().lines, [looking(Some("HomeNet")), FindLine::Profile { network: "HomeNet".into(), private: false }]);
}

#[test]
fn on_a_public_network_only_a_speaker_beyond_this_pcs_own_subnets_is_kept_out() {
    use super::real::beyond_own_subnets;
    use crate::discovery_net::LanTargets;
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    let lan = LanTargets::from_networks([("192.168.1.23".parse().unwrap(), 24), ("10.8.0.2".parse().unwrap(), 16)]);
    // Setup's rule lets in every address of the PC's own subnets.
    assert!(!beyond_own_subnets(&lan, ip("192.168.1.50")));
    assert!(!beyond_own_subnets(&lan, ip("10.8.200.7")));
    // A speaker routed in from another subnet is still kept out.
    assert!(beyond_own_subnets(&lan, ip("192.168.2.50")));
    assert!(beyond_own_subnets(&lan, ip("10.9.0.5")));
}

#[test]
fn a_manual_airplay_port_must_be_valid_before_the_address_is_saved() {
    let (app, settings, _) = real();
    let add = |port: &str| settings.act(Act::AddByHand { airplay: true, host: "garage.local".into(), port: port.into(),
        description: String::new(), name: String::new() });
    add("70000");
    assert!(matches!(settings.probe(), Probe::Invalid(message) if message.contains("65535")));
    assert!(app.user_config.lock().unwrap().manual_speakers.is_empty());
    add("");
    assert_eq!(app.user_config.lock().unwrap().manual_speakers[0].port, crate::manual_speakers::DEFAULT_AIRPLAY_PORT);
}

#[test]
fn the_chime_check_tracks_only_the_chosen_attempt_and_accepts_a_late_fetch() {
    use crate::http_server::{ChimeAttempt, ChimeEvidence};
    use crate::airplay::Reached;
    use std::time::{Instant, Duration};
    let (app, settings, _) = real();
    let speaker = crate::model::SpeakerId::new("office");
    let ip = "127.0.0.1".parse().unwrap();
    let play = |age| ChimeEvidence::Play { accepted: Instant::now() - Duration::from_secs(age), ip };
    *app.hub.chime.lock().unwrap() = Some(ChimeAttempt { level: None, muted: None, samples: Default::default(), gen: 8, speaker: speaker.clone(), fetched: false, evidence: play(1) });
    assert_eq!(settings.chime_check(&crate::model::SpeakerId::new("kitchen")), ChimeCheck::Unknown);
    assert_eq!(settings.chime_check(&speaker), ChimeCheck::Waiting);
    app.hub.chime_evidence(7, play(10));
    assert_eq!(settings.chime_check(&speaker), ChimeCheck::Waiting);
    app.hub.chime_evidence(8, play(5));
    assert!(matches!(settings.chime_check(&speaker), ChimeCheck::NotFetched(_)));
    app.hub.chime.lock().unwrap().as_mut().unwrap().fetched = true;
    assert_eq!(settings.chime_check(&speaker), ChimeCheck::Requested);
    for (reached, expected) in [(None, ChimeCheck::Unknown), (Some(Reached::No { silent: false }), ChimeCheck::Unknown),
        (Some(Reached::No { silent: true }), ChimeCheck::NotReached(None)), (Some(Reached::Yes), ChimeCheck::Reached)] {
        app.hub.chime_evidence(8, ChimeEvidence::AirPlay { reached, ip, realtime_choice: true, way: crate::airplay::record::AirPlayWay::AIRPLAY1 });
        assert_eq!(settings.chime_check(&speaker), expected);
    }
}

#[test]
fn the_playback_check_names_the_place_before_its_session_starts() {
    use crate::model::{samples, view::view, PortCore};
    let (app, settings, _) = real();
    let port = Arc::new(PortCore::new(view(samples::named("kitchen-nothing-playing"), None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    assert!(!app.is_speaker_bound());
    assert_eq!(settings.playback_check(&port.snapshot().scene).speaker.as_deref(), Some("Kitchen"));
    port.publish(view(samples::named("pc-plain"), None, false, 2));
    assert_eq!(settings.playback_check(&port.snapshot().scene).speaker, None);
}

#[test]
fn the_playback_check_reads_its_first_steps_from_what_the_panel_shows() {
    use crate::model::{samples, view::view, PortCore};
    let (app, settings, _) = real();
    let port = Arc::new(PortCore::new(view(samples::named("kitchen-nothing-playing"), None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    // Nothing plays: the check stops at its first step, as the panel says.
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.playing, c.windows, c.connected), (Some(Err(None)), None, None));
    // Sound goes to the place: Windows sends it here, and the connection
    // is looked at next.
    port.publish(view(samples::named("kitchen-playing"), None, false, 2));
    assert!(!app.is_speaker_bound());
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.playing, c.windows, c.connected), (Some(Ok(None)), Some(Ok(WindowsSends::ToUs)), Some(Err(()))));
    // An app stayed on another output while the rest goes to the place:
    // it is named, and the links after it are still looked at, since the
    // speaker may be silent for a reason of its own.
    // The output goes by the name the panel's rows give it: its own.
    let except = || samples::named("kitchen-except-an-app");
    assert!(except().outputs.iter().any(|o| o.name == "Speakers" && o.friendly == "Speakers (Realtek Audio)"));
    port.publish(view(except(), None, false, 3));
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!(c.playing, Some(Ok(None)));
    assert!(matches!(&c.windows, Some(Ok(WindowsSends::AppsElsewhere(apps))) if apps == &[("Chrome".to_string(), "Speakers".to_string())]), "{:?}", c.windows);
    assert_eq!(c.connected, Some(Err(())));
    // Nothing else plays: the app is what plays, and the check ends there.
    let mut scene = except();
    scene.situation.doing = crate::model::situation::Doing::NothingPlaying;
    scene.situation.input_active = false;
    port.publish(view(scene, None, false, 4));
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!(c.playing, Some(Ok(Some("Chrome".into()))));
    assert!(matches!(&c.windows, Some(Err(WindowsSends::AppsElsewhere(apps))) if apps == &[("Chrome".to_string(), "Speakers".to_string())]), "{:?}", c.windows);
    assert_eq!((c.connected, c.taking, c.volume), (None, None, None));
    // The app can't read the sound Windows sends it: the check ends there
    // whatever plays, and goes on once the sound is read again.
    port.publish(view(samples::named("kitchen-playing"), None, false, 5));
    app.note_sound_input_lost("the device went away");
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.playing, c.windows, c.connected), (Some(Ok(None)), Some(Err(WindowsSends::InputLost)), None));
    app.note_sound_input_back();
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.windows, c.connected), (Some(Ok(WindowsSends::ToUs)), Some(Err(()))));
}

#[test]
fn the_playback_check_says_what_the_speaker_page_knows_about_the_place() {
    use crate::model::{samples, view::view, PortCore};
    let (app, settings, _) = real();
    let port = Arc::new(PortCore::new(view(samples::named("kitchen-playing"), None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    assert!(!settings.playback_check(&port.snapshot().scene).apple_tv);
    // An Apple TV may not pass the sound on to its HomePods: the check's
    // last lines say so.
    let mut scene = samples::named("kitchen-playing");
    scene.speakers.iter_mut().find(|s| s.id == samples::kitchen()).unwrap().kind = SpeakerKind::AppleTv;
    port.publish(view(scene, None, false, 2));
    assert!(settings.playback_check(&port.snapshot().scene).apple_tv);
}

#[test]
fn the_playback_check_follows_music_assistants_server() {
    use crate::model::{samples, situation::Standing, view::view, PortCore};
    use crate::sendspin::source::SourceState;
    let (app, settings, _) = real();
    app.set_sendspin_source_enabled(true).unwrap();
    app.streaming_enabled.store(true, std::sync::atomic::Ordering::Release);
    app.connect_again(crate::sendspin_app::MA_OUTPUT_ID).unwrap();
    assert!(app.is_speaker_bound(), "choosing Music Assistant binds a session with no server there");
    let port = Arc::new(PortCore::new(view(samples::named("music-assistant-playing"), None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    // No server is connected: the check says so and ends there.
    let c = settings.playback_check(&port.snapshot().scene);
    assert!(c.server_away);
    assert_eq!((c.connected, c.taking, c.volume), (Some(Err(())), None, None));
    // A server that only asks to pair isn't one that plays.
    app.set_sendspin_source_state(SourceState::NeedsPairing { server: "Server".into() });
    let c = settings.playback_check(&port.snapshot().scene);
    assert!(c.server_away && c.connected == Some(Err(())));
    // Connected, and it hasn't started this PC's sound: the panel's note.
    app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: false });
    let mut scene = samples::named("music-assistant-playing");
    scene.situation.standing.push(Standing::MusicAssistantNotStarted);
    port.publish(view(scene, None, false, 2));
    let c = settings.playback_check(&port.snapshot().scene);
    assert!(!c.server_away);
    assert_eq!((c.connected, c.taking, c.volume), (Some(Ok(())), Some(Taking::NotAsking { two_ways: false }), None));
    // It plays this PC's sound.
    app.set_sendspin_source_state(SourceState::Connected { server: "Server".into(), streaming: true });
    port.publish(view(samples::named("music-assistant-playing"), None, false, 3));
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.connected, c.taking), (Some(Ok(())), Some(Taking::Yes)));
    assert!(matches!(c.volume, Some(Ok(_))), "{:?}", c.volume);
    // A pause pressed on the speaker that left sound going: the check
    // reads it from the panel's state, whatever the speaker is, and ends
    // there.
    let mut scene = samples::named("music-assistant-playing");
    let speaker = scene.situation.place_speaker().cloned().unwrap();
    scene.situation.standing.push(Standing::PausedAtSpeaker { speaker });
    port.publish(view(scene, None, false, 4));
    let c = settings.playback_check(&port.snapshot().scene);
    assert_eq!((c.connected, c.taking, c.volume), (Some(Ok(())), Some(Taking::Paused), None));
    app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn the_playback_check_says_not_reached_only_where_it_means_something() {
    use super::real::says_not_reached;
    use crate::airplay::Reached;
    // A speaker that follows this PC's clock stays silent until it has
    // reached this PC.
    assert!(says_not_reached(Some(Reached::No { silent: true }), false));
    assert!(says_not_reached(Some(Reached::No { silent: true }), true));
    // Any other may play without it: said only where Windows Firewall
    // may be keeping it out.
    assert!(says_not_reached(Some(Reached::No { silent: false }), true));
    assert!(!says_not_reached(Some(Reached::No { silent: false }), false));
    assert!(!says_not_reached(Some(Reached::Yes), true));
    // Too early to tell, or not an AirPlay speaker.
    assert!(!says_not_reached(None, true));
    // With nothing playing to a speaker, the app has no session to ask.
    let (app, port, _) = real();
    assert_eq!(app.speaker_reached_this_pc(), None);
    assert!(!port.playback_check(&crate::model::samples::named("kitchen-playing")).not_reached);
    assert_eq!(port.playback_check(&crate::model::samples::named("kitchen-playing")).airplay, None);
}

#[test]
fn the_playback_check_reads_the_level_and_mute_the_panel_shows() {
    use crate::model::{facts::Level, samples, view::view, PortCore};
    let (app, settings, _) = real();
    // Music Assistant as the output, playing this PC's sound: it is bound
    // with no speaker to reach.
    app.set_sendspin_source_enabled(true).unwrap();
    app.set_sendspin_source_state(crate::sendspin::source::SourceState::Connected { server: "Server".into(), streaming: true });
    app.streaming_enabled.store(true, std::sync::atomic::Ordering::Release);
    app.connect_again(crate::sendspin_app::MA_OUTPUT_ID).unwrap();
    assert!(app.is_speaker_bound());
    let mut scene = samples::named("music-assistant-playing");
    scene.volume.place = Some(Level::at(32));
    let port = Arc::new(PortCore::new(view(scene.clone(), None, false, 1)));
    app.engine_port.set(Arc::downgrade(&port)).unwrap();
    assert_eq!(settings.playback_check(&port.snapshot().scene).volume, Some(Ok(Volume::Level(32))));
    // A muted place is silent at any level.
    scene.volume.place.as_mut().unwrap().muted = true;
    port.publish(view(scene.clone(), None, false, 2));
    assert_eq!(settings.playback_check(&port.snapshot().scene).volume, Some(Err(Volume::Muted)));
    scene.volume.place = Some(Level::at(0));
    port.publish(view(scene, None, false, 3));
    assert_eq!(settings.playback_check(&port.snapshot().scene).volume, Some(Err(Volume::Zero)));
    app.set_sendspin_source_enabled(false).unwrap();
}

#[test]
fn each_report_choice_applies_independently_to_the_named_speaker() {
    let (app, port, _) = real();
    let garage = with_speaker(&app);
    let kitchen = app.add_manual_speaker(crate::manual_speakers::ManualKind::AirPlay, "Kitchen", "192.0.2.41", "7000").unwrap();
    app.record_fault("Lost connection: RTSP status 453");
    app.record_error("Audio capture stopped: status 23");
    for hidden in [false, true] {
        if hidden { port.act(Act::HideSpeaker(garage.clone())); }
        for mask in 0..16 {
            let parts = ReportParts { speakers: mask & 1 != 0, diagnostics: mask & 2 != 0,
                versions: mask & 4 != 0, log: mask & 8 != 0 };
            let text = port.report_for(parts, Some(&kitchen));
            for other in ["Garage", &garage, "192.0.2.40"] { assert!(!text.contains(other), "{parts:?}: {text}"); }
            for own in ["Kitchen", kitchen.as_str(), "192.0.2.41"] { assert_eq!(text.contains(own), parts.speakers); }
            assert_eq!(text.contains("Audio capture stopped"), parts.diagnostics);
            assert_eq!(text.contains("[statistics just before it]"), parts.diagnostics);
            assert_eq!(text.contains("Last message: Audio capture stopped: status 23"), parts.speakers && parts.diagnostics);
            assert_eq!(text.contains("Lost connection: RTSP status 453"), parts.speakers && parts.diagnostics);
            assert_eq!(text.contains(crate::display_version()), parts.versions);
        }
    }
}

#[test]
fn a_default_problem_report_omits_other_hidden_speakers() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    app.add_manual_speaker(crate::manual_speakers::ManualKind::AirPlay, "Kitchen", "192.0.2.41", "7000").unwrap();
    port.act(Act::HideSpeaker(id.clone()));
    assert!(!app.speaker_view().speakers.iter().any(|s| s.id == id));
    let report = port.report(ReportParts::default());
    assert!(!report.contains("Garage") && !report.contains("192.0.2.40") && !report.contains(&id),
        "the default report includes the hidden Garage speaker");
}

#[test]
fn a_report_without_speaker_details_omits_identifying_text_from_every_part() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    let message = format!("Garage AirPlay {id} 192.0.2.40");
    *app.connecting.lock().unwrap() = Some(message.clone());
    app.record_error(&message);
    app.record_fault(&message);
    let report = port.report(ReportParts { speakers: false, log: true, ..ReportParts::default() });
    assert!(report.contains("[now]") && report.contains("[statistics just before it]"));
    for detail in ["Garage", "AirPlay", &id, "192.0.2.40"] {
        assert!(!report.contains(detail), "{report}");
    }

    let mut h = Harness::dialog(Dialog::Report(ReportDialog::with_text("Bedroom is silent")), ScriptedSettings::new());
    h.click("The end of the log");
    h.click("Speaker names, kinds, addresses and device IDs");
    h.click("Open a public GitHub issue");
    // The person's own words go as written; the app adds no speaker details.
    assert!(h.clipboard.contains("Bedroom is silent")
        && !h.clipboard.contains("driver: stream start")
        && ["Kitchen", "Sonos", "192.168"].iter().all(|detail| !h.clipboard.contains(detail)));
}

#[test]
fn saving_a_report_reports_the_file_and_folder_results() {
    let (_, settings, desk) = real();
    let dir = std::env::temp_dir().join(format!("sts-report-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(settings.save_report("report").recv().unwrap(), ReportSave::Cancelled);
    *desk.destination.lock().unwrap() = Some(dir.clone());
    assert_eq!(settings.save_report("report").recv().unwrap(), ReportSave::Failed,
        "saving onto a folder (still a folder afterwards: {})", dir.is_dir());
    let file = dir.join("my report.txt");
    *desk.destination.lock().unwrap() = Some(file.clone());
    assert_eq!(settings.save_report("report").recv().unwrap(), ReportSave::Saved(file.display().to_string()));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "report");
    assert!(desk.opened.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
    desk.refuse_folder.store(true, Ordering::Relaxed);
    let url = settings.open_report_issue().unwrap_err();
    let port = ScriptedSettings::new();
    port.set(|s| s.issue_result = Err(url.clone()));
    let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), port);
    h.click("Open a public GitHub issue");
    assert!(h.shows(&url) && h.shows("browser couldn’t open"));
    assert_eq!(h.report_mark(), Some(crate::ui::text::Mark::Warning));

    for (result, words) in [
        (ReportSave::Failed, "Couldn’t save the report there. Try another folder or copy the report."),
        (ReportSave::Saved("my report.txt".into()), "Saved as “my report.txt”."),
    ] {
        let port = ScriptedSettings::new();
        let mark = if result == ReportSave::Failed { crate::ui::text::Mark::Warning } else { crate::ui::text::Mark::Done };
        port.set(|s| s.report_save = result);
        let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), port);
        h.click("Save as a file…");
        assert!(h.shows(words));
        assert_eq!(h.report_mark(), Some(mark));
    }
}

#[test]
fn the_report_form_only_promises_the_last_error_when_it_is_included() {
    let (app, port, _) = real();
    app.record_error("Audio capture stopped");
    let parts = ReportParts { speakers: false, ..ReportParts::default() };
    let report = port.report(parts);
    let mut h = Harness::dialog(Dialog::Report(ReportDialog::default()), ScriptedSettings::new());
    h.click("Speaker names, kinds, addresses and device IDs");
    assert!(!h.has("Playback statistics and the last error") || report.contains("Audio capture stopped"),
        "the form promises the last error but the report omits Audio capture stopped");
}

#[test]
fn diagnostics_keep_a_nonidentifying_last_error_when_speakers_are_omitted() {
    let (app, port, _) = real();
    app.record_error("Audio capture stopped");
    let report = port.report(ReportParts { speakers: false, ..ReportParts::default() });
    assert!(report.contains("Audio capture stopped"), "the selected diagnostics omit the last error");
}

#[test]
fn diagnostics_follows_the_report_versions_checkbox() {
    let (_, port, _) = real();
    let report = |versions| port.report(ReportParts { versions, diagnostics: true, speakers: false, log: false });
    let with = report(true);
    assert!(with.contains(&format!("{} v{} diagnostics", crate::PRODUCT_NAME, crate::display_version())));
    let without = report(false);
    assert_eq!(without.lines().next().unwrap(), format!("{} diagnostics", crate::PRODUCT_NAME));
    assert!(!without.contains(crate::display_version()));
    assert!(without.contains("[now]"));
}

#[test]
fn release_about_reads_the_daily_switch_without_waiting_on_itself() {
    let (_, port, _) = real();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(port.about_as(false).updates.daily).unwrap());
    assert_eq!(recv.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), Some(true));
}

#[test]
fn skip_takes_effect_on_the_last_check_and_survives_restart() {
    use crate::app::UpdateOutcome;
    use crate::update_check::ReleaseInfo;
    let (app, port, _) = real();
    let release = ReleaseInfo { tag: "V99.9.9".into(), version: semver::Version::new(99,9,9), url: "release-page".into(), installer: None };
    app.finish_update_check(UpdateOutcome::Available(release.clone()), false);
    app.user_config.lock().unwrap().update_latest_tag = Some(release.tag.clone());
    port.act(Act::SkipVersion("99.9.9".into()));
    let skipped = UpdateState::Skipped { version: "99.9.9".into() };
    assert_eq!(port.about_as(false).updates.state, skipped);
    assert!(app.offered_update().is_none());
    app.update.lock().unwrap().last = None;
    assert_eq!(port.about_as(false).updates.state, skipped);
    app.finish_update_check(UpdateOutcome::Available(release.clone()), false);
    assert_eq!(port.about_as(false).updates.state, skipped);
    app.finish_update_check(UpdateOutcome::Available(release), true);
    assert_eq!(app.offered_update().as_deref(), Some("99.9.9"));
    assert!(matches!(port.about_as(false).updates.state, UpdateState::Available { .. }));
    assert!(app.skipped_version("v99.9.9"), "the panel still respects the skip");
}

#[test]
fn excluding_versions_also_excludes_the_startup_version_in_the_log() {
    const PROBE: &str = "STS_REPORT_STARTUP_VERSION_PROBE";
    if std::env::var_os(PROBE).is_some() {
        let (_, port, _) = real();
        let report = port.report(ReportParts { versions: false, log: true, ..ReportParts::default() });
        assert!(report.contains("Audio started"), "the selected log is missing");
        assert!(!report.contains("1.2.3"), "the unchecked app version is still in the log");
        return;
    }

    // Give the report its own log folder without changing another test's environment.
    let local = std::env::temp_dir().join(format!("sts-report-startup-{}", std::process::id()));
    let logs = local.join("StreamToSpeaker");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("test.log"), "[INFO stream_to_speaker] Stream To Speaker v1.2.3 entering main()\nAudio started").unwrap();
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "settings::tests::excluding_versions_also_excludes_the_startup_version_in_the_log", "--test-threads=1"])
        .env("LOCALAPPDATA", &local).env(PROBE, "1").output().unwrap();
    std::fs::remove_dir_all(local).unwrap();
    let output = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success() && output.contains("1 passed"), "{output}");
}

#[test]
fn a_support_log_omits_music_assistant_pairing_codes() {
    let file = std::env::temp_dir().join(format!("sts-report-pairing-{}.log", std::process::id()));
    std::fs::write(&file, "Sendspin source: pairing code for Home is 123456\nAudio started").unwrap();
    let report = super::real::report_log(crate::model::text::Lang::English, Some(&file), true);
    std::fs::remove_file(file).unwrap();
    assert!(!report.contains("123456"), "the report contains the pairing code");
}

#[test]
fn a_support_log_omits_the_artist_and_song_title() {
    let file = std::env::temp_dir().join(format!("sts-report-song-{}.log", std::process::id()));
    std::fs::write(&file, "[DEBUG stream_to_speaker::app] now-playing → speaker: Test Artist — Test Song\nAudio started").unwrap();
    let report = super::real::report_log(crate::model::text::Lang::English, Some(&file), true);
    std::fs::remove_file(file).unwrap();
    assert!(!report.contains("Test Artist") && !report.contains("Test Song"), "the report contains track metadata");
}

#[test]
fn an_old_logs_ordinary_lines_are_included_word_for_word() {
    let file = std::env::temp_dir().join(format!("sts-report-choices-{}.log", std::process::id()));
    let warning = "[WARN app] Kitchen refused SET_PARAMETER: status 453";
    let clock = "[INFO airplay] clock is 238 µs ahead";
    let startup = "[INFO app] Stream To Speaker v6.7.8 entering main()";
    std::fs::write(&file, [startup, warning, "[INFO app] Sendspin source: pairing code for Home", "server is 456789",
        clock, "[DEBUG app] now-playing → speaker: Private Artist — Private Song", "second title line"].join("\n")).unwrap();
    for versions in [false, true] {
        let log = super::real::report_log(crate::model::Lang::English, Some(&file), versions);
        let mut expected = Vec::new();
        if versions { expected.push(startup); }
        expected.extend([warning, clock]);
        assert_eq!(log, expected.join("\n"));
    }
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_general_report_lists_visible_speakers_when_details_are_checked() {
    let (app, port, _) = real();
    let garage = with_speaker(&app);
    let kitchen = app.add_manual_speaker(crate::manual_speakers::ManualKind::AirPlay, "Kitchen", "192.0.2.41", "7000").unwrap();
    for hide in [false, true] {
        if hide { port.act(Act::HideSpeaker(garage.clone())); }
        for speakers in [true, false] {
            let report = port.report_for(ReportParts { speakers, ..Default::default() }, None);
            for detail in ["Garage", "192.0.2.40", &garage] { assert_eq!(report.contains(detail), speakers && !hide); }
            for detail in ["Kitchen", "192.0.2.41", &kitchen] { assert_eq!(report.contains(detail), speakers); }
        }
    }
}

#[test]
fn a_report_includes_only_the_recent_log_lines_or_the_read_error() {
    use crate::model::text::Lang;
    use super::real::report_log;
    let lang = Lang::English;
    assert_eq!(report_log(lang, None, true), "The log couldn’t be read.");
    let file = std::env::temp_dir().join(format!("sts-report-lines-{}.log", std::process::id()));
    let original: Vec<_> = (1..=450).map(|i| format!("[2026-12-05T12:00:00.{i:03}Z] driver: stream start")).collect();
    std::fs::write(&file, original.join("\r\n")).unwrap();
    assert_eq!(report_log(lang, Some(&file), true), original[50..].join("\n"));
    std::fs::remove_file(&file).unwrap();
    assert_eq!(report_log(lang, Some(&file), true), "The log couldn’t be read.");
}

#[test]
fn showing_the_kept_settings_selects_the_original_and_dismisses_only_on_success() {
    use crate::{app::App, user_config::UserConfig};
    let dir = std::env::temp_dir().join(format!("sts-kept-settings-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{"prefer_realtime_airplay":"true"}"#).unwrap();
    let cfg = UserConfig::load_at_path(path);
    let kept = cfg.load_notice().reset_kept_as.clone().unwrap();
    let app = App::with_settings(App::test_config(), cfg, None, None);
    let desktop = Arc::new(FakeDesktop::default());
    let port = AppSettings::with_desktop(app.clone(), desktop.clone());
    port.act(Act::OpenSettingsFolder);
    assert_eq!(desktop.opened.lock().unwrap().as_slice(), [dir.display().to_string()]);
    desktop.refuse_folder.store(true, Ordering::Relaxed);
    port.act(Act::ShowSettingsCopy);
    assert!(app.settings_attention().1.is_some());
    desktop.refuse_folder.store(false, Ordering::Relaxed);
    port.act(Act::ShowSettingsCopy);
    assert_eq!(*desktop.selected.lock().unwrap(), [kept.clone(), kept]);
    assert!(app.settings_attention().1.is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn closing_the_music_assistant_code_leaves_the_attempt_on_its_page() {
    let port = ScriptedSettings::new();
    port.set(|s| {
        s.wanted = Some(Wanted::MaCode(MaCodeShow { server: "Studio".into(), code: "482917".into(), seconds_left: Some(60) }));
        s.ma.code = Some(("482917".into(), Some(60)));
    });
    let mut h = Harness::dialog(Dialog::MaCode(Default::default()), port);
    assert!(h.shows("Studio asked to pair with this PC. Type the code where it asks for it."));
    assert!(!h.shows("Start setup") && !h.has("Cancel"));
    h.click("Close");
    assert!(!h.open() && h.port.music_assistant().code.is_some());
    assert_eq!(h.acts(), [Act::CloseMaCode]);
}

#[test]
fn a_small_pairing_window_opens_with_the_code_in_reach() {
    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk {
        id: "den".into(), name: "Den TV".into(), stage: CodeStage::Showing, seconds_left: Some(60),
    })));
    let mut h = Harness::with(Dialog::Code(CodeDialog::new("den")), port, Vec2::new(360.0, 300.0), 2.0);
    let focus = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id)).unwrap();
    assert!(focus.rect.top() >= 0.0 && focus.rect.bottom() < 228.0);
    h.run(vec![Event::Text("1234".into())]);
    assert!(matches!(h.acts().as_slice(), [Act::SubmitCode { code, .. }] if code == "1234"));

    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::MaCode(MaCodeShow { server: "Home server".into(), code: "928341".into(), seconds_left: None })));
    let h = Harness::with(Dialog::MaCode(Default::default()), port, Vec2::new(360.0, 300.0), 2.0);
    let button = h.find("Copy code").unwrap();
    assert!(button.height() > 10.0 && button.bottom() < 228.0);
}

#[test]
fn the_default_preview_draws_a_clear_gap_between_the_pairing_code_groups() {
    let port = ScriptedSettings::new();
    port.set(|s| s.wanted = Some(Wanted::MaCode(MaCodeShow {
        server: "Home server".into(), code: "482917".into(), seconds_left: Some(102),
    })));
    let h = Harness::with(Dialog::MaCode(Default::default()), port, Vec2::new(360.0, 300.0), 2.0);
    let Some(code) = h.texts.iter().find(|t| t.text.split_whitespace().collect::<String>() == "482917") else {
        let left = h.find("482").expect("the first three digits");
        let right = h.find("917").expect("the last three digits");
        assert!(left.right() < right.left() && left.y_range().contains(right.center().y));
        return;
    };
    let row = &code.galley.rows[0];
    // A fallback box contributes a textured quad between 2 and 9. A real
    // space (or an equivalent layout gap) has no painted area there.
    let left = row.glyphs.iter().find(|g| g.chr == '2').unwrap();
    let right = row.glyphs.iter().find(|g| g.chr == '9').unwrap();
    let middle = (left.pos.x + left.advance_width + right.pos.x) / 2.0;
    let mesh = &row.visuals.mesh;
    let ink = mesh.indices.chunks_exact(3).any(|tri| {
        let mut xs = tri.iter().map(|&i| mesh.vertices[i as usize].pos.x);
        xs.clone().any(|x| x < middle) && xs.any(|x| x > middle)
    });
    assert!(!ink, "the default preview paints a glyph between the two digit groups");
}

/// The rule: wherever the Music Assistant code is drawn (its window, wide
/// and narrow, and its page), the two groups of digits stand on one line
/// with room between them and no character there, and no space drawn there
/// is one that none of the app's fonts has (it would show as a box).
#[test]
fn the_pairing_code_is_grouped_by_room_wherever_it_is_drawn() {
    let grouped = |texts: &[(String, Rect)], boxes: Vec<char>, what: &str| {
        let find = |s: &str| texts.iter().find(|(t, _)| t == s).unwrap_or_else(|| panic!("{what}: no {s:?}")).1;
        let (left, right) = (find("482"), find("917"));
        assert_eq!(left.y_range(), right.y_range(), "{what}: the groups aren’t on one line");
        let gap = right.left() - left.right();
        assert!(gap >= 4.0 && gap < left.width(), "{what}: {gap} points between the groups");
        assert!(!texts.iter().any(|(t, _)| t.split_whitespace().collect::<String>() == "482917"), "{what}: a character separates the groups");
        // Spaces only: the arrows on the page come from Windows' symbol
        // font, which the fonts of a test don't have.
        let spaces: Vec<_> = boxes.iter().filter(|c| c.is_whitespace()).map(|c| format!("U+{:04X}", *c as u32)).collect();
        assert!(spaces.is_empty(), "{what}: no font has the spaces {spaces:?}");
    };
    for (size, scale) in [(Vec2::new(360.0, 300.0), 2.0), (Vec2::new(360.0, 300.0), 1.0), (Vec2::new(520.0, 300.0), 1.0), (Vec2::new(840.0, 400.0), 1.0), (Vec2::new(840.0, 400.0), 1.25)] {
        let port = ScriptedSettings::new();
        port.set(|s| s.wanted = Some(Wanted::MaCode(MaCodeShow { server: "Home server".into(), code: "482917".into(), seconds_left: Some(102) })));
        let h = Harness::with(Dialog::MaCode(Default::default()), port, size, scale);
        let texts: Vec<_> = h.texts.iter().map(|t| (t.text.clone(), Rect::from_min_size(t.pos, t.galley.size()))).collect();
        let boxes = h.texts.iter().flat_map(|t| preview::boxed(&h.ctx, &t.galley)).collect();
        grouped(&texts, boxes, &format!("the window at {size:?}, scale {scale}"));
    }
    for (width, scale) in [(crate::surface::panel::WIDTH, 1.0), (crate::surface::panel::WIDTH, 2.0), (320.0, 1.0)] {
        let (texts, boxes) = super::views::tests::music_assistant_code_page(width, scale);
        grouped(&texts, boxes, &format!("the page at {width}, scale {scale}"));
    }
    // A code of another length stays whole.
    assert_eq!(super::common::code_groups("482917"), ["482", "917"]);
    assert_eq!(super::common::code_groups("4829"), ["4829"]);
}

#[test]
fn the_compact_public_issue_action_shows_the_included_device_details() {
    let h = Harness::with(Dialog::Report(Default::default()), ScriptedSettings::new(), Vec2::new(360.0, 300.0), 1.0);
    if ReportParts::default().speakers && h.find("Open a public GitHub issue").is_some_and(|r| r.height() > 8.0) {
        let disclosed = h.texts.iter().any(|t| t.text.to_ascii_lowercase().contains("address")
            && t.text.to_ascii_lowercase().contains("id") && t.rect.height() >= t.galley.size().y - 1.0);
        assert!(disclosed, "the public issue action is visible while included addresses and device IDs are below the fold");
    }
}

/// The rule: whenever the report window offers the public issue, which
/// details about devices the report includes is in view as the window
/// opens: the option itself where the window has room for it, else a line
/// over the buttons. A report without those details says nothing, and a
/// window with room for the option looks as it did.
#[test]
fn the_report_keeps_the_included_device_details_in_view_over_its_buttons() {
    let option = "Speaker names, kinds, addresses and device IDs";
    let line = "The report includes speaker names, kinds, addresses and device IDs.";
    let actions = ["Copy report", "Save as a file…", "Open a public GitHub issue", "Cancel"];
    for (size, scale, small) in [
        (Vec2::new(360.0, 300.0), 1.0, Some(true)), (Vec2::new(360.0, 300.0), 2.0, Some(true)), (Vec2::new(520.0, 300.0), 1.0, Some(true)),
        (Vec2::new(840.0, 300.0), 1.0, None), (Vec2::new(840.0, 300.0), 2.0, None), (Vec2::new(840.0, 360.0), 1.0, None),
        (Vec2::new(360.0, 700.0), 1.0, Some(false)), (Vec2::new(840.0, 560.0), 1.0, Some(false)), (Vec2::new(840.0, 560.0), 2.0, Some(false)),
    ] {
        let what = format!("{size:?} at {scale}");
        let whole = |t: &Text| t.rect.height() >= t.galley.size().y - 1.0 && t.rect.width() >= t.galley.size().x - 1.0
            && t.rect.left() >= 0.0 && t.rect.right() <= size.x && t.rect.bottom() <= size.y;
        let h = Harness::with(Dialog::Report(Default::default()), ScriptedSettings::new(), size, scale);
        // Every action is in view, and the highest of them is where the buttons start.
        let buttons = actions.map(|label| h.texts.iter().find(|t| t.text == label && whole(t)).unwrap_or_else(|| panic!("{what}: {label} isn’t in view")).rect.top())
            .into_iter().fold(f32::INFINITY, f32::min);
        let option_in_view = h.texts.iter().any(|t| t.text == option && whole(t) && t.rect.bottom() <= buttons - 20.0);
        let said = h.texts.iter().find(|t| t.text == line);
        assert!(option_in_view || said.is_some(), "{what}: the public issue is offered while the included device details are out of view");
        if let Some(said) = said {
            assert!(whole(said) && said.rect.bottom() <= buttons, "{what}: the line at {:?}, the buttons from {buttons}", said.rect);
        }
        if let Some(small) = small {
            assert_eq!(said.is_some(), small, "{what}");
        }
        assert_clean(&h.texts, size.x, &what);
        // Without those details in the report, nothing says they are in it.
        let mut without = ReportDialog::default();
        without.parts = Some(ReportParts { speakers: false, ..ReportParts::default() });
        let h = Harness::with(Dialog::Report(without), ScriptedSettings::new(), size, scale);
        assert!(!h.has(line), "{what}: said without the details");
        for label in actions {
            assert!(h.texts.iter().any(|t| t.text == label && whole(t)), "{what}: {label} isn’t in view");
        }
    }
}

#[test]
fn a_report_on_a_small_screen_keeps_all_four_actions_in_view() {
    for width in [360.0, 520.0, 840.0] {
        let h = Harness::with(Dialog::Report(Default::default()), ScriptedSettings::new(), Vec2::new(width, 300.0), 2.0);
        for label in ["Copy report", "Save as a file…", "Open a public GitHub issue", "Cancel"] {
            let t = h.texts.iter().find(|t| t.text == label).unwrap_or_else(|| panic!("{label} is outside the {width}-point report"));
            assert!(t.rect.is_positive() && t.rect.size().min_elem() > 5.0 &&
                t.pos.x >= 0.0 && t.pos.x + t.galley.size().x <= width && t.pos.y + t.galley.size().y <= 300.0, "{width} {label} {:?}", t.rect);
        }
    }
}

#[test]
fn forgetting_a_saved_credential_keeps_the_tuning_and_the_other_credential() {
    let (app, port, _) = real();
    let id = with_speaker(&app);
    app.set_airplay_password(&id, "pw");
    let sealed = crate::secret_store::LockedNode {
        pointer: Some(crate::secret_store::pointer(&["airplay_pairings".into(), id.clone()])), sealed: serde_json::Value::Null,
    };
    app.user_config.lock().unwrap().locked_secrets.push(sealed);
    port.act(Act::Tone(id.clone(), ToneAct::Bass(-2.0)));
    port.act(Act::VolumeLimit(id.clone(), 62));
    let before = app.speaker_settings(&id);
    let page = port.speaker(&id).unwrap();
    assert!(page.saved_password && page.saved_pairing);
    port.act(Act::ForgetPassword(id.clone()));
    let page = port.speaker(&id).unwrap();
    assert!(!page.saved_password && page.saved_pairing);
    app.set_airplay_password(&id, "another");
    port.act(Act::ForgetPairing(id.clone()));
    let page = port.speaker(&id).unwrap();
    assert!(page.saved_password && !page.saved_pairing);
    assert_eq!(app.speaker_settings(&id), before);
}

#[test]
fn the_native_save_dialog_owns_the_report_until_it_finishes() {
    let port = ScriptedSettings::new();
    let (send, pending) = crossbeam_channel::bounded(1);
    port.set(|s| s.pending_save = Some(pending));
    let mut h = Harness::dialog(Dialog::Report(Default::default()), port);
    h.click("Save as a file…");
    h.click("Copy report");
    h.click("Open a public GitHub issue");
    h.click("Cancel");
    assert!(h.open() && h.clipboard.is_empty());
    send.send(ReportSave::Cancelled).unwrap();
    h.settle();
    assert!(!h.shows("Saved as") && !h.shows("Couldn’t save"));
    h.click("Copy report");
    assert!(!h.clipboard.is_empty());
}

fn key_down(key: egui::Key) -> Event {
    Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }
}

#[test]
fn field_rule_each_dialog_shows_keyboard_focus_after_pointer_input() {
    super::views::tests::keyboard_focus_in_every_view();
    for (dialog, set) in every_dialog() {
        let port = ScriptedSettings::new();
        port.set(set);
        let mut h = Harness::dialog(dialog, port);
        crate::ui::look::set_focus_visible(&h.ctx, false);
        h.run(vec![key_down(egui::Key::Tab)]);
        assert!(crate::ui::look::focus_visible(&h.ctx), "Tab left the focus ring hidden in {:?}", h.dialog);
    }
}

#[test]
fn field_rule_escape_closes_at_once_and_asks_only_before_losing_a_report() {
    for native_close in [false, true] {
        for (dialog, set) in every_dialog() {
            let port = ScriptedSettings::new();
            port.set(set);
            let mut h = Harness::dialog(dialog, port);
            if matches!(h.dialog, Some(Dialog::MaCode(_))) { continue; }
            if matches!(h.dialog, Some(Dialog::Report(_))) {
                let label = h.find("What happened?").unwrap();
                h.click_at(label.left_bottom() + egui::vec2(20.0, 18.0));
                h.type_text("draft report");
                assert!(h.shows("draft report"));
            } else {
                // A code, a password or a token is typed again in seconds:
                // one Escape (or the window's ×) leaves, focus in the field or not.
                h.type_text("12");
                if native_close {
                    assert!(h.dialog.as_mut().unwrap().request_close(h.port.as_ref()));
                } else {
                    h.run(vec![key_down(egui::Key::Escape)]);
                    h.settle();
                    assert!(!h.open(), "one Escape closes the dialog");
                }
                assert!(!h.has("Discard what you typed?"));
                continue;
            }
            let ask = |h: &mut Harness| {
                if native_close {
                    assert!(!h.dialog.as_mut().unwrap().request_close(h.port.as_ref()));
                } else {
                    h.run(vec![key_down(egui::Key::Escape)]);
                }
                h.settle();
            };
            ask(&mut h);
            assert!(h.open() && h.has("Discard what you typed?"), "draft has a discard choice");
            h.run(vec![key_down(egui::Key::Escape)]);
            h.settle();
            assert!(h.open() && !h.has("Discard what you typed?"));
            assert!(h.acts().is_empty());
            ask(&mut h);
            h.click("Discard");
            assert!(!h.open());
        }
    }
}

#[test]
fn field_rule_credentials_only_describe_what_the_app_knows() {
    let pw = Harness::dialog(Dialog::Password(PasswordDialog::change("den", "Den")), ScriptedSettings::new());
    assert!(pw.has("The app saves it on this PC for next time."), "the note says what the app does; nothing is saved yet");
    for stage in [CodeStage::Showing, CodeStage::Starting, CodeStage::Checking, CodeStage::Wrong, CodeStage::TimedOut, CodeStage::NoAnswer] {
        let port = ScriptedSettings::new();
        port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den".into(), stage, seconds_left: None })));
        let h = Harness::dialog(Dialog::Code(CodeDialog::new("den")), port);
        assert_eq!(h.shows("The pairing is remembered"), stage != CodeStage::Checking);
        assert_eq!(h.has("Stop connecting"), stage == CodeStage::Checking);
        assert_eq!(h.has("If you stop connecting now, the speaker may still pair with this PC."), stage == CodeStage::Checking);
    }
}

#[test]
fn enter_pressed_after_the_last_digit_does_not_stop_the_pairing() {
    for stage in [CodeStage::Starting, CodeStage::Checking] {
        let port = ScriptedSettings::new();
        port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den".into(), stage, seconds_left: None })));
        let mut h = Harness::dialog(Dialog::Code(CodeDialog::new("den")), port);
        h.run(vec![key_down(egui::Key::Enter)]);
        h.settle();
        assert!(h.open(), "Enter leaves the pairing going");
        assert!(!h.acts().iter().any(|a| matches!(a, Act::CancelPairing(_))));
        h.run(vec![key_down(egui::Key::Escape)]);
        h.settle();
        assert!(!h.open(), "Escape stops it");
        assert!(h.acts().iter().any(|a| matches!(a, Act::CancelPairing(_))));
    }
}

#[test]
fn every_sendspin_prompt_names_its_code_source_and_keeps_both_inputs() {
    use crate::sendspin_app::PairPromptKind::*;
    for (kind, instruction) in [
        (LiveCode, "Desk is showing or saying a code. Type it here."),
        (StaticCodeOrToken, "Look for the pairing code on Desk or its leaflet. Type it here."),
        (TokenOnly, "Paste Desk’s pairing token here. It starts with SP:"),
    ] {
        let port = ScriptedSettings::new();
        port.set(|s| s.wanted = Some(Wanted::SendspinCode(SendspinAsk {
            id: "desk".into(), name: "Desk".into(), kind, seconds_left: None,
            identity_changed: false, lost: false, wrong: false,
        })));
        let mut h = Harness::dialog(Dialog::Sendspin(SendspinDialog::new("desk")), port);
        assert!(h.has(instruction));
        if kind != TokenOnly {
            h.type_text("123");
            h.click("No code? Paste its pairing token (starts with SP:)");
            h.type_text("SP:abc");
            h.click("Type a code instead");
            assert!(h.has("123"));
        }
    }
}

#[test]
fn enter_uses_the_focused_footer_button_before_the_default() {
    for (dialog, set) in every_dialog() {
        let port = ScriptedSettings::new();
        port.set(set);
        let mut h = Harness::dialog(dialog, port);
        // Each dialog has a safe way out. Tab until its painted button has focus.
        let label = if matches!(h.dialog, Some(Dialog::MaCode(_))) { "Close" } else { "Cancel" };
        if matches!(h.dialog, Some(Dialog::Password(_) | Dialog::Sendspin(_))) { h.type_text("example"); }
        let button = h.find(label).unwrap();
        let mut reached = false;
        for _ in 0..24 {
            h.run(vec![key_down(egui::Key::Tab)]);
            if h.focused_rect().is_some_and(|r| r.contains(button.center())) {
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab reaches {label} in {:?}", h.dialog);
        h.settle();
        assert!(h.focus_rings.iter().any(|r| r.contains(button.center())), "{label} has a painted focus ring");
        h.run(vec![key_down(egui::Key::Enter)]);
        h.settle();
        assert!(!h.open(), "Enter on {label} requested dismissal");
        assert!(!h.acts().iter().any(|a| matches!(a, Act::SubmitPassword { .. } | Act::SubmitSendspin { .. } | Act::SubmitCode { .. })));
        assert!(h.clipboard.is_empty());
    }
}
