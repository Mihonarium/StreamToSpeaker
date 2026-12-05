//! Headless layout tests for the shared parts of the windows: each part is
//! laid out at the narrowest width it is used at, at 100 %, 200 % and 225 %, with
//! words a third longer than the English and with a long Chinese name, and
//! the emitted shapes are inspected: no two pieces of text overlap, no text
//! runs past the part's width or out of its button, and no text is squeezed
//! into a column of single words. The delay control is also checked to keep
//! its size while it is used, and to report what a click or typing does.

use egui::{Color32, Event, Pos2, Rect, Shape, Vec2};
use stream_to_speaker::ui::button::Button;
use stream_to_speaker::ui::card::SettingRow;
use stream_to_speaker::ui::delay::{DelayAction, DelayControl, DelayFigure, DelayLine, DelayNote, DelayState, DelayView, Limits, Reconnect};
use stream_to_speaker::ui::icon::Icon;
use stream_to_speaker::ui::inputs::{DropDown, Switch};
use stream_to_speaker::ui::menu::MenuItem;
use stream_to_speaker::ui::notice::{info_bar, BarKind, InfoBar};
use stream_to_speaker::ui::preview;
use stream_to_speaker::ui::row::{PlaceRow, Problem, RowAction, RowStyle, Status};
use stream_to_speaker::ui::text::Tone;
use stream_to_speaker::ui::theme::{Mode, Theme};

/// The width inside the 360-point panel's top (16 points each side), a
/// row's width in its list, and the delay control's width on a speaker's
/// page: the narrowest each part is used at. The full delay control is
/// also checked at the panel's width, in case the panel shows it in full.
const PANEL_TOP: f32 = 326.0;
const PANEL_ROW: f32 = 342.0;
const SPEAKER_PAGE_DELAY: f32 = 470.0;
/// Settings at its smallest (640 points, the navigation as icons).
const SETTINGS_CONTENT: f32 = 550.0;
const SCALES: [f32; 3] = [1.0, 2.0, 2.25];

const CHINESE: &str = "客厅里的索诺斯音箱和餐厅的音箱";
const LONG_NAME: &str = "Living Room + Dining Room + Kitchen";

/// `s` a third longer: the first word stretched, as translations stretch.
fn longer(s: &str) -> String {
    let extra = s.chars().count().div_ceil(3);
    match s.split_once(' ') {
        Some((first, rest)) => format!("{first}{} {rest}", "x".repeat(extra)),
        None => format!("{s}{}", "x".repeat(extra)),
    }
}

struct Text {
    text: String,
    rect: Rect,
    words_per_row: Vec<usize>,
    elided: bool,
    /// Each row where it is drawn: a link can follow a paragraph's last,
    /// shorter row.
    row_rects: Vec<Rect>,
}

struct Drawn {
    texts: Vec<Text>,
    fills: Vec<(Rect, Color32)>,
    used: Rect,
}

fn fonts() -> egui::FontDefinitions {
    stream_to_speaker::fonts::definitions(&[], &mut |_| None).0
}

/// Lay out `add` in a column `width` points wide, at `scale`, over a few
/// passes (fonts settle on the first), with `events` in the last pass.
fn draw_with(width: f32, scale: f32, passes: &mut dyn FnMut(usize) -> Vec<Event>, add: &mut dyn FnMut(&mut egui::Ui)) -> Drawn {
    let ctx = preview::context(fonts(), Mode::Light);
    // The 225% case uses Windows text size on a 100% display.
    let native = if scale == 2.25 {
        ctx.set_zoom_factor(scale);
        1.0
    } else {
        scale
    };
    let mut out = None;
    let mut used = Rect::NOTHING;
    for pass in 0..4 {
        let mut input = preview::input(Vec2::new(width + 40.0, 1400.0), native, pass as f64 * 0.1);
        input.events = passes(pass);
        out = Some(ctx.run(input, |ctx| {
            assert_eq!(ctx.pixels_per_point(), scale);
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(width);
                used = ui.scope(|ui| add(ui)).response.rect;
            });
        }));
    }
    let out = out.unwrap();
    let mut d = Drawn { texts: vec![], fills: vec![], used };
    for cs in &out.shapes {
        collect(&cs.shape, &mut d);
    }
    d
}

fn draw(width: f32, scale: f32, mut add: impl FnMut(&mut egui::Ui)) -> Drawn {
    draw_with(width, scale, &mut |_| vec![], &mut add)
}

fn collect(shape: &Shape, d: &mut Drawn) {
    match shape {
        Shape::Vec(v) => v.iter().for_each(|s| collect(s, d)),
        Shape::Text(t) if !t.galley.text().trim().is_empty() => {
            let words_per_row = t
                .galley
                .rows
                .iter()
                .map(|r| r.glyphs.iter().map(|g| g.chr).collect::<String>().split_whitespace().count())
                .collect();
            d.texts.push(Text {
                text: t.galley.text().to_string(),
                elided: t.galley.elided,
                rect: t.galley.rect.translate(t.pos.to_vec2()),
                words_per_row,
                row_rects: t.galley.rows.iter().map(|r| r.rect.translate(t.pos.to_vec2())).collect(),
            });
        }
        Shape::Rect(r) if r.fill != Color32::TRANSPARENT => d.fills.push((r.rect, r.fill)),
        _ => {}
    }
}

/// The checks every part must pass.
fn assert_clean(d: &Drawn, what: &str) {
    let left = d.used.left();
    let right = left + (d.used.width());
    for (i, a) in d.texts.iter().enumerate() {
        assert!(a.rect.left() >= left - 0.5 && a.rect.right() <= right + 0.5, "{what}: {:?} runs past the part ({:?})", a.text, d.used);
        for b in &d.texts[i + 1..] {
            let x = a.rect.intersect(b.rect);
            let rows_meet = a.row_rects.iter().any(|ra| {
                b.row_rects.iter().any(|rb| {
                    let o = ra.intersect(*rb);
                    o.width() > 1.0 && o.height() > 1.0
                })
            });
            assert!(
                !(rows_meet && x.width() > 1.0 && x.height() > 1.0),
                "{what}: {:?} at {:?} overlaps {:?} at {:?}",
                a.text,
                a.rect,
                b.text,
                b.rect
            );
        }
        let words = a.text.split_whitespace().count();
        let rows = a.words_per_row.len();
        assert!(
            !(rows >= 3 && words >= 3 && a.words_per_row.iter().all(|w| *w <= 1)),
            "{what}: {:?} is squeezed into a column of single words",
            a.text
        );
    }
}

/// Text inside a control's fill must stay inside it.
fn assert_text_inside_controls(d: &Drawn, control: Color32, what: &str) {
    for (rect, fill) in &d.fills {
        if *fill != control {
            continue;
        }
        for t in &d.texts {
            if rect.contains(t.rect.center()) {
                assert!(rect.expand(0.5).contains_rect(t.rect), "{what}: {:?} ({:?}) spills out of its button {:?}", t.text, t.rect, rect);
            }
        }
    }
}

fn view<'a>(speaker: &'a str, change: i32, note: Option<DelayNote>) -> DelayView<'a> {
    DelayView {
        speaker,
        delay: DelayFigure::about((200 + change).max(0) as u32),
        change_ms: change,
        limits: Limits { max_removed_ms: 200, max_added_ms: 1000 },
        small_step_ms: 25,
        large_step_ms: 100,
        note,
        fixed_with_short_ms: None,
        other_amount_link: false,
        reconnecting: None,
    }
}

fn every_note() -> Vec<DelayNote> {
    vec![
        DelayNote::NotAccepted { asked_ms: -300, now_ms: -200 },
        DelayNote::DroppedOut { had_ms: -200, now_ms: -150 },
        DelayNote::SteadyOffer { steady_ms: 2000, short_ms: 300 },
        DelayNote::MostRemoved,
        DelayNote::MostAdded,
        DelayNote::SteadyMostRemoved,
        DelayNote::AsLittleAsItCan,
        DelayNote::Removing { to_go_ms: 1000 },
        DelayNote::WillReconnect,
        DelayNote::Reconnecting,
        DelayNote::ChoiceSwitched { to_short: true, now_ms: -100, other_ms: -300 },
        DelayNote::DropoutsAdd { times: 12, minutes: 10 },
        DelayNote::DropoutsSteady { times: 12, minutes: 10 },
        DelayNote::Newcomer,
    ]
}

#[test]
fn the_delay_control_fits_the_speakers_page_and_the_panel_in_every_state() {
    let control = Theme::new(Mode::Light).c.control;
    for (scale, width) in SCALES.into_iter().flat_map(|s| [(s, PANEL_TOP), (s, SPEAKER_PAGE_DELAY)]) {
        for speaker in ["Kitchen", LONG_NAME, CHINESE] {
            for note in every_note().into_iter().map(Some).chain([None]) {
                for change in [-200, -50, 0, 1000] {
                    let v = view(speaker, change, note.clone());
                    let v = DelayView { other_amount_link: width > PANEL_TOP, ..v };
                    let d = draw(width, scale, |ui| {
                        let _ = DelayControl::new(&v, &mut DelayState::default()).show(ui);
                    });
                    let what = format!("{speaker} {note:?} {change} at {scale}, {width} wide");
                    assert_clean(&d, &what);
                    assert_text_inside_controls(&d, control, &what);
                }
            }
            // Large delay steps, and the field for any amount.
            let big = DelayView { small_step_ms: 500, large_step_ms: 1000, ..view(speaker, -150, None) };
            let d = draw(width, scale, |ui| {
                let _ = DelayControl::new(&big, &mut DelayState::default()).show(ui);
            });
            assert_text_inside_controls(&d, control, "large steps");
            for (digits, add) in [("", false), ("9999", false), ("9999", true), ("40", true)] {
                let v = view(speaker, -150, None);
                let d = draw(width, scale, |ui| {
                    let _ = DelayControl::new(&v, &mut DelayState::with_amount(digits, add)).show(ui);
                });
                assert_clean(&d, &format!("{speaker} amount {digits:?} at {scale}"));
            }
            let fixed = DelayView { fixed_with_short_ms: Some(300), ..view(speaker, 0, None) };
            let d = draw(width, scale, |ui| {
                let _ = DelayControl::new(&fixed, &mut DelayState::default()).show(ui);
            });
            assert_clean(&d, &format!("{speaker} fixed at {scale}"));
        }
    }
}

fn bottom_of(v: &DelayView, state: &mut DelayState) -> f32 {
    let d = draw(PANEL_TOP, 1.0, |ui| {
        let _ = DelayControl::new(v, &mut state.clone()).show(ui);
    });
    d.used.bottom()
}

#[test]
fn the_field_for_any_amount_takes_the_room_of_the_four_buttons() {
    // The line under the buttons stays where it is when the field opens, so
    // the person's next click lands where they expect.
    let v = view("Kitchen", -50, Some(DelayNote::Removing { to_go_ms: 25 }));
    let buttons = bottom_of(&v, &mut DelayState::default());
    let field = bottom_of(&view("Kitchen", -50, None), &mut DelayState::with_amount("150", false));
    assert!((buttons - field).abs() < 0.5, "buttons end at {buttons}, the field at {field}");
}

#[test]
fn the_head_line_keeps_its_height_whatever_it_says() {
    let mut tops = vec![];
    for change in [0, -50, -200, 1000] {
        let v = view(LONG_NAME, change, None);
        let d = draw(PANEL_TOP, 1.0, |ui| {
            let _ = DelayControl::new(&v, &mut DelayState::default()).show(ui);
        });
        let first_button = d.texts.iter().find(|t| t.text.starts_with("Remove")).expect("a Remove button").rect.top();
        tops.push(first_button);
    }
    assert!(tops.windows(2).all(|w| (w[0] - w[1]).abs() < 0.5), "the buttons moved: {tops:?}");
}

/// Run the control over several frames with the pointer at the centre of
/// the text `target`, pressing on the last frames; returns what it reported.
fn click(v: &DelayView, state: &mut DelayState, target: &str) -> Option<DelayAction> {
    let d = draw(PANEL_TOP, 1.0, |ui| {
        let _ = DelayControl::new(v, &mut state.clone()).show(ui);
    });
    let at = d.texts.iter().find(|t| t.text == target).unwrap_or_else(|| panic!("no {target:?}")).rect.center();
    let ctx = preview::context(fonts(), Mode::Light);
    let mut got = None;
    let frames: Vec<Vec<Event>> = vec![
        vec![],
        vec![Event::PointerMoved(at)],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
        vec![],
    ];
    for (i, events) in frames.into_iter().enumerate() {
        let mut input = preview::input(Vec2::new(PANEL_TOP + 40.0, 1400.0), 1.0, i as f64 * 0.1);
        input.events = events;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(PANEL_TOP);
                if let Some(a) = DelayControl::new(v, state).show(ui) {
                    got = Some(a);
                }
            });
        });
    }
    got
}

#[test]
fn the_buttons_report_what_they_say_cut_to_the_limit() {
    let v = view("Kitchen", -50, None);
    assert_eq!(click(&v, &mut DelayState::default(), "Remove 25 ms"), Some(DelayAction::Remove(25)));
    assert_eq!(click(&v, &mut DelayState::default(), "Add 100 ms"), Some(DelayAction::Add(100)));
    // At 150 ms removed, Remove 100 ms stops at the limit of 200.
    let near = view("Kitchen", -150, None);
    assert_eq!(click(&near, &mut DelayState::default(), "Remove 100 ms"), Some(DelayAction::Remove(50)));
    // At the limit the column is greyed: nothing happens.
    let at = view("Kitchen", -200, None);
    assert_eq!(click(&at, &mut DelayState::default(), "Remove 25 ms"), None);
}

#[test]
fn clicking_the_delay_opens_the_field_and_its_buttons_repeat_the_number() {
    let v = view("Kitchen", -50, None);
    let mut state = DelayState::default();
    assert_eq!(click(&v, &mut state, "about 0.15 s"), None);
    assert!(state.amount_is_open());
    let mut typed = DelayState::with_amount("40", true);
    assert_eq!(click(&v, &mut typed, "Add 40 ms"), Some(DelayAction::Add(40)));
    assert!(!typed.amount_is_open(), "choosing closes the field");
    let mut closing = DelayState::with_amount("150", false);
    assert_eq!(click(&v, &mut closing, "Amount"), None, "a click on the field's own label changes nothing");
    assert!(closing.amount_is_open());
}

#[test]
fn the_line_under_the_buttons_keeps_its_room_while_the_pointer_is_on_the_control() {
    // A press shows "Removing… 25 ms to go"; when it ends the line goes. If
    // the pointer is still on the buttons, the room stays, so nothing below
    // jumps up between two presses.
    let ctx = preview::context(fonts(), Mode::Light);
    let mut state = DelayState::default();
    let with = view("Kitchen", -25, Some(DelayNote::Removing { to_go_ms: 25 }));
    let without = view("Kitchen", -25, None);
    let on_buttons = Pos2::new(20.0 + 60.0, 20.0 + 40.0);
    let mut bottoms = vec![];
    for (i, (v, pointer)) in [(&with, Some(on_buttons)), (&with, Some(on_buttons)), (&without, Some(on_buttons)), (&without, None), (&without, None)]
        .into_iter()
        .enumerate()
    {
        let mut input = preview::input(Vec2::new(PANEL_TOP + 40.0, 600.0), 1.0, i as f64 * 0.1);
        input.events = match pointer {
            Some(p) => vec![Event::PointerMoved(p)],
            None => vec![Event::PointerGone],
        };
        let mut bottom = 0.0;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(PANEL_TOP);
                let _ = DelayControl::new(v, &mut state).show(ui);
                bottom = ui.cursor().min.y;
            });
        });
        bottoms.push(bottom);
    }
    assert!(bottoms[2] >= bottoms[1] - 0.5, "the room went while the pointer was on the control: {bottoms:?}");
    assert!(bottoms[4] < bottoms[1] - 5.0, "the room is given back once the pointer leaves: {bottoms:?}");
}

#[test]
fn the_panels_delay_line_fits_closed_and_open_in_every_state() {
    let control = Theme::new(Mode::Light).c.control;
    for scale in SCALES {
        for speaker in ["Kitchen", LONG_NAME, CHINESE] {
            for note in every_note().into_iter().map(Some).chain([None]) {
                for change in [-200, -50, 0, 1000] {
                    for open in [false, true] {
                        let v = view(speaker, change, note.clone());
                        let reconnecting = DelayView { reconnecting: Some(Reconnect::BackToOwn), ..v.clone() };
                        for v in [v, reconnecting] {
                            let d = draw(PANEL_TOP, scale, |ui| {
                                let mut state = if open { DelayState::opened() } else { DelayState::default() };
                                let _ = DelayLine::new(&v, &mut state).show(ui);
                            });
                            let what = format!("line {speaker} {note:?} {change} open={open} at {scale}");
                            assert_clean(&d, &what);
                            assert_text_inside_controls(&d, control, &what);
                            if !open {
                                assert!((d.used.height() - 32.0).abs() < 0.5, "{what}: the closed line is {} tall", d.used.height());
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Run a delay line over several frames and click the text `target`.
fn click_line(v: &DelayView, state: &mut DelayState, target: &str) -> Option<DelayAction> {
    let d = draw(PANEL_TOP, 1.0, |ui| {
        let _ = DelayLine::new(v, &mut state.clone()).show(ui);
    });
    let found = d.texts.iter().find(|t| t.text == target || t.text.ends_with(target)).unwrap_or_else(|| panic!("no {target:?}"));
    // For a link at the end of a line, aim at the link's own words.
    let at = if found.text == target { found.rect.center() } else { Pos2::new(found.rect.right() - 10.0, found.rect.center().y) };
    let ctx = preview::context(fonts(), Mode::Light);
    let mut got = None;
    let frames: Vec<Vec<Event>> = vec![
        vec![],
        vec![Event::PointerMoved(at)],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
    ];
    for (i, events) in frames.into_iter().enumerate() {
        let mut input = preview::input(Vec2::new(PANEL_TOP + 40.0, 800.0), 1.0, i as f64 * 0.1);
        input.events = events;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(PANEL_TOP);
                if let Some(a) = DelayLine::new(v, state).show(ui) {
                    got = Some(a);
                }
            });
        });
    }
    got
}

#[test]
fn the_delay_line_opens_and_its_buttons_and_reset_report_what_they_say() {
    let v = view("Kitchen", -50, None);
    let mut state = DelayState::default();
    assert_eq!(click_line(&v, &mut state, "about 0.15 s"), None);
    assert!(state.is_open(), "a click on the line opens it");
    assert_eq!(click_line(&v, &mut state, "Remove 25 ms"), Some(DelayAction::Remove(25)));
    assert_eq!(click_line(&v, &mut state, "Reset"), Some(DelayAction::BackToOwn));
    let near = view("Kitchen", -150, None);
    assert_eq!(click_line(&near, &mut DelayState::opened(), "Remove 100 ms"), Some(DelayAction::Remove(50)));
    let mut open = DelayState::opened();
    assert_eq!(click_line(&v, &mut open, "about 0.15 s"), None);
    assert!(!open.is_open(), "a second click closes it");
}

#[test]
fn the_arrow_keys_work_on_the_closed_delay_line() {
    // Tab to the line, then ← and Shift+→, without opening it.
    let v = view("Kitchen", -50, None);
    let ctx = preview::context(fonts(), Mode::Light);
    let mut state = DelayState::default();
    let key = |key, shift| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers { shift, ..Default::default() } };
    let mut got = vec![];
    for (i, events) in [vec![], vec![key(egui::Key::Tab, false)], vec![], vec![key(egui::Key::ArrowLeft, false)], vec![key(egui::Key::ArrowRight, true)]].into_iter().enumerate() {
        let mut input = preview::input(Vec2::new(PANEL_TOP + 40.0, 400.0), 1.0, i as f64 * 0.1);
        input.events = events;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(PANEL_TOP);
                if let Some(a) = DelayLine::new(&v, &mut state).show(ui) {
                    got.push(a);
                }
            });
        });
    }
    assert_eq!(got, [DelayAction::Remove(25), DelayAction::Add(100)]);
    assert!(!state.is_open());
}

#[test]
fn rows_fit_the_panel_with_long_names_statuses_and_problems() {
    let names = [("Kitchen".to_string(), "Not found".to_string()), (LONG_NAME.to_string(), "In use".to_string()), (CHINESE.to_string(), "1 of 2 found".to_string())];
    for scale in SCALES {
        for style in [RowStyle::OneLine, RowStyle::TwoLines] {
            for (name, status) in names.iter().cloned().chain(names.iter().map(|(n, s)| (longer(n), longer(s)))) {
                let error = longer("Couldn't connect — no answer.");
                let statuses = [Status::None, Status::Words(&status), Status::Busy, Status::Warning, Status::Expand { open: false }, Status::Check];
                for st in statuses {
                    for problem in [None, Some(Problem { text: &error, tone: Tone::Red, button: Some("Try again") })] {
                        let row = PlaceRow { status: st, problem, menu: true, current: true, ..PlaceRow::new(Icon::Group, &name, "Sonos group · about 0.2 s delay") };
                        let d = draw(PANEL_ROW, scale, |ui| {
                            let _ = row.show_in(ui, style);
                            let _ = row.show_in(ui, style);
                        });
                        let what = format!("{name} {st:?} {problem:?} {style:?} at {scale}");
                        assert_clean(&d, &what);
                        let min = if style == RowStyle::OneLine { 40.0 } else { 52.0 };
                        assert!(d.used.height() >= 2.0 * min - 0.5, "{what}: {:?}", d.used);
                        // One line means one line: a long name is cut with …
                        // (the tooltip has it all), never wrapped.
                        if style == RowStyle::OneLine {
                            let shown = d.texts.iter().find(|t| name.starts_with(t.text.trim_end_matches('…'))).expect("the name");
                            assert_eq!(shown.words_per_row.len(), 1, "{what}: the name wrapped");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_click_on_a_row_chooses_it() {
    let ctx = preview::context(fonts(), Mode::Light);
    let row = PlaceRow { menu: true, ..PlaceRow::new(Icon::Speaker, "Kitchen", "Sonos · about 0.2 s delay") };
    let at = Pos2::new(20.0 + 150.0, 20.0 + 20.0);
    let mut got = vec![];
    let frames = [
        vec![Event::PointerMoved(at)],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Secondary, pressed: true, modifiers: Default::default() }],
        vec![Event::PointerButton { pos: at, button: egui::PointerButton::Secondary, pressed: false, modifiers: Default::default() }],
    ];
    for (i, events) in frames.into_iter().enumerate() {
        let mut input = preview::input(Vec2::new(PANEL_ROW + 40.0, 300.0), 1.0, i as f64 * 0.1);
        input.events = events;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(20.0)).show(ctx, |ui| {
                ui.set_width(PANEL_ROW);
                if let Some(a) = row.show(ui) {
                    got.push(a);
                }
            });
        });
    }
    assert_eq!(got.first(), Some(&RowAction::Choose));
    assert!(matches!(got.last(), Some(RowAction::Menu(_))), "right-click asks for the menu: {got:?}");
}

#[test]
fn notices_and_bars_wrap_cleanly_in_the_panel_and_in_dialogs() {
    use stream_to_speaker::model::{panel::panel, samples};
    use stream_to_speaker::surface::{grid, panel::{show, PanelUi}};
    let warning = "Pairing with a code is paused because wrong codes were entered too many times.";
    for scale in SCALES {
        // The panel's notice line, each of them, also with words a third
        // longer: its words and its link stay in its part and clear of
        // each other, and of the × after them.
        for sample in ["listening-playing", "listening-playing-unknown", "listening-blocked", "listening-others-blocked", "listening-refused", "listening-allowed", "listening-any", "listening-unknown", "listening-part-unnamed", "listening-unknown-v4", "notice-update", "notice-update-here", "notice-updated", "notice-donation", "notice-not-looking-listed"] {
            let base = panel(&samples::named(sample));
            let words = base.notice.as_ref().unwrap().text.clone();
            for text in [words.clone(), longer(&words)] {
                let mut p = base.clone();
                p.notice.as_mut().unwrap().text = text;
                let mut part = Rect::NOTHING;
                let mut close_left = None;
                let mut d = draw(grid::WIDTH, scale, |ui| {
                    let panel = show(ui, &p, &mut PanelUi::default(), f32::INFINITY);
                    part = panel.parts[3];
                    if let Some(close) = &p.notice.as_ref().unwrap().close {
                        close_left = Some(panel.controls.iter().find(|c| c.command.as_ref() == Some(&close.command)).unwrap().rect.left());
                    }
                });
                d.texts.retain(|t| part.intersects(t.rect));
                assert_eq!(d.texts.len(), 2 + p.notice.as_ref().unwrap().other_links.len(), "{sample}: the words and all links");
                d.used = part;
                assert_clean(&d, sample);
                let end = part.left() + if p.notice.as_ref().unwrap().close.is_some() { grid::END } else { grid::RIGHT };
                for t in &d.texts {
                    let compact = t.text == p.notice.as_ref().unwrap().text
                        && t.rect.left() < part.left() + grid::TEXT - 1.0;
                    let end = if compact { close_left.unwrap() } else { end };
                    assert!(part.contains_rect(t.rect), "{sample}: {:?} runs out of its line", t.text);
                    assert!(t.rect.right() <= end + 0.5, "{sample}: {:?} runs under the ×", t.text);
                }
            }
        }
        for width in [360.0, SETTINGS_CONTENT] {
            for text in [warning.to_string(), longer(warning)] {
                let d = draw(width, scale, |ui| {
                    let b = InfoBar { kind: BarKind::Warning, title: Some("Pairing is paused."), text: &text, action: Some("Allow pairing again") };
                    let _ = info_bar(ui, &b);
                });
                assert_clean(&d, &format!("bar at {width}"));
            }
        }
    }
}

#[test]
fn setting_rows_keep_their_control_and_wrap_their_words() {
    let title = "Remove or add delay from the keyboard, in any app";
    let desc = "Works during full-screen video. Each press shows a small confirmation by the clock.";
    for scale in SCALES {
        for (t, d) in [(title.to_string(), desc.to_string()), (longer(title), longer(desc)), (CHINESE.to_string(), CHINESE.repeat(3))] {
            let drawn = draw(SETTINGS_CONTENT, scale, |ui| {
                let _ = SettingRow::new(&t).icon(Icon::Keyboard).description(&d).show(ui, |ui| Switch::new(true, "shortcuts").show(ui));
                let _ = SettingRow::new(&t)
                    .icon(Icon::List)
                    .description(&d)
                    .show(ui, |ui| DropDown::new("language", "Language", &["Windows default (English)", "English", "Русский"], 0).show(ui));
                let _ = SettingRow::new(&t).description(&d).opens_page().show(ui, |_| ());
                ui.horizontal(|ui| {
                    let _ = Button::primary("Add a speaker by address").icon(Icon::Plus).show(ui);
                    let _ = Button::standard("Search again").icon(Icon::Refresh).show(ui);
                });
            });
            assert_clean(&drawn, &format!("setting rows {t:?} at {scale}"));
        }
    }
}

#[test]
fn menu_items_wrap_long_words() {
    for scale in SCALES {
        let d = draw(250.0 - 8.0, scale, |ui| {
            let _ = MenuItem::new("Quit (sound returns to this PC)").show(ui);
            let _ = MenuItem::new(&longer("Delay: about 0.15 s · 50 ms removed")).submenu(true).show(ui);
            let _ = MenuItem::new(CHINESE).checked(true).show(ui);
        });
        assert_clean(&d, "menu");
    }
}

#[test]
fn unknown_maker_way_rows_fit_on_the_speaker_page() {
    use stream_to_speaker::{model::{samples, view::view}, settings::{port::SpeakerKind, scripted::ScriptedSettings, views::SpeakerOptions}, shell::ViewContent};
    use stream_to_speaker::surface::grid::{LEFT, WIDTH};

    let snap = view(samples::named("airplay-upnp"), None, false, 1);
    let port = std::sync::Arc::new(ScriptedSettings::new());
    port.set(|s| {
        let page = s.pages.iter_mut().find(|p| p.row.id == "kitchen").unwrap();
        page.row.kind = SpeakerKind::Other { maker: None };
    });
    for percent in (100..=300).step_by(25) {
        let mut page = SpeakerOptions::new(port.clone(), "kitchen");
        let drawn = draw(WIDTH - 2.0 * LEFT, percent as f32 / 100.0, |ui| page.show(ui, &snap, &mut |_| ()));
        for (name, delay) in [
            ("UPnP", "about 0.15 s delay"),
            ("AirPlay · Real time", "about 0.3 s delay"),
            ("AirPlay · Buffered", "about 2 s delay · cuts out less"),
        ] {
            let whole = |words: &str| {
                let t = drawn.texts.iter().find(|t| t.text == words).unwrap_or_else(|| panic!("{percent}%: {words}"));
                assert!(!t.elided && t.words_per_row.len() == 1, "{percent}%: {words}");
                assert!(drawn.used.contains_rect(t.rect));
                t.rect
            };
            let (label, value) = (whole(name), whole(delay));
            assert!(label.right() < value.left() && label.y_range().contains(value.center().y));
        }
    }
}

#[test]
fn airplay_and_discovery_pages_fit_at_windows_scales() {
    let fonts = fonts();
    let pages = stream_to_speaker::settings::scenes();
    for page in pages.iter().filter(|s| s.name.starts_with("view-speaker-airplay-") || matches!(s.name, "view-help-airplay-realtime" | "view-help-realtime-not-reached"
        | "view-missing-two-ways" | "view-missing-nothing" | "view-missing-unsupported" | "view-speaker-unsupported" | "view-help-unsupported"
        | "view-music-assistant-failed" | "view-settings-music-assistant-failed")) {
        for scale in [1.0, 1.25, 2.0, 2.25, 3.0] {
            let image = preview::render(page, &fonts, preview::Settings { mode: Mode::Light, scale, time: 0.25 })
                .unwrap_or_else(|e| panic!("{} at {scale}: {e}", page.name));
            assert_eq!(image.width, (page.size[0] * scale).round() as u32);
        }
    }
}


#[test]
fn delay_matching_pages_fit_from_100_to_300_percent() {
    use stream_to_speaker::settings::views::scenes::delay_check_example;
    use stream_to_speaker::shell::page::{show_view, ViewState};
    let width = stream_to_speaker::surface::panel::WIDTH;
    for state in ["before", "approach", "high-tick", "result", "no-ticks"] {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0] {
            let (mut page, snap) = delay_check_example(state);
            let mut view_state = ViewState::default();
            let mut d = draw(width, scale, |ui| {
                show_view(ui, &mut page, &snap, &mut view_state, 0);
            });
            let title = d.texts.iter().find(|t| t.text == "Check the delay").unwrap().rect;
            let close = d.texts.iter().find(|t| t.text == "Close").unwrap().rect;
            let part = Rect::from_min_max(
                egui::pos2(d.used.left() + 16.0, title.top()), egui::pos2(d.used.left() + width - 16.0, close.bottom()),
            );
            d.texts.retain(|t| (title.top()..=close.bottom()).contains(&t.rect.center().y));
            d.used = part;
            assert_clean(&d, &format!("{state} at {scale}"));
            if matches!(state, "approach" | "high-tick") {
                for t in d.texts.iter().filter(|t| matches!(t.text.as_str(), "0.01 s" | "0.1 s")) {
                    assert!(d.fills.iter().any(|(r, _)| r.height() <= 32.0 && r.contains_rect(t.rect) && part.contains_rect(*r)),
                        "step button outside the check or too small for its label at {scale}");
                }
            }
        }
    }
}

#[test]
fn stream_permission_notices_fit_from_100_to_300_percent() {
    let scenes = stream_to_speaker::ui::scenes();
    let fonts = std::env::var_os("PANEL_PREVIEW_FONTS")
        .map(|dir| preview::fonts_from_dir(std::path::Path::new(&dir)))
        .unwrap_or_else(fonts);
    for name in ["flyout-listening-playing", "flyout-listening-blocked", "view-speaker-listening", "flyout-listening-refused", "view-settings-listening", "view-speaker-refused"] {
        let scene = scenes.iter().find(|s| s.name == name).unwrap();
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0] {
            preview::render(scene, &fonts, preview::Settings { mode: Mode::Light, scale, time: 0.25 })
                .unwrap_or_else(|e| panic!("{name} at {scale}: {e}"));
        }
    }
}

#[test]
fn pairing_boxes_follow_the_keyboard_and_accept_digits_on_the_opening_frame() {
    use stream_to_speaker::settings::{Act, CodeDialog, Dialog, port::{CodeAsk, CodeStage, Wanted}, scripted::ScriptedSettings};

    let port = ScriptedSettings::new();
    let ask = |stage| port.set(|s| s.wanted = Some(Wanted::PairingCode(CodeAsk {
        id: "den".into(), name: "Den TV".into(), stage, seconds_left: None,
    })));
    ask(CodeStage::Showing);
    let mut dialog = Dialog::Code(CodeDialog::new("den"));
    let ctx = preview::context(fonts(), Mode::Light);
    let mut frame = |focused, time, events: Vec<Event>| {
        let mut input = preview::input(Vec2::new(720.0, 400.0), 1.25, time);
        input.focused = focused;
        input.events = events;
        let out = ctx.run(input, |ctx| { dialog.show(ctx, &port); });
        let theme = Theme::of(&ctx);
        let digit_height = ctx.fonts(|f| f.layout_no_wrap("0".into(), theme.strong(24.0), theme.c.text).mesh_bounds.height());
        let colors = theme.c;
        let mut rings = vec![];
        let mut carets = vec![];
        for s in out.shapes {
            match s.shape {
                Shape::Rect(r) if r.stroke.color == colors.focus_outer && (r.rect.width() - 56.0).abs() < 0.1 => rings.push(r.rect.center()),
                Shape::LineSegment { points: [a, b], stroke } if stroke.color == egui::epaint::ColorMode::Solid(colors.text) && a.x == b.x && (b.y - a.y - digit_height).abs() < 0.1 =>
                    carets.push(a.lerp(b, 0.5)),
                _ => {}
            }
        }
        (rings, carets)
    };
    // The very first frame already has typed input.
    let (rings, carets) = frame(true, 0.0, vec![Event::Text("12".into())]);
    assert_eq!(carets.len(), 1);
    assert_eq!(rings, carets);
    let third = carets[0];
    let arrow = |key| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
    let (left, _) = frame(true, 0.005, vec![arrow(egui::Key::ArrowLeft)]);
    assert_eq!(left, [third - egui::vec2(64.0, 0.0)], "the ring must follow the insertion point");
    let select_right = Event::Key { key: egui::Key::ArrowRight, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::SHIFT };
    frame(true, 0.007, vec![select_right]);
    frame(true, 0.008, vec![Event::Text("9".into())]);
    assert_eq!(frame(false, 0.01, vec![]), (vec![], vec![]));
    let (rings, carets) = frame(true, 0.02, vec![Event::Text("34".into())]);
    assert!(rings.is_empty() && carets.is_empty(), "all four boxes are full");
    assert_eq!(port.acts(), vec![Act::SubmitCode { id: "den".into(), code: "1934".into() }]);

    ask(CodeStage::Wrong);
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("another control")));
    let (rings, carets) = frame(true, 0.03, vec![]);
    assert_eq!(carets.len(), 1);
    assert_eq!(rings, carets);
    let first = carets[0];
    assert!((third.x - first.x - 128.0).abs() < 0.1, "the caret moved back two boxes");
    ctx.memory_mut(|m| m.request_focus(egui::Id::new("another control")));
    assert_eq!(frame(true, 0.04, vec![]), (vec![], vec![]));
    // Clicking the last box gives the single field the keyboard again.
    let pos = first + egui::vec2(192.0, 0.0);
    frame(true, 0.05, vec![Event::PointerMoved(pos)]);
    let click = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    frame(true, 0.06, vec![click(true)]);
    let (rings, carets) = frame(true, 0.07, vec![click(false)]);
    assert_eq!(rings, [first]);
    assert_eq!(carets, [first]);
}

#[test]
fn enter_uses_each_welcome_steps_initial_control() {
    use stream_to_speaker::{
        model::{command::FirstRunAction as A, samples, view::view, Command, SpeakerId},
        shell::{main_window::MainWindow, Ask},
    };
    for (sample, typed, label, expected) in [
        ("pc-welcome-chime", "", "I heard it", Command::FirstRunAction(A::Heard)),
        ("apps-first-switch-no-chime", "", "Switch to Desk", Command::FirstRunAction(A::UseWithoutChecking)),
        ("kitchen-welcome-done", "", "Done", Command::FirstRunAction(A::Done)),
        ("pc-welcome-pick", "", "Bedroom", Command::FirstRunAction(A::Chime(SpeakerId::new("bedroom")))),
        ("pc-welcome-pick", "off", "Office", Command::FirstRunAction(A::Chime(SpeakerId::new("office")))),
        ("pc-welcome-connecting", "", "Cancel", Command::CancelSwitch),
        ("pc-welcome-confirm-switch", "", "Cancel", Command::Confirm { seq: 7, yes: false }),
        ("pc-welcome-busy", "", "Cancel", Command::Confirm { seq: 7, yes: false }),
    ] {
        let snap = view(samples::named(sample), None, false, 1);
        let mut window = MainWindow::new(None, None);
        let ctx = preview::context(fonts(), Mode::Light);
        let mut commands = Vec::new();
        for frame in 0..4 {
            let mut input = preview::input(Vec2::new(384.0, 700.0), 1.25, frame as f64 * 0.1);
            if frame == 0 && !typed.is_empty() { input.events.push(Event::Text(typed.into())); }
            if frame == 3 {
                input.events.push(Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() });
            }
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    for ask in window.draw(ui, &snap, true, 700.0).asks {
                        if let Ask::Command(c) = ask { commands.push(c); }
                    }
                });
            });
            if frame == 2 {
                let focused = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).expect("initial focus");
                let ink = Theme::of(&ctx).c.focus_outer;
                assert!(out.shapes.iter().any(|s| matches!(&s.shape, Shape::Rect(r) if
                    r.stroke.color == ink && r.rect.center().distance(focused.rect.center()) < 1.0 && s.clip_rect.contains(r.rect.center()))), "{sample}: visible ring");
                assert!(out.shapes.iter().any(|s| matches!(&s.shape, Shape::Text(t) if
                    t.galley.text() == label && focused.rect.contains(t.pos + t.galley.size() / 2.0))), "{sample}: {label}");
            }
        }
        assert_eq!(commands, [expected], "{sample} {typed}");
    }
}
